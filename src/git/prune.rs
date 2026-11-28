//! `git worktree prune`, done here rather than by git.
//!
//! Git removes the record of a worktree whose folder is gone, or whose
//! record has no `gitdir` file, by removing `worktrees/<id>` and all in it,
//! and it opens that folder through a link a session put in its place: the
//! folder the link names is emptied. Here every folder is opened by its
//! name in the one above, held open, never through a link; a link is
//! removed as an entry and what it names is left alone.

use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// How deep a worktree's record goes. Git's are two or three folders deep.
const MAX_DEPTH: usize = 32;
/// The most of a `gitdir` file that is read.
const MAX_GITDIR: usize = 4096;

fn last_error<T>() -> std::io::Result<T> {
    Err(std::io::Error::last_os_error())
}

fn c_name(name: &[u8]) -> std::io::Result<CString> {
    CString::new(name).map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))
}

/// A folder in `parent` (or the path itself, with none), opened never
/// through a link.
fn open_dir(parent: Option<&OwnedFd>, name: &[u8]) -> std::io::Result<OwnedFd> {
    let name = c_name(name)?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let at = parent.map_or(libc::AT_FDCWD, AsRawFd::as_raw_fd);
    // SAFETY: a descriptor we own, or AT_FDCWD, and a valid C string.
    let fd = unsafe { libc::openat(at, name.as_ptr(), flags) };
    if fd < 0 {
        return last_error();
    }
    // SAFETY: `openat` just returned this descriptor, and nothing else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The kind of an entry, its link not followed: `S_IFDIR`, `S_IFREG`, ...
fn kind(dir: &OwnedFd, name: &[u8]) -> std::io::Result<libc::mode_t> {
    let name = c_name(name)?;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: a descriptor we own, a valid C string, and room for a `stat`.
    let done = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if done != 0 {
        return last_error();
    }
    // SAFETY: filled by the successful call above.
    Ok(unsafe { stat.assume_init() }.st_mode & libc::S_IFMT)
}

/// The names in a folder, `.` and `..` aside.
fn names(dir: &OwnedFd) -> std::io::Result<Vec<Vec<u8>>> {
    // SAFETY: duplicates a descriptor we own; the listing owns the copy.
    let fd = unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if fd < 0 {
        return last_error();
    }
    // SAFETY: `fd` is ours; on success the listing owns it.
    let listing = unsafe { libc::fdopendir(fd) };
    if listing.is_null() {
        // SAFETY: `fdopendir` failed, so `fd` is still ours to close.
        unsafe { libc::close(fd) };
        return last_error();
    }
    let mut found = Vec::new();
    // SAFETY: `listing` is valid until `closedir`; each entry is valid
    // until the next `readdir`.
    unsafe {
        libc::rewinddir(listing);
        loop {
            let entry = libc::readdir(listing);
            if entry.is_null() {
                break;
            }
            let name = std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()).to_bytes();
            if name != b"." && name != b".." {
                found.push(name.to_vec());
            }
        }
        libc::closedir(listing);
    }
    Ok(found)
}

fn unlink(dir: &OwnedFd, name: &[u8], flags: libc::c_int) -> std::io::Result<()> {
    let name = c_name(name)?;
    // SAFETY: a descriptor we own and a valid C string.
    match unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), flags) } {
        0 => Ok(()),
        _ => last_error(),
    }
}

/// Remove the entry `name` of `parent`, and all in it when it is a folder,
/// never through a link.
fn remove_all(parent: &OwnedFd, name: &[u8], depth: usize) -> std::io::Result<()> {
    if kind(parent, name)? != libc::S_IFDIR {
        return unlink(parent, name, 0);
    }
    if depth > MAX_DEPTH {
        return Err(std::io::Error::other("too deep"));
    }
    let dir = open_dir(Some(parent), name)?;
    for child in names(&dir)? {
        remove_all(&dir, &child, depth + 1)?;
    }
    unlink(parent, name, libc::AT_REMOVEDIR)
}

