use std::fs;
use std::path::PathBuf;

pub(crate) struct TempDir(pub(crate) PathBuf);

impl TempDir {
    /// Some tests need an empty folder, others need a path that does not exist yet.
    pub(crate) fn of(group: &str, name: &str, create: bool) -> Self {
        let path =
            std::env::temp_dir().join(format!("talon_{group}_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        if create {
            fs::create_dir_all(&path).unwrap();
        }
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
