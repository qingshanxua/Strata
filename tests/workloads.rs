//! All write trials are confined to a new subdirectory of STRATA_TEST_IO.
use std::sync::atomic::Ordering;
use strata::{
    bench::{self, Load, Mode, Plan},
    flow::Meter,
};
fn small() -> Plan {
    Plan {
        mib: 16,
        seconds: 1,
        limit_mib: 8,
        noise: true,
        write_through: false,
        loads: vec![
            Load {
                mode: Mode::Write,
                random: false,
                kib: 1024,
                queue: 4,
                threads: 2,
            },
            Load {
                mode: Mode::Mixed,
                random: true,
                kib: 4,
                queue: 8,
                threads: 3,
            },
            Load {
                mode: Mode::Read,
                random: true,
                kib: 64,
                queue: 5,
                threads: 2,
            },
        ],
    }
}
fn dir() -> tempfile::TempDir {
    tempfile::tempdir_in(std::env::var_os("STRATA_TEST_IO").expect("select a scratch directory"))
        .unwrap()
}
#[test]
fn plan_limits() {
    let mut p = small();
    p.validate().unwrap();
    p.loads[1].kib = 17;
    assert!(p.validate().is_err());
    p.loads[1].kib = 8192;
    assert!(p.validate().is_err());
    p.loads[1].kib = 16;
    p.loads[1].queue = 200;
    assert!(p.validate().is_err());
    p = small();
    p.mib = 0;
    assert!(p.validate().is_err());
    p = small();
    p.loads.clear();
    assert!(p.validate().is_err());
    p = small();
    p.seconds = 86400;
    assert!(p.validate().is_err());
}
#[test]
#[ignore = "set STRATA_TEST_IO to a local scratch directory"]
fn issue_and_read_back() {
    let d = dir();
    let marker = d.path().join("keep.tmp");
    std::fs::write(&marker, b"unchanged").unwrap();
    assert!(bench::run(&marker, &small(), &Meter::default()).is_err());
    let r = bench::run(d.path(), &small(), &Meter::default()).unwrap();
    assert_eq!(r.verified_bytes, 16 << 20);
    assert_eq!(r.rows.len(), 3);
    assert_eq!(r.rows[0].write.bytes, 8 << 20);
    assert_eq!(r.rows[0].read.operations, 0);
    assert!(r.rows[0].limit_reached);
    let m = &r.rows[1];
    assert!(m.write.bytes > 0 && m.read.bytes > 0 && m.write.bytes <= 8 << 20);
    assert!(m.write.mean_us > 0. && m.read.mean_us > 0.);
    assert!(r.rows[2].read.bytes > 0 && r.rows[2].write.operations == 0);
    assert!(r.written_bytes <= small().max_write_mib() << 20);
    for row in r.rows {
        for profile in [&row.read, &row.write] {
            assert_eq!(
                profile.operations * row.load.kib as u64 * 1024,
                profile.bytes
            );
            assert!(profile.p95_us <= profile.worst_us && profile.iops.is_finite());
        }
    }
    assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1);
    assert_eq!(std::fs::read(marker).unwrap(), b"unchanged");
}

#[test]
#[ignore = "set STRATA_TEST_IO to a local scratch directory"]
fn write_through_then_cancel() {
    let d = dir();
    let mut p = small();
    p.noise = false;
    p.write_through = true;
    p.loads.truncate(1);
    let r = bench::run(d.path(), &p, &Meter::default()).unwrap();
    assert_eq!(r.written_bytes, 24 << 20);
    assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
    let m = Meter::default();
    let x = m.clone();
    p.seconds = 5;
    p.loads[0] = Load {
        mode: Mode::Read,
        random: true,
        kib: 4,
        threads: 2,
        queue: 32,
    };
    let handle = std::thread::spawn(move || {
        for _ in 0..1600 {
            if x.now().step.contains("随机读取") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
        x.stop.store(true, Ordering::Relaxed);
    });
    let Err(err) = bench::run(d.path(), &p, &m) else {
        panic!("did not stop")
    };
    handle.join().unwrap();
    assert!(err.to_string().contains("取消"), "{err:#}");
    assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
}