/// The text of a small regular file in `dir`, never through a link.
fn read_small(dir: &OwnedFd, name: &[u8]) -> Option<Vec<u8>> {
    if kind(dir, name).ok()? != libc::S_IFREG {
        return None;
    }
    let c = c_name(name).ok()?;
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    // SAFETY: a descriptor we own and a valid C string.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), c.as_ptr(), flags) };
    if fd < 0 {
        return None;
    }
    // SAFETY: `openat` just returned this descriptor, and nothing else owns it.
    let file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    let mut text = Vec::new();
    use std::io::Read;
    file.take(MAX_GITDIR as u64 + 1)
        .read_to_end(&mut text)
        .ok()?;
    (text.len() <= MAX_GITDIR).then_some(text)
}

/// True when git would prune the record `entry` of `worktrees`: it is not
/// locked, and its `gitdir` file is missing or names nothing that is there.
fn stale(worktrees_path: &Path, record: &OwnedFd, entry: &[u8]) -> bool {
    if kind(record, b"locked").is_ok() {
        return false;
    }
    let Some(text) = read_small(record, b"gitdir") else {
        return true;
    };
    let text = String::from_utf8_lossy(&text);
    let named = text.trim_end_matches(['\n', '\r']);
    if named.is_empty() {
        return true;
    }
    let named = Path::new(named);
    let named = match named.is_absolute() {
        true => named.to_path_buf(),
        false => worktrees_path
            .join(std::ffi::OsStr::from_bytes(entry))
            .join(named),
    };
    !named.exists()
}

/// Prune the records of the worktrees of the repository whose common git
/// folder is `common`, as `git worktree prune` does. An entry that is not a
/// folder is removed; a link is removed and never followed.
pub(crate) fn prune(common: &Path) -> std::io::Result<()> {
    let repo = open_dir(None, common.as_os_str().as_bytes())?;
    let worktrees = match open_dir(Some(&repo), b"worktrees") {
        Ok(worktrees) => worktrees,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let worktrees_path = common.join("worktrees");
    for entry in names(&worktrees)? {
        if kind(&worktrees, &entry)? != libc::S_IFDIR {
            unlink(&worktrees, &entry, 0)?;
            continue;
        }
        let record = open_dir(Some(&worktrees), &entry)?;
        if stale(&worktrees_path, &record, &entry) {
            drop(record);
            remove_all(&worktrees, &entry, 0)?;
        }
    }
    drop(worktrees);
    // As git leaves it: no `worktrees` folder once none is left.
    let _ = unlink(&repo, b"worktrees", libc::AT_REMOVEDIR);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::prune;
    use std::fs;

    #[test]
    fn a_record_whose_worktree_is_gone_is_removed_and_a_link_is_never_followed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let common = root.join("web.git");
        let worktrees = common.join("worktrees");
        // A worktree that is still there.
        let live = root.join("live");
        fs::create_dir_all(&live).unwrap();
        fs::create_dir_all(worktrees.join("live/logs")).unwrap();
        fs::write(
            worktrees.join("live/gitdir"),
            format!("{}\n", live.join(".git").display()),
        )
        .unwrap();
        fs::write(live.join(".git"), "gitdir: x\n").unwrap();
        // One whose folder is gone.
        fs::create_dir_all(worktrees.join("gone/logs")).unwrap();
        fs::write(worktrees.join("gone/logs/HEAD"), "x\n").unwrap();
        fs::write(
            worktrees.join("gone/gitdir"),
            format!("{}\n", root.join("gone/.git").display()),
        )
        .unwrap();
        // A locked one.
        fs::create_dir_all(worktrees.join("locked")).unwrap();
        fs::write(worktrees.join("locked/locked"), "").unwrap();
        // A link to a folder the daemon can write, with no gitdir in it.
        let victim = root.join("victim");
        fs::create_dir_all(&victim).unwrap();
        fs::write(victim.join("keep.txt"), "kept\n").unwrap();
        std::os::unix::fs::symlink(&victim, worktrees.join("planted")).unwrap();
        // And a record holding a link to it.
        fs::create_dir_all(worktrees.join("holding")).unwrap();
        std::os::unix::fs::symlink(&victim, worktrees.join("holding/logs")).unwrap();

        prune(&common).unwrap();
        assert!(worktrees.join("live/gitdir").exists());
        assert!(worktrees.join("locked").exists());
        assert!(!worktrees.join("gone").exists());
        assert!(fs::symlink_metadata(worktrees.join("planted")).is_err());
        assert!(!worktrees.join("holding").exists());
        assert_eq!(
            fs::read_to_string(victim.join("keep.txt")).unwrap(),
            "kept\n"
        );
    }
}
