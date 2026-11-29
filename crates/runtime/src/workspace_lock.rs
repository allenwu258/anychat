use std::{
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
};

use fs2::FileExt;

#[derive(Debug)]
pub struct WorkspaceLock {
    file: File,
    root: PathBuf,
    lock_path: PathBuf,
}

impl WorkspaceLock {
    pub fn acquire(root: &Path) -> io::Result<Self> {
        fs::create_dir_all(root)?;
        let root = fs::canonicalize(root)?;
        let lock_path = root.join(".anychat.lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)?;
        if let Err(error) = file.try_lock_exclusive() {
            if is_lock_held(&error) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("workspace is already in use: {}", root.display()),
                ));
            }
            return Err(error);
        }

        Ok(Self {
            file,
            root,
            lock_path,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn lock_path(&self) -> &Path {
        &self.lock_path
    }
}

#[cfg(windows)]
fn is_lock_held(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::WouldBlock || matches!(error.raw_os_error(), Some(32) | Some(33))
}

#[cfg(not(windows))]
fn is_lock_held(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::WouldBlock
}

impl Drop for WorkspaceLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_runtime_can_hold_a_workspace() {
        let temporary = tempfile::tempdir().unwrap();
        let first = WorkspaceLock::acquire(temporary.path().join("workspace").as_path()).unwrap();
        let second = WorkspaceLock::acquire(temporary.path().join("workspace").as_path());

        assert_eq!(second.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        drop(first);
        assert!(WorkspaceLock::acquire(temporary.path().join("workspace").as_path()).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn canonical_case_aliases_share_a_lock() {
        let temporary = tempfile::tempdir().unwrap();
        let workspace = temporary.path().join("MixedCase");
        fs::create_dir_all(&workspace).unwrap();
        let first = WorkspaceLock::acquire(&workspace).unwrap();
        let alias = PathBuf::from(workspace.to_string_lossy().to_uppercase());

        if alias.exists() {
            assert!(WorkspaceLock::acquire(&alias).is_err());
        }
        drop(first);
    }
}
