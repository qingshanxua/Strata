//! Network tests are strictly loopback. Only a newly generated synthetic
//! image is served. Invitations never go to the console or filesystem.
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use std::{
    net::TcpStream,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};
use strata::{
    browse::Listing,
    flow::*,
    media::{Media, Source},
    sample,
    share::{self, Host, Remote, State},
};
use zeroize::Zeroizing;

fn await_status(host: &Host, pred: impl Fn(&State) -> bool) -> Result<()> {
    let limit = Instant::now() + Duration::from_secs(12);
    while Instant::now() < limit {
        let s = host.state();
        if pred(&s) {
            return Ok(());
        }
        if let State::Ended(why) = s {
            bail!("Unexpected stop {why}")
        }
        thread::sleep(Duration::from_millis(15));
    }
    bail!("status timeout")
}
fn receive(host: &Host) -> Result<thread::JoinHandle<Result<Arc<Remote>>>> {
    let code = Zeroizing::new(host.invite().context("No invite")?.to_owned());
    Ok(thread::spawn(move || {
        Remote::connect(&code, &Meter::default())
    }))
}
#[test]
fn encrypted_image_is_exact_and_single_recipient() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let m = Meter::default();
    let image = dir.path().join("演练.sdi");
    sample::create(&image, true, &m)?;
    let local = Media::image(&image, None, None, &m)?;
    let expected = hash_range(&mut local.source.open(&m)?, 0, local.len, &m)?;
    let started = Instant::now();
    let host = Host::create(&local, "127.0.0.1:0", &m)?;
    assert!(host.addr.ip().is_loopback());
    assert_eq!(share::destination(host.invite().unwrap())?, host.addr);
    let th = receive(&host)?;
    if let Err(e) = await_status(&host, |s| matches!(s, State::Pending(_))) {
        host.stop();
        th.join().unwrap()?;
        return Err(e);
    }
    println!("awaiting approval in {:?}", started.elapsed());
    assert_eq!(host.sent(), 0);
    assert!(host.invite().is_none());
    thread::sleep(Duration::from_millis(840));
    assert_eq!(host.sent(), 0);
    assert!(!th.is_finished());
    host.decide(true);
    let remote = th.join().unwrap()?;
    println!("approved in {:?}", started.elapsed());
    assert_eq!((remote.len, remote.sector), (local.len, local.sector));
    let peer = Media::load(Source::Shared(remote.clone()), &m)?;
    assert_eq!(peer.areas.len(), 3);
    assert_eq!(peer.areas[1].label, "NOTES");
    let items = Listing::scan(&peer, peer.range(Some(1))?, true, false, 20_000, &m)?;
    let lost = items
        .rows
        .iter()
        .find(|v| v.deleted && v.name == "找回我.txt")
        .context("lost document")?;
    let recovered = dir.path().join("verified.txt");
    lost.export(&peer, &recovered, &m)?;
    assert_eq!(
        hash_range(&mut regular(&recovered)?, 0, 111, &m)?,
        "1C9A8220B7CD94C0428A1019E04A0ED2661A385FB481537464E9ECE00F752528"
    );
    let mut a = remote.reader();
    let mut b = remote.reader();
    assert_eq!(
        read_at(&mut a, (1 << 20) - 13, 32)?,
        read_at(&mut b, (1 << 20) - 13, 32)?
    );
    assert_eq!(hash_range(&mut a, 0, peer.len, &m)?, expected);
    ensure!(
        host.sent() >= local.len - (1 << 20),
        "Transferred byte count mismatch"
    );
    assert!(Host::create(&peer, "127.0.0.1:0", &m).is_err());
    assert!(TcpStream::connect_timeout(&host.addr, Duration::from_millis(280)).is_err());
    println!("all bytes verified in {:?}", started.elapsed());
    let stopping = Instant::now();
    host.stop();
    await_status(&host, |s| matches!(s, State::Ended(_))).context("waiting for host stop")?;
    println!("host stopped in {:?}", stopping.elapsed());
    assert!(read_at(&mut a, 0, 512).is_err());
    remote.disconnect();
    Ok(())
}
#[test]
fn no_approval_no_data_and_no_wildcards() -> Result<()> {
    let m = Meter::default();
    let temp = tempfile::tempdir()?;
    let image = temp.path().join("test.raw");
    save(&image, &vec![0x4a; 4 << 20])?;
    let d = Media::image(&image, None, None, &m)?;
    for address in [
        "0.0.0.0:0",
        "[::]:0",
        "127.0.0.1:80",
        "localhost:0",
        "255.255.255.255:35000",
    ] {
        assert!(Host::create(&d, address, &m).is_err());
    }
    let h = Host::create(&d, "127.0.0.1:0", &m)?;
    let other = Host::create(&d, "127.0.0.1:0", &m)?;
    let invalid = Zeroizing::new(format!(
        "{}|{}",
        h.invite().unwrap().rsplit_once('|').unwrap().0,
        B64.encode([0; 32])
    ));
    assert!(Remote::connect(&invalid, &m).is_err());
    assert_eq!(h.sent(), 0);
    let wrong_cert = Zeroizing::new(
        other
            .invite()
            .unwrap()
            .replace(&other.addr.to_string(), &h.addr.to_string()),
    );
    assert!(Remote::connect(&wrong_cert, &m).is_err());
    assert_eq!(h.sent(), 0);
    assert!(matches!(h.state(), State::Listening));
    let th = receive(&h)?;
    await_status(&h, |s| matches!(s, State::Pending(_)))?;
    h.decide(false);
    assert!(th.join().unwrap().is_err());
    await_status(&h, |s| matches!(s, State::Ended(_)))?;
    assert_eq!(h.sent(), 0);
    other.stop();
    Ok(())
}
