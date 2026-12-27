//! Who can enter the folder of an index that takes the place of another one.
//!
//! A new folder has the rights that the system gives it, and the group of this process or of the folder around
//! it. An index that was closed to others would be open to them after it was replaced.

use crate::freeze::create_private_dir;
use std::fs;
use std::io;
use std::path::Path;

/// Creates the folder in which an index is made that will take the place of the one in `old`. Until
/// [`take_rights`], only this user can enter it. Without an `old` one it is a folder like any other.
pub fn create_dir_for(new: &Path, old: &Path) -> io::Result<()> {
    if !old.exists() {
        return fs::create_dir(new);
    }
    create_private_dir(new)?;
    #[cfg(unix)]
    // `take_rights` tries it again, and says it when it does not work.
    let _ = unix::prepare_group(new, old);
    Ok(())
}

/// Opens the folder `new` to those that can enter `old`, whose place it is about to take. The rights of a
/// folder are for its group, so without the same group it stays closed, and stderr says so.
pub fn take_rights(new: &Path, old: &Path) -> io::Result<()> {
    if !old.exists() {
        return Ok(());
    }
    #[cfg(unix)]
    unix::take_rights(new, old)?;
    #[cfg(not(unix))]
    let _ = new;
    Ok(())
}

#[cfg(unix)]
mod unix {
    use std::fs;
    use std::io;
    use std::os::unix::fs::{chown, MetadataExt, PermissionsExt};
    use std::path::Path;

    /// With this bit, what is made in a folder gets the group of the folder.
    const PASSES_ITS_GROUP_ON: u32 = 0o2000;

    #[cfg(test)]
    thread_local! {
        pub(super) static NO_CHOWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    fn take_group(new: &Path, old: &fs::Metadata) -> io::Result<()> {
        if fs::metadata(new)?.gid() == old.gid() {
            return Ok(());
        }
        #[cfg(test)]
        if NO_CHOWN.get() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        chown(new, None, Some(old.gid()))
    }

    /// Lets what is made in the new folder have the group that it would have in the old one.
    pub(super) fn prepare_group(new: &Path, old: &Path) -> io::Result<()> {
        let old = fs::metadata(old)?;
        take_group(new, &old)?;
        let passed_on = old.permissions().mode() & PASSES_ITS_GROUP_ON;
        fs::set_permissions(new, fs::Permissions::from_mode(0o700 | passed_on))
    }

    pub(super) fn take_rights(new: &Path, old: &Path) -> io::Result<()> {
        let was = fs::metadata(old)?;
        if let Err(e) = take_group(new, &was) {
            crate::log!(
                "talonsearch: only the user of this program can open {} now, as its new folder could not get the group {} of the old one: {e}. Give it the group and the rights by hand",
                old.display(),
                was.gid()
            );
            return fs::set_permissions(new, fs::Permissions::from_mode(0o700));
        }
        fs::set_permissions(new, was.permissions())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    /// `talonsearch` has a test of all the rest with an index.
    #[test]
    fn a_folder_that_cannot_get_the_group_stays_closed() {
        let root = std::env::temp_dir().join(format!("talon_rights_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let (old, new) = (root.join("old"), root.join("new"));
        fs::create_dir(&old).unwrap();
        fs::set_permissions(&old, fs::Permissions::from_mode(0o750)).unwrap();
        let ours = fs::metadata(&old).unwrap().gid();
        let groups = std::process::Command::new("id").arg("-G").output().unwrap().stdout;
        let groups = String::from_utf8(groups).unwrap();
        let mut groups = groups.split_whitespace().map(|g| g.parse::<u32>().unwrap());
        // With one group only, there is no other to get.
        if let Some(other) = groups.find(|g| *g != ours) {
            std::os::unix::fs::chown(&old, None, Some(other)).unwrap();
            unix::NO_CHOWN.set(true);
            create_dir_for(&new, &old).unwrap();
            take_rights(&new, &old).unwrap();
            unix::NO_CHOWN.set(false);
            let m = fs::metadata(&new).unwrap();
            assert_eq!((m.gid(), m.mode() & 0o777), (ours, 0o700));
        }
        fs::remove_dir_all(&root).unwrap();
    }
}
