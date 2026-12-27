//! Re-create the selected directory tree within a freshly created output root.
//! The original UTF-8 names are keys. If Win32 normalizes two names to the
//! same target, the second directory is given a separate, stable name.
use super::*;
use std::{collections::HashMap, io::ErrorKind};
pub(super) struct Tree {
    root: PathBuf,
    nodes: HashMap<(usize, String), (usize, String)>,
}

impl Tree {
    pub fn new(root: &Path) -> Result<Self> {
        let md = fs::symlink_metadata(root)?;
        ensure!(
            md.is_dir() && md.file_attributes() & 0x400 == 0,
            "导出根目录无效"
        );
        Ok(Self {
            root: root.canonicalize()?,
            nodes: HashMap::new(),
        })
    }
    pub fn count(&self) -> usize {
        self.nodes.len()
    }
    fn check(&self, dir: &Path) -> Result<()> {
        let md = fs::symlink_metadata(dir)?;
        ensure!(
            md.is_dir() && md.file_attributes() & 0x400 == 0,
            "目标目录存在重解析点或同名文件"
        );
        ensure!(
            dir.canonicalize()?.starts_with(&self.root),
            "目标超出导出目录"
        );
        Ok(())
    }
    fn unique_dir(&self, base: &Path, name: &str, row: usize) -> Result<String> {
        let safe = volumes::safe_filename(name);
        for n in 0..10000 {
            let alias = if n == 0 {
                safe.clone()
            } else {
                format!("{row}-{n}-{safe}")
            };
            match fs::create_dir(base.join(&alias)) {
                Ok(()) => return Ok(alias),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => (),
                Err(e) => return Err(e.into()),
            }
        }
        bail!("目标中同名目录过多")
    }
    pub fn target(&mut self, path: &str, directory: bool, row: usize) -> Result<PathBuf> {
        let mut parts = path.split('/').filter(|x| !x.is_empty()).peekable();
        ensure!(parts.peek().is_some(), "条目名为空");
        let mut parent_id = 0;
        let mut base = self.root.clone();
        self.check(&base)?;
        let mut depth = 0;
        while let Some(part) = parts.next() {
            depth += 1;
            ensure!(depth <= 256, "目录层数超过 256 层");
            if parts.peek().is_none() && !directory {
                let safe = volumes::safe_filename(part);
                for n in 0..10000 {
                    let cand = if n == 0 {
                        base.join(&safe)
                    } else {
                        base.join(format!("{row}-{n}-{safe}"))
                    };
                    match cand.symlink_metadata() {
                        Ok(_) => continue,
                        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(cand),
                        Err(e) => return Err(e.into()),
                    }
                }
                bail!("同名文件过多")
            }
            let key = (parent_id, part.to_owned());
            if let Some((id, alias)) = self.nodes.get(&key) {
                parent_id = *id;
                base.push(alias);
            } else {
                let alias = self.unique_dir(&base, part, row)?;
                parent_id = self.nodes.len() + 1;
                base.push(&alias);
                self.nodes.insert(key, (parent_id, alias));
            }
            self.check(&base)?;
        }
        Ok(base)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paths_remain_distinct_and_repeatable() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let mut tree = Tree::new(folder.path())?;
        let a = tree.target("/目录/甲:乙", true, 7)?;
        let b = tree.target("/目录/甲?乙/空", true, 8)?;
        assert_ne!(a, b.parent().unwrap());
        assert!(a.is_dir() && b.is_dir());
        let child = tree.target("/目录/甲:乙/文档.txt", false, 9)?;
        assert_eq!(child.parent().unwrap(), a);
        fs::write(&child, b"test")?;
        let second = tree.target("/目录/甲:乙/文档.txt", false, 14)?;
        assert_ne!(child, second);
        assert_eq!(fs::read(&child)?, b"test");
        assert_eq!(tree.count(), 4);
        let other = tree.target("/目录/甲?乙/空", true, 11)?;
        assert_eq!(other, b);
        assert_eq!(tree.count(), 4);
        let private = tree.target("/../../../NUL", false, 12)?;
        assert!(private.starts_with(folder.path().canonicalize()?));
        assert_eq!(private.file_name().unwrap(), "_NUL");
        assert!(tree.target("/", true, 13).is_err());
        Ok(())
    }
}
