//! Creates and opens the files of an index folder, never through a link.
//!
//! A folder can come from someone else, and unpacking an archive keeps the links in it. A write through one
//! would change a file of this user that has nothing to do with the index.

use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read};
use std::path::Path;

fn is_missing(e: &io::Error) -> bool {
    e.kind() == ErrorKind::NotFound
}

fn non_regular_err(path: &Path) -> io::Error {
    let why = format!(
        "'{}' is a link or no file at all, and nothing is opened through a link; delete it, or put the file itself there",
        path.display()
    );
    io::Error::new(ErrorKind::InvalidData, why)
}

/// Opens an existing regular file for reading, refusing links and special files (such as FIFOs or devices).
pub fn open_read_regular(path: &Path) -> io::Result<File> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err(non_regular_err(path));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NOFOLLOW);
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(non_regular_err(path));
    }
    Ok(file)
}

/// Reads an existing regular file up to `max_bytes`, refusing links, special files, and oversized files.
pub fn read_regular(path: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    let file = open_read_regular(path)?;
    let len = file.metadata()?.len();
    if len > max_bytes {
        let why = format!("'{}' is larger than the allowed {max_bytes} bytes", path.display());
        return Err(io::Error::new(ErrorKind::InvalidData, why));
    }
    let mut out = Vec::with_capacity(len.min(max_bytes) as usize);
    file.take(max_bytes.saturating_add(1)).read_to_end(&mut out)?;
    if out.len() as u64 > max_bytes {
        let why = format!("'{}' is larger than the allowed {max_bytes} bytes", path.display());
        return Err(io::Error::new(ErrorKind::InvalidData, why));
    }
    Ok(out)
}

/// Creates an empty file for reading and writing, in place of a file or a link that has the name.
pub fn create_anew(path: &Path) -> io::Result<File> {
    match fs::remove_file(path) {
        Err(e) if !is_missing(&e) => return Err(e),
        _ => {}
    }
    // Follows no link that was put there meanwhile, on Windows neither.
    OpenOptions::new().read(true).write(true).create_new(true).open(path)
}

/// Fails when `path` exists as a link or non-regular file. Missing files are allowed.
pub fn check_regular_if_present(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(found) if !found.is_file() => {
            let why = format!(
                "'{}' is a link or no file at all, and nothing is written through a link; delete it, or put the file itself there",
                path.display()
            );
            Err(io::Error::new(ErrorKind::InvalidData, why))
        }
        Ok(_) => Ok(()),
        Err(e) if is_missing(&e) => Ok(()),
        Err(e) => Err(e),
    }
}

/// Opens a file for reading and writing with what it has, or creates it. Fails when a link has its name.
pub fn open_or_create(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    let mut tries = 0;
    loop {
        tries += 1;
        let opened = match fs::symlink_metadata(path) {
            Ok(found) if !found.is_file() => {
                let why = format!(
                    "'{}' is a link or no file at all, and nothing is written through a link; delete it, or put the file itself there",
                    path.display()
                );
                return Err(io::Error::new(ErrorKind::InvalidData, why));
            }
            Ok(_) => {
                let mut options = options.clone();
                // Nor through one that has taken its place since.
                #[cfg(unix)]
                std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NOFOLLOW);
                options.open(path)
            }
            Err(e) if is_missing(&e) => options.clone().create_new(true).open(path),
            Err(e) => Err(e),
        };
        match opened {
            // Another process has just deleted it or created it.
            Err(e)
                if tries < 5
                    && matches!(e.kind(), ErrorKind::NotFound | ErrorKind::AlreadyExists) => {}
            opened => return opened,
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn a_link_is_replaced_or_refused() {
        let dir = std::env::temp_dir().join(format!("talon_own_links_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).unwrap();
        let (target, link) = (dir.join("target"), dir.join("link"));
        fs::write(&target, "theirs").unwrap();
        for to in [&target, &dir.join("gone"), &dir] {
            std::os::unix::fs::symlink(to, &link).unwrap();
            assert_eq!(open_or_create(&link).unwrap_err().kind(), ErrorKind::InvalidData);
            create_anew(&link).unwrap().write_all(b"ours").unwrap();
            assert!(!link.is_symlink());
            let mut text = String::new();
            open_or_create(&link).unwrap().read_to_string(&mut text).unwrap();
            assert_eq!(text, "ours");
            fs::remove_file(&link).unwrap();
        }
        assert_eq!(fs::read(&target).unwrap(), b"theirs");
        assert!(!dir.join("gone").exists());
        assert!(open_or_create(&dir).is_err());
        open_or_create(&dir.join("new")).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }
}
