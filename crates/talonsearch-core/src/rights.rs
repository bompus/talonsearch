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
    if !old.try_exists()? {
        return fs::create_dir(new);
    }
    create_private_dir(new)?;
    #[cfg(unix)]
    // `take_rights` tries it again, and says it when it does not work.
    let _ = unix::prepare_group(new, old);
    Ok(())
}

/// Opens the folder `new` to those that can enter `old`, whose place it is about to take. It stays closed, and
/// stderr says so, when it cannot get the group of `old`, for which the rights are, or when one of them has an
/// access list, which would let others in.
pub fn take_rights(new: &Path, old: &Path) -> io::Result<()> {
    if !old.try_exists()? {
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

    /// Whether other users than those of the mode can enter the folder. On Linux they are on its access list,
    /// which a new folder can get from the one around it. A mode of 0700 keeps them out as well.
    #[cfg(target_os = "linux")]
    fn has_access_list(dir: &Path) -> io::Result<bool> {
        use std::os::unix::ffi::OsStrExt;
        let dir = std::ffi::CString::new(dir.as_os_str().as_bytes())?;
        let kind = c"system.posix_acl_access";
        #[expect(unsafe_code, reason = "the standard library cannot read an attribute")]
        // SAFETY: both texts end with a zero. Without room for the attribute, its length is told.
        let len = unsafe { libc::getxattr(dir.as_ptr(), kind.as_ptr(), std::ptr::null_mut(), 0) };
        if len >= 0 {
            return Ok(true);
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            // It has none, or the file system has no such lists.
            Some(libc::ENODATA | libc::EOPNOTSUPP) => Ok(false),
            _ => Err(e),
        }
    }

    /// Why nobody but this user may enter the new folder, if so.
    fn why_closed(new: &Path, old: &Path, was: &fs::Metadata) -> Option<String> {
        #[cfg(target_os = "linux")]
        for (dir, which) in [(old, "old"), (new, "new")] {
            match has_access_list(dir) {
                Ok(false) => {}
                Ok(true) => return Some(format!("the {which} folder has an access list")),
                Err(e) => {
                    return Some(format!(
                        "the access list of the {which} folder cannot be read: {e}"
                    ))
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = old;
        let e = take_group(new, was).err()?;
        Some(format!("the new folder could not get the group {} of the old one: {e}", was.gid()))
    }

    pub(super) fn take_rights(new: &Path, old: &Path) -> io::Result<()> {
        let was = fs::metadata(old)?;
        if let Some(why) = why_closed(new, old, &was) {
            crate::log!(
                "talonsearch: only the user of this program can open {} now, as {why}. Let others in by hand",
                old.display()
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

    /// An access list with one more user, as `setfacl` writes it.
    #[cfg(target_os = "linux")]
    fn set_list(dir: &Path, kind: &std::ffi::CStr) -> io::Result<()> {
        use std::os::unix::ffi::OsStrExt;
        const NOBODY: u32 = 65_534;
        const NO_ID: u32 = u32::MAX;
        let mut list = 2u32.to_le_bytes().to_vec();
        // The user, one more user, the group, what the last two can have at most, and all others.
        for (whose, may, id) in
            [(1u16, 7u16, NO_ID), (2, 5, NOBODY), (4, 5, NO_ID), (16, 5, NO_ID), (32, 0, NO_ID)]
        {
            list.extend(whose.to_le_bytes());
            list.extend(may.to_le_bytes());
            list.extend(id.to_le_bytes());
        }
        let dir = std::ffi::CString::new(dir.as_os_str().as_bytes()).unwrap();
        #[expect(unsafe_code, reason = "the standard library cannot set an attribute")]
        // SAFETY: both texts end with a zero, and the length is that of the list.
        let rc = unsafe {
            libc::setxattr(dir.as_ptr(), kind.as_ptr(), list.as_ptr().cast(), list.len(), 0)
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// Opening a folder to its group also lets the users on its access list in, and the folder around it can
    /// have given it one.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_folder_stays_closed_when_it_or_the_old_one_has_an_access_list() {
        let root = std::env::temp_dir().join(format!("talon_lists_{}", std::process::id()));
        for (of_old, inherited) in [(false, false), (true, false), (false, true)] {
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            let (old, new) = (root.join("old"), root.join("new"));
            fs::create_dir(&old).unwrap();
            fs::set_permissions(&old, fs::Permissions::from_mode(0o750)).unwrap();
            if of_old {
                if let Err(e) = set_list(&old, c"system.posix_acl_access") {
                    return println!("this file system has no access lists: {e}");
                }
            }
            if inherited {
                set_list(&root, c"system.posix_acl_default").unwrap();
            }
            create_dir_for(&new, &old).unwrap();
            assert_eq!(fs::metadata(&new).unwrap().mode() & 0o777, 0o700);
            take_rights(&new, &old).unwrap();
            let is_open = !of_old && !inherited;
            let wanted = if is_open { 0o750 } else { 0o700 };
            let mode = fs::metadata(&new).unwrap().mode() & 0o777;
            assert_eq!(mode, wanted, "old {of_old}, inherited {inherited}");
        }
        fs::remove_dir_all(&root).unwrap();
    }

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
