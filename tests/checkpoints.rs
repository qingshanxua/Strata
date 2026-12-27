use anyhow::Result;
use std::{
    collections::BTreeSet,
    fs,
    io::{Cursor, Read, Seek, SeekFrom},
    sync::atomic::{AtomicBool, Ordering},
};
use strata::{
    browse::Listing,
    flow::Meter,
    media::Media,
    progress::{Work, catalog_id, keep_picks, scan_deep},
    sample,
};

#[test]
fn saved_filesystem_and_residual_selection() -> Result<()> {
    let scratch = tempfile::tempdir()?;
    let file = scratch.path().join("sample.sdi");
    let m = Meter::default();
    sample::create(&file, true, &m)?;
    let disk = Media::image(&file, None, None, &m)?;
    let zone = disk.range(Some(1))?;
    let plain = Listing::scan(&disk, zone.clone(), true, false, 2000, &m)?;
    let deep = scan_deep(&disk, zone.clone(), 0, 0, false, None, false, &m)?;
    for (i, list) in [plain, deep].into_iter().enumerate() {
        let pick = list
            .rows
            .iter()
            .position(|x| x.deleted && x.name == "找回我.txt")
            .expect("reference record");
        let marks = BTreeSet::from([pick]);
        let p = scratch.path().join(format!("进度{i}.nscan"));
        let work = list.checkpoint.as_ref().unwrap();
        assert!(!work.paused());
        work.save(&disk, &p, &list, &marks)?;
        let mut saved = fs::read(&p)?;
        assert!(!saved.windows(6).any(|v| v == b"STRATA"));
        assert!(!String::from_utf8_lossy(&saved).contains("找回我"));
        let loaded = Work::load(&p)?;
        let mut again = loaded.clone().restore(&disk, zone.clone(), &m)?;
        assert_eq!(again.checkpoint.as_ref().unwrap().marks, marks);
        assert_eq!(catalog_id(&again.rows), catalog_id(&list.rows));
        assert!(loaded.restore(&disk, disk.range(Some(0))?, &m).is_err());
        let dst = scratch.path().join(format!("a{i}.txt"));
        again.rows[pick].export(&disk, &dst, &m)?;
        assert_eq!(fs::metadata(&dst)?.len(), 111);
        keep_picks(&list, &marks, &mut again);
        assert_eq!(again.checkpoint.as_ref().unwrap().marks, marks);
        assert!(work.save(&disk, &p, &list, &marks).is_err());
        *saved.last_mut().unwrap() ^= 1;
        fs::write(&p, saved)?;
        assert!(Work::load(&p).is_err());
    }
    Ok(())
}
struct CountReads {
    inner: Cursor<Vec<u8>>,
    bytes: u64,
}
impl Read for CountReads {
    fn read(&mut self, d: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(d)?;
        self.bytes += n as u64;
        Ok(n)
    }
}
impl Seek for CountReads {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}
#[test]
fn partial_deep_scan_skips_empty_windows_and_reparses_candidates() -> Result<()> {
    let len = 36 << 20;
    let mut image = vec![0u8; len];
    // A raw candidate in the first window, and another after the pause.
    for offset in [512, 31 << 20] {
        image[offset..offset + 4].copy_from_slice(b"FILE")
    }
    let mut r = CountReads {
        inner: Cursor::new(image),
        bytes: 0,
    };
    let mut index = volumes::RemnantIndex::default();
    let opt = volumes::ScanOptions::default();
    let cancel = AtomicBool::new(false);
    let pause = AtomicBool::new(false);
    volumes::scan_ntfs_indexed(
        &mut r,
        0,
        len as u64,
        0,
        0,
        &opt,
        &cancel,
        |done, _| {
            if done >= 24 << 20 {
                pause.store(true, Ordering::Relaxed)
            }
        },
        &mut index,
        false,
        &pause,
        |_, _| Ok(()),
    )?;
    assert_eq!(index.checked, 24 << 20);
    assert_eq!(index.windows, [0]);
    pause.store(false, Ordering::Relaxed);
    r.bytes = 0;
    let mut examined = vec![];
    volumes::scan_ntfs_indexed(
        &mut r,
        0,
        len as u64,
        0,
        0,
        &opt,
        &cancel,
        |_, _| {},
        &mut index,
        true,
        &pause,
        |pos, _| {
            examined.push(pos);
            Ok(())
        },
    )?;
    assert_eq!(examined, [0]);
    assert!(r.bytes < 5 << 20);
    assert_eq!(index.checked, 24 << 20);
    r.bytes = 0;
    volumes::scan_ntfs_indexed(
        &mut r,
        0,
        len as u64,
        0,
        0,
        &opt,
        &cancel,
        |_, _| {},
        &mut index,
        false,
        &pause,
        |_, _| Ok(()),
    )?;
    assert_eq!(index.checked, len as u64);
    assert_eq!(index.windows, [0, 28 << 20]);
    assert!(r.bytes < 17 << 20 && r.bytes >= 16 << 20);
    index.windows.push(0);
    assert!(
        volumes::scan_ntfs_indexed(
            &mut r,
            0,
            len as u64,
            0,
            0,
            &opt,
            &cancel,
            |_, _| {},
            &mut index,
            true,
            &pause,
            |_, _| Ok(())
        )
        .is_err()
    );
    Ok(())
}
