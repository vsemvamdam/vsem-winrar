use super::*;
use same_file::Handle;
use std::{cell::RefCell, collections::BTreeSet, fmt};

#[derive(Debug)]
pub struct RollbackFailure(PathBuf, io::Error);
impl fmt::Display for RollbackFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Не удалось полностью очистить папку {} ({}). Могли остаться извлечённые данные",
            self.0.display(),
            self.1
        )
    }
}

struct Journal {
    files: Vec<String>,
    directories: BTreeSet<String>,
    directory_bytes: usize,
}

pub(super) struct NewDir {
    root: PathBuf,
    identity: Handle,
    journal: RefCell<Journal>,
    space: limits::ExtractionSpace,
    armed: bool,
}

fn check_directory(path: &Path) -> io::Result<()> {
    let meta = path.symlink_metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            // FILE_ATTRIBUTE_REPARSE_POINT
            return Err(io::Error::other("Обнаружено перенаправление папки"));
        }
    }
    if !meta.is_dir() {
        return Err(io::Error::other("Папка назначения изменилась"));
    }
    Ok(())
}

impl NewDir {
    pub(super) fn create(root: &Path) -> Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::DirBuilderExt;
        let builder = fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        builder
            .create(root)
            .context("Нужна новая папка. Проверьте имя и права доступа")?;
        let identity = Handle::from_path(root)
            .with_context(|| format!("Не удалось проверить созданную папку {}", root.display()))?;
        Ok(Self {
            root: root.to_owned(),
            identity,
            space: limits::ExtractionSpace::default(),
            journal: RefCell::new(Journal {
                files: vec![],
                directories: BTreeSet::new(),
                directory_bytes: limits::NAME_BYTES,
            }),
            armed: true,
        })
    }

    fn check_root(&self) -> io::Result<()> {
        check_directory(&self.root)?;
        if Handle::from_path(&self.root)? != self.identity {
            return Err(io::Error::other("Папка назначения заменена"));
        }
        Ok(())
    }

    // Only accept directories we created. Implicit parents also consume a budget.
    pub(super) fn directory(&self, name: &str) -> Result<()> {
        self.check_root()?;
        let mut log = self.journal.borrow_mut();
        for end in name.match_indices('/').map(|(i, _)| i).chain([name.len()]) {
            let part = &name[..end];
            let path = self.root.join(part);
            if log.directories.contains(part) {
                check_directory(&path)?;
            } else {
                ensure!(log.directories.len() < MAX_ITEMS, "Слишком много папок");
                charge_names(&mut log.directory_bytes, part)?;
                fs::create_dir(path)?;
                self.space.reset();
                log.directories.insert(part.to_owned());
            }
        }
        Ok(())
    }

    pub(super) fn file(&self, entry: &Entry, p: &Progress) -> Result<BufWriter<DiskWriter<File>>> {
        if let Some((parent, _)) = entry.name.rsplit_once('/') {
            self.directory(parent)?;
        } else {
            self.check_root()?;
        }
        let checked = self
            .space
            .preflight(entry.size, || fs4::available_space(&self.root))?;
        let file = File::create_new(self.root.join(&entry.name))?;
        self.journal.borrow_mut().files.push(entry.name.clone());
        Ok(BufWriter::with_capacity(
            128 << 10,
            DiskWriter::new(file, &self.root, p).prechecked(checked),
        ))
    }

    // Do not recursively erase unrelated files that arrived during extraction.
    fn rollback(&self) -> io::Result<()> {
        self.check_root()?;
        let log = self.journal.borrow();
        for dir in &log.directories {
            check_directory(&self.root.join(dir))?;
        }
        let mut failure = None;
        for file in &log.files {
            if let Err(e) = fs::remove_file(self.root.join(file)) {
                failure.get_or_insert(e);
            }
        }
        // In reverse lexical order, children precede their parent.
        for dir in log.directories.iter().rev() {
            if let Err(e) = fs::remove_dir(self.root.join(dir)) {
                failure.get_or_insert(e);
            }
        }
        if let Some(err) = failure {
            return Err(err);
        }
        fs::remove_dir(&self.root)
    }

    pub(super) fn finish(mut self, result: Result<()>) -> Result<()> {
        self.armed = false;
        if result.is_err()
            && let Err(e) = self.rollback()
        {
            return result.context(RollbackFailure(self.root.clone(), e));
        }
        result
    }
}
impl Drop for NewDir {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.rollback();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failed_cleanup_preserves_unrelated_data_and_original_error() -> Result<()> {
        let t = tempfile::tempdir()?;
        let root = t.path().join("output");
        let guard = NewDir::create(&root)?;
        let entry = Entry::new("nested/ours", 0, false)?;
        drop(guard.file(&entry, &Progress::default())?);
        fs::write(root.join("other"), "keep")?;
        let e = guard.finish(Err(anyhow::anyhow!("cancelled"))).unwrap_err();
        assert!(e.is::<RollbackFailure>());
        assert!(format!("{e:#}").contains("cancelled"));
        assert!(e.to_string().contains("output"));
        assert!(!root.join("nested").exists());
        assert_eq!(fs::read(root.join("other"))?, b"keep");
        Ok(())
    }
}
