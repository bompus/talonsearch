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
    use std::ffi::{CString, OsStr};
    use std::fs;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{fchown, MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::Path;

    /// With this bit, what is made in a folder gets the group of the folder.
    const PASSES_ITS_GROUP_ON: u32 = 0o2000;

    #[cfg(test)]
    thread_local! {
        pub(super) static NO_CHOWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// The new folder itself. Another user can own the folder around it, and could put a link to something else
    /// in its place before its rights are changed.
    pub(super) fn open_dir(new: &Path) -> io::Result<fs::File> {
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(new)
    }

    fn take_group(new: &fs::File, old: &fs::Metadata) -> io::Result<()> {
        if new.metadata()?.gid() == old.gid() {
            return Ok(());
        }
        #[cfg(test)]
        if NO_CHOWN.get() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        fchown(new, None, Some(old.gid()))
    }

    /// Lets what is made in the new folder have the group that it would have in the old one.
    pub(super) fn prepare_group(new: &Path, old: &Path) -> io::Result<()> {
        let old = fs::metadata(old)?;
        let new = open_dir(new)?;
        take_group(&new, &old)?;
        let passed_on = old.permissions().mode() & PASSES_ITS_GROUP_ON;
        new.set_permissions(fs::Permissions::from_mode(0o700 | passed_on))
    }

    /// Whether other users than those of the mode can enter the folder, or what is made in it gets other rights
    /// than elsewhere. On Linux both are lists, which a new folder can get from the one around it. A mode of
    /// 0700 keeps all of them out as well.
    #[cfg(target_os = "linux")]
    fn has_access_list(dir: &fs::File) -> io::Result<bool> {
        // Some file systems tell the mode as a list of its three parts, which lets nobody else in.
        const ONLY_THE_MODE: isize = 4 + 3 * 8;
        for (kind, harmless) in
            [(c"system.posix_acl_access", ONLY_THE_MODE), (c"system.posix_acl_default", -1)]
        {
            #[expect(unsafe_code, reason = "the standard library cannot read an attribute")]
            // SAFETY: the folder is open and the text ends with a zero. Without room for the attribute, its
            // length is told.
            let len =
                unsafe { libc::fgetxattr(dir.as_raw_fd(), kind.as_ptr(), std::ptr::null_mut(), 0) };
            if len > harmless {
                return Ok(true);
            }
            let e = io::Error::last_os_error();
            // It has none, or the file system has no such lists.
            if len < 0 && !matches!(e.raw_os_error(), Some(libc::ENODATA | libc::EOPNOTSUPP)) {
                return Err(e);
            }
        }
        Ok(false)
    }

    /// Opens what has this name in an open folder, whatever has the path of that folder now.
    fn open_in(dir: &fs::File, name: &OsStr) -> io::Result<fs::File> {
        let name = CString::new(name.as_bytes())?;
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        #[expect(unsafe_code, reason = "the standard library opens only by path")]
        // SAFETY: the folder is open, the name ends with a zero, and the file has no other owner.
        unsafe {
            match libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) {
                -1 => Err(io::Error::last_os_error()),
                file => Ok(fs::File::from_raw_fd(file)),
            }
        }
    }

    /// Gives the folder and all in it to this user and group, which only the administrator can do. Of `path`
    /// it takes only names: another user can have put something else there.
    pub(super) fn give(dir: &fs::File, path: &Path, uid: u32, gid: u32) -> io::Result<()> {
        for entry in fs::read_dir(path)? {
            let name = entry?.file_name();
            let file = open_in(dir, &name)?;
            if file.metadata()?.is_dir() {
                give(&file, &path.join(name), uid, gid)?;
            } else {
                fchown(&file, Some(uid), Some(gid))?;
            }
        }
        fchown(dir, Some(uid), Some(gid))
    }

    /// Why nobody but this user may enter the new folder, if so.
    fn why_closed(new: &fs::File, old: &Path, was: &fs::Metadata) -> Option<String> {
        if old.is_symlink() {
            return Some(
                "the old folder was a link, and those around its target may be closed".into(),
            );
        }
        #[cfg(target_os = "linux")]
        for (dir, which) in [(None, "old"), (Some(new), "new")] {
            let has = match dir {
                Some(dir) => has_access_list(dir),
                None => fs::File::open(old).and_then(|old| has_access_list(&old)),
            };
            match has {
                Ok(false) => {}
                Ok(true) => return Some(format!("the {which} folder has an access list")),
                Err(e) => {
                    return Some(format!(
                        "the access list of the {which} folder cannot be read: {e}"
                    ))
                }
            }
        }
        let e = take_group(new, was).err()?;
        // The group makes no difference when it may do what all others may.
        let mode = was.permissions().mode();
        if (mode >> 3) & 7 == mode & 7 && mode & PASSES_ITS_GROUP_ON == 0 {
            return None;
        }
        Some(format!("the new folder could not get the group {} of the old one: {e}", was.gid()))
    }

    pub(super) fn take_rights(path: &Path, old: &Path) -> io::Result<()> {
        let was = fs::metadata(old)?;
        // Or the program that searches it, under a user of its own, could not enter it after a rebuild by the
        // administrator. Another user cannot give it away, and keeps it.
        let new = &open_dir(path)?;
        if new.metadata()?.uid() == 0 && was.uid() != 0 {
            give(new, path, was.uid(), was.gid())?;
        }
        if let Some(why) = why_closed(new, old, &was) {
            crate::log!(
                "talonsearch: only its own user can open {} now, as {why}. Let others in by hand",
                old.display()
            );
            return set_mode(new, 0o700);
        }
        // The new folder is this user's, also when the old one was of another who could do less.
        set_mode(new, (was.permissions().mode() & 0o7777) | 0o700)
    }

    /// Not every file system can change a mode, and there is nothing to change when it is right.
    fn set_mode(dir: &fs::File, mode: u32) -> io::Result<()> {
        if dir.metadata()?.permissions().mode() & 0o7777 == mode {
            return Ok(());
        }
        dir.set_permissions(fs::Permissions::from_mode(mode))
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
        const LIST: &std::ffi::CStr = c"system.posix_acl_access";
        const FOR_NEW: &std::ffi::CStr = c"system.posix_acl_default";
        let root = std::env::temp_dir().join(format!("talon_lists_{}", std::process::id()));
        for (of_old, inherited) in
            [(None, false), (Some(LIST), false), (Some(FOR_NEW), false), (None, true)]
        {
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            let (old, new) = (root.join("old"), root.join("new"));
            fs::create_dir(&old).unwrap();
            fs::set_permissions(&old, fs::Permissions::from_mode(0o750)).unwrap();
            if let Some(kind) = of_old {
                if let Err(e) = set_list(&old, kind) {
                    return println!("this file system has no access lists: {e}");
                }
            }
            if inherited {
                set_list(&root, FOR_NEW).unwrap();
            }
            create_dir_for(&new, &old).unwrap();
            assert_eq!(fs::metadata(&new).unwrap().mode() & 0o777, 0o700);
            take_rights(&new, &old).unwrap();
            let is_open = of_old.is_none() && !inherited;
            let wanted = if is_open { 0o750 } else { 0o700 };
            let mode = fs::metadata(&new).unwrap().mode() & 0o777;
            assert_eq!(mode, wanted, "old {of_old:?}, inherited {inherited}");
        }
        fs::remove_dir_all(&root).unwrap();
    }

    /// Only the administrator can see it, as nobody else can give a folder away.
    #[test]
    fn the_user_of_an_index_keeps_it_when_the_administrator_rebuilds_it() {
        const NOBODY: u32 = 65_534;
        let root = std::env::temp_dir().join(format!("talon_owner_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let (old, new) = (root.join("old"), root.join("new"));
        fs::create_dir(&old).unwrap();
        fs::set_permissions(&old, fs::Permissions::from_mode(0o750)).unwrap();
        if std::os::unix::fs::chown(&old, Some(NOBODY), Some(NOBODY)).is_ok() {
            create_dir_for(&new, &old).unwrap();
            fs::create_dir(new.join("seg_1")).unwrap();
            fs::write(new.join("seg_1/meta.json"), "").unwrap();
            take_rights(&new, &old).unwrap();
            assert_eq!(fs::metadata(&new).unwrap().mode() & 0o777, 0o750);
            for path in [new.clone(), new.join("seg_1"), new.join("seg_1/meta.json")] {
                let m = fs::metadata(&path).unwrap();
                assert_eq!((m.uid(), m.gid()), (NOBODY, NOBODY), "{}", path.display());
            }
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_folder_in_the_place_of_a_link_stays_closed() {
        let root = std::env::temp_dir().join(format!("talon_link_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("far")).unwrap();
        let (old, new) = (root.join("old"), root.join("new"));
        std::os::unix::fs::symlink("far", &old).unwrap();
        create_dir_for(&new, &old).unwrap();
        take_rights(&new, &old).unwrap();
        assert_eq!(fs::metadata(&new).unwrap().mode() & 0o777, 0o700);
        fs::remove_dir_all(&root).unwrap();
    }

    /// The user of an index that the administrator rebuilds owns the folder around it.
    #[test]
    fn a_link_in_the_place_of_the_new_folder_changes_nothing() {
        let root = std::env::temp_dir().join(format!("talon_new_link_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("other")).unwrap();
        let (old, new) = (root.join("old"), root.join("new"));
        fs::create_dir(&old).unwrap();
        fs::set_permissions(&old, fs::Permissions::from_mode(0o777)).unwrap();
        fs::set_permissions(root.join("other"), fs::Permissions::from_mode(0o700)).unwrap();
        create_dir_for(&new, &old).unwrap();
        fs::remove_dir(&new).unwrap();
        std::os::unix::fs::symlink("other", &new).unwrap();
        assert!(unix::prepare_group(&new, &old).is_err() && take_rights(&new, &old).is_err());
        assert_eq!(fs::metadata(root.join("other")).unwrap().mode() & 0o777, 0o700);
        fs::remove_dir_all(&root).unwrap();
    }

    /// Also while it is given to its user, who owns the folder around it.
    #[test]
    fn only_what_is_in_the_open_folder_is_given_away() {
        let root = std::env::temp_dir().join(format!("talon_give_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (new, moved, other) = (root.join("new"), root.join("moved"), root.join("other"));
        for dir in [&new, &other] {
            fs::create_dir_all(dir.join("seg_1")).unwrap();
            fs::write(dir.join("seg_1/meta.json"), "").unwrap();
        }
        let open = unix::open_dir(&new).unwrap();
        fs::rename(&new, &moved).unwrap();
        std::os::unix::fs::symlink("other", &new).unwrap();
        let ours = fs::metadata(&other).unwrap();
        // Anyone can give a file to another group of their own.
        let to = other_group(ours.gid()).unwrap_or(ours.gid());
        unix::give(&open, &new, ours.uid(), to).unwrap();
        for name in ["", "seg_1", "seg_1/meta.json"] {
            let group = |dir: &Path| fs::metadata(dir.join(name)).unwrap().gid();
            assert_eq!((group(&moved), group(&other)), (to, ours.gid()), "{name}");
        }
        // A link in it leads nowhere, and a name that only the other one has is not found.
        std::os::unix::fs::symlink("../other", moved.join("link")).unwrap();
        assert!(unix::give(&open, &moved, ours.uid(), to).is_err());
        fs::write(other.join("more"), "").unwrap();
        assert!(unix::give(&open, &new, ours.uid(), to).is_err());
        fs::remove_dir_all(&root).unwrap();
    }

    /// A group of this user that is not `ours`, if there is one.
    fn other_group(ours: u32) -> Option<u32> {
        let groups = std::process::Command::new("id").arg("-G").output().unwrap().stdout;
        let groups = String::from_utf8(groups).unwrap();
        groups.split_whitespace().map(|g| g.parse().unwrap()).find(|g| *g != ours)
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
        // With one group only, there is no other to get.
        if let Some(other) = other_group(ours) {
            std::os::unix::fs::chown(&old, None, Some(other)).unwrap();
            unix::NO_CHOWN.set(true);
            create_dir_for(&new, &old).unwrap();
            take_rights(&new, &old).unwrap();
            let m = fs::metadata(&new).unwrap();
            assert_eq!((m.gid(), m.mode() & 0o777), (ours, 0o700));
            // Whoever is in neither group can enter this one, so the group does not matter.
            fs::set_permissions(&old, fs::Permissions::from_mode(0o755)).unwrap();
            take_rights(&new, &old).unwrap();
            unix::NO_CHOWN.set(false);
            assert_eq!(fs::metadata(&new).unwrap().mode() & 0o777, 0o755);
            // This user keeps the folder, whatever the owner of the old one could do.
            fs::set_permissions(&old, fs::Permissions::from_mode(0o570)).unwrap();
            take_rights(&new, &old).unwrap();
            assert_eq!(fs::metadata(&new).unwrap().mode() & 0o777, 0o770);
        }
        fs::remove_dir_all(&root).unwrap();
    }
}
