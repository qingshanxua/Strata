use super::*;
use crate::{
    edit::{self, Edit},
    media::Stamp,
    sample,
};
use std::sync::Arc;

#[test]
fn history_changed_blocks_restore_isolation() -> Result<()> {
    let t = tempfile::tempdir()?;
    let dir = t.path();
    let m = &Meter::default();
    let base = dir.join("base.img");
    edit::initialize(&base, 48 << 20, 512, layout::Scheme::Gpt, 1, "FAT16", m)?;
    let src = Media::image(&base, None, None, m)?;
    let data = dir.join("data");
    let mut content = vec![7u8; (2 << 20) + 4096];
    content[0] = 8;
    let version = |n, raw: &[u8]| -> Result<Summary> {
        fs::write(&data, raw)?;
        let out = dir.join(format!("{n}.img"));
        edit::apply(
            &src,
            &out,
            &[
                Edit::MkDir(1, "/项目".into()),
                Edit::MkDir(1, "/项目/空目录".into()),
                Edit::Import(1, "/项目/材料.bin".into(), Stamp::capture(&data)?),
            ],
            m,
        )?;
        let new = Media::image(&out, None, None, m)?;
        capture(&new, new.range(Some(0))?, dir, &format!("第 {n} 次"), m)
    };
    let a = version(1, &content)?;
    content[UNIT + 9] = 4;
    let b = version(2, &content)?;
    let c = version(3, &content)?;
    assert_eq!(
        (a.bytes, a.added),
        (content.len() as u64, content.len() as u64)
    );
    assert_eq!(b.added, UNIT as u64);
    assert_eq!(c.packed, 0);
    assert_eq!(list(dir, m)?.len(), 3);
    let first = Snapshot::open(dir, &a.id)?;
    let second = Snapshot::open(dir, &b.id)?;
    assert_eq!(second.compare(&first).changed, ["/项目/材料.bin"]);
    assert_eq!(second.compare(&first).removed.len(), 0);
    let exported = dir.join("展开");
    second.export(&exported, m)?;
    assert_eq!(fs::read(exported.join("项目/材料.bin"))?, content);
    assert!(exported.join("项目/空目录").is_dir());
    let picked = dir.join("old");
    first.extract("/项目/材料.bin", &picked, m)?;
    assert_eq!(fs::read(&picked)?[UNIT + 9], 7);
    assert!(second.export(&exported, m).is_err());
    assert!(second.extract("/../data", &picked, m).is_err());
    let row = first.rows().iter().find(|e| !e.dir).unwrap();
    let key = &row.blocks[1];
    let object = dir.join(format!("StrataHistory/blocks/{}/{key}.sfb", &key[..2]));
    fs::write(&object, [0u8])?;
    assert!(first.verify(m).is_err());
    let rejected = dir.join("bad");
    assert!(first.export(&rejected, m).is_err());
    assert!(!rejected.exists());
    assert!(first.new_image(&rejected, 32 << 20, "exFAT", m).is_err());
    assert!(!rejected.exists());
    second.verify(m)?;
    let rollback = Snapshot::open(dir, &c.id)?;
    rollback.verify(m)?;
    let before = list(dir, m)?.len();
    let bad = version(4, &fs::read(&picked)?);
    assert!(bad.is_err());
    assert_eq!(before, list(dir, m)?.len());
    Ok(())
}

#[test]
fn different_capacity_and_filesystem() -> Result<()> {
    let t = tempfile::tempdir()?;
    let dir = t.path();
    let m = &Meter::default();
    let p = dir.join("source.sdi");
    sample::create(&p, true, m)?;
    let d = Media::image(&p, None, None, m)?;
    let n = capture(&d, d.range(Some(0))?, dir, "原始", m)?;
    let point = Arc::new(Snapshot::open(dir, &n.id)?);
    assert!(n.files >= 3);
    for (fs, len) in [("FAT16", 24u64), ("exFAT", 48), ("NTFS", 128)] {
        let img = dir.join(format!("{fs}.img"));
        point.new_image(&img, len << 20, fs, m)?;
        let restored = Media::image(&img, None, None, m)?;
        assert_eq!(restored.len, len << 20);
        assert_eq!(restored.areas[0].fs, fs);
        let test = capture(&restored, restored.range(Some(0))?, dir, fs, m)?;
        assert_eq!(test.added, 0);
        let saved = Snapshot::open(dir, &test.id)?;
        assert_eq!(saved.rows(), point.rows());
    }
    let copy = dir.join("copy.img");
    point.clone().restore_copy(&d, 3, "NTFS", &copy, m)?;
    let after = Media::image(&copy, None, None, m)?;
    assert_eq!(after.areas[2].fs, "NTFS");
    for i in [0, 1] {
        let a = d.range(Some(i))?;
        assert_eq!(
            hash_range(&mut d.source.open(m)?, a.start, a.len, m)?,
            hash_range(&mut after.source.open(m)?, a.start, a.len, m)?
        );
    }
    let bad = dir.join("invalid.img");
    assert!(point.clone().restore_copy(&d, 99, "NTFS", &bad, m).is_err());
    assert!(point.new_image(&bad, 32 << 20, "unknown", m).is_err());
    assert!(!bad.exists());
    Ok(())
}

#[test]
fn input_limits_and_cancel() -> Result<()> {
    for name in [
        "/a/b/../../c",
        "/AUX.txt",
        "/  /file",
        "/C:evil",
        "/./x",
        "/.",
        "/dir//foo",
        "/a\\b",
        "/x:stream",
        "/Windows/file",
        "/NUL",
        "/目录/文件.",
        "/a\u{202e}x",
        "../file",
        "/Lpt¹.txt",
        "/foo\u{1}",
        "/EFI/boot",
    ] {
        assert!(!ordinary(name), "{name}");
    }
    assert!(ordinary("/旅行记录/12 月.csv"));
    let dir = |s: &str| Item {
        path: s.into(),
        dir: true,
        size: 0,
        blocks: vec![],
        hash: String::new(),
    };
    assert!(limits(&[dir("/foo"), dir("/FOO")]).is_err());
    assert!(limits(&[dir("/missing/sub")]).is_err());
    assert!(limits(&[dir("/name"), dir("/name/child")]).is_ok());
    let t = tempfile::tempdir()?;
    let root = t.path();
    let m = Meter::default();
    let repo = Repository::open(root, true)?;
    assert!(repo.load("../a").is_err());
    assert!(repo.outside(&root.join("StrataHistory/out.img")).is_err());
    let mut point = Point {
        version: 1,
        nonce: uuid::Uuid::new_v4().to_string(),
        time_ms: Utc::now().timestamp_millis(),
        title: "空目录".into(),
        fs: "NTFS".into(),
        capacity: 1 << 20,
        bytes: 0,
        added: 0,
        packed: 0,
        items: vec![dir("/图片")],
    };
    let id = repo.commit(&point, &m)?;
    let snapshot = Snapshot::open(root, &id)?;
    let out = root.join("cancelled");
    m.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(snapshot.export(&out, &m).is_err());
    assert!(!out.exists());
    assert!(repo.commit(&point, &m).is_err());
    point.items = vec![dir("/../break")];
    assert!(repo.commit(&point, &Meter::default()).is_err());
    let manifest = root.join(format!("StrataHistory/points/{id}.sfp"));
    fs::write(manifest, b"{}")?;
    assert!(Snapshot::open(root, &id).is_err());
    assert!(snapshot.verify(&Meter::default()).is_err());
    assert!(root.read_dir()?.all(|a| {
        !a.unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".restore-")
    }));
    Ok(())
}
