use anyhow::Result;
use std::{fs, sync::Arc};
use strata::{
    browse::Listing,
    edit::{self, Edit},
    flow::*,
    folder::Tree,
    media::Media,
    sample,
};

#[test]
fn import_directory_preserves_every_file_and_empty_folders() -> Result<()> {
    let base = tempfile::tempdir()?;
    let root = base.path();
    let local = root.join("输入");
    let block = local.join("一层/二层");
    fs::create_dir_all(&block)?;
    fs::create_dir_all(local.join("仍为空的目录"))?;
    let data = (0..75005).map(|i| (i ^ (i >> 6)) as u8).collect::<Vec<_>>();
    save(&block.join("长 文件名.bin"), &data)?;
    save(&block.join("empty.txt"), b"")?;
    save(&local.join("readme.txt"), "这是根目录文件".as_bytes())?;
    let src = root.join("practice.sdi");
    let m = Meter::default();
    sample::create(&src, true, &m)?;
    let archive = fs::read(&src)?;
    let disk = Media::image(&src, None, None, &m)?;
    let plan = Arc::new(Tree::collect(&local, "/新目录", &m)?);
    assert_eq!(plan.count(), (4, 3));
    assert!(plan.validate_destination(&local.join("self.img")).is_err());
    for target in ["/", "../root", "/ok/../a", "/C:", "/a//b"] {
        assert!(Tree::collect(&local, target, &m).is_err());
    }
    let output = root.join("copy.img");
    let ops = [1, 2, 3].map(|n| Edit::ImportTree(n, plan.clone()));
    edit::apply(&disk, &output, &ops, &m)?;
    let new = Media::image(&output, None, None, &m)?;
    for i in 0..3 {
        let list = Listing::scan(&new, new.range(Some(i))?, false, false, 2000, &m)?;
        let rows = &list.rows;
        assert!(
            rows.iter()
                .any(|v| v.path == "/新目录/仍为空的目录" && v.dir)
        );
        assert!(rows.iter().any(
            |v| v.path.eq_ignore_ascii_case("/新目录/一层/二层/empty.txt") && !v.dir && v.size == 0
        ));
        let target = rows
            .iter()
            .find(|v| v.path == "/新目录/一层/二层/长 文件名.bin")
            .unwrap();
        let dest = root.join(format!("export-{i}.bin"));
        target.export(&new, &dest, &m)?;
        assert_eq!(fs::read(dest)?, data);
    }
    let never = root.join("skip.img");
    assert!(edit::apply(&new, &never, &ops[..1], &m).is_err());
    assert!(!never.exists());
    save(&local.join("new.txt"), b"late addition")?;
    assert!(edit::apply(&disk, &never, &ops[..1], &m).is_err());
    assert!(!never.exists());
    assert_eq!(archive, fs::read(src)?);
    Ok(())
}
