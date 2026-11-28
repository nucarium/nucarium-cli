//! Where each repository's remote is kept, out of the sessions' reach.
//!
//! A repository's `remote.origin.url` is in its config, which every session
//! of that repository can write. The daemon pushes every session's unsaved
//! work to its remote, from outside any session's sandbox, so it takes the
//! address from here instead: one small file per repository in the daemon's
//! config folder, which a session's sandbox can neither read nor write, and
//! which, unlike the state folder, may hold a path and an address.
//!
//! A record is written when `nucleate clone` makes the repository. The
//! repositories already there when this was first kept are learned once,
//! from their config, by [`Remotes::adopt`]'s sweep, which is then marked
//! done; after that, a repository with no record has no remote, whatever
//! its config says. One a session made itself is never given one.
//!
//! A repository moved to another folder (to its owner's) is the same folder
//! on disk: its record follows it there.

use crate::paths::{self, Dir};
use anyhow::{bail, Context, Result};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// The most of one record that is read.
const MAX_RECORD: u64 = 16 * 1024;
/// The most records looked through for one that moved.
const MAX_RECORDS: usize = 10_000;
/// The file whose presence says the repositories made before records were
/// kept have been learned, and no other is learned from its config.
const ADOPTED: &str = "adopted";

#[derive(Debug, Clone)]
pub(crate) struct Remotes {
    dir: PathBuf,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Record {
    /// The repository's git folder, resolved: what the record is of.
    repo: PathBuf,
    url: String,
    /// The folder itself, which a move does not change.
    dev: u64,
    ino: u64,
}

/// A record's file name: a hash of the repository's resolved path, which
/// the record holds as well, so that two that hash alike are told apart.
fn name_of(repo: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    // FNV-1a, 64 bits.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in repo.as_os_str().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}.json")
}

/// The folder a path names, as `(dev, ino)`.
fn identity(repo: &Path) -> Result<(u64, u64)> {
    let meta = std::fs::metadata(repo).with_context(|| format!("reading {}", repo.display()))?;
    Ok((meta.dev(), meta.ino()))
}

impl Remotes {
    pub(crate) fn at(dir: PathBuf) -> Remotes {
        Remotes { dir }
    }

    fn folder(&self) -> Result<Dir> {
        paths::create_private_dir(&self.dir)?;
        Dir::open(&self.dir, false).with_context(|| format!("opening {}", self.dir.display()))
    }

    fn read_record(folder: &Dir, name: &str) -> Result<Option<Record>> {
        let text = match folder.read_plain(name, MAX_RECORD) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("reading the remote kept for a repo"),
        };
        serde_json::from_str(&text)
            .map(Some)
            .context("reading the remote kept for a repo")
    }

    /// The remote kept for `repo`, a resolved git folder, if one is.
    fn read(&self, folder: &Dir, repo: &Path) -> Result<Option<String>> {
        let Some(record) = Self::read_record(folder, &name_of(repo))? else {
            return Ok(None);
        };
        if record.repo != repo {
            bail!("the remote kept for {} is another repo's", repo.display());
        }
        Ok(Some(record.url))
    }

    fn bytes(repo: &Path, url: &str) -> Result<Vec<u8>> {
        let (dev, ino) = identity(repo)?;
        Ok(serde_json::to_vec(&Record {
            repo: repo.to_path_buf(),
            url: url.to_string(),
            dev,
            ino,
        })?)
    }

    /// The record of a repository that was at another path and is now at
    /// `repo`, the same folder, moved: kept under its new path from now on.
    fn moved_here(&self, folder: &Dir, repo: &Path) -> Result<Option<String>> {
        let here = identity(repo)?;
        let names = folder.names(MAX_RECORDS + 1);
        if names.len() > MAX_RECORDS {
            bail!("too many remotes kept in {}", self.dir.display());
        }
        for name in names.iter().filter(|name| name.ends_with(".json")) {
            let Ok(Some(record)) = Self::read_record(folder, name) else {
                continue;
            };
            let still_there = identity(&record.repo).is_ok_and(|there| there == here);
            if (record.dev, record.ino) != here || record.repo == repo || still_there {
                continue;
            }
            return match folder.create_new(&name_of(repo), &Self::bytes(repo, &record.url)?) {
                Ok(()) => {
                    let _ = folder.unlink(name);
                    Ok(Some(record.url))
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    self.read(folder, repo)
                }
                Err(error) => Err(error).context("keeping the remote of a repo"),
            };
        }
        Ok(None)
    }

    /// The remote kept for `repo`, a resolved git folder. A repository with
    /// none gets `first()` kept as its remote, but only until [`adopt`] has
    /// run; after that it has none. Of two callers keeping one at once, the
    /// first to write it wins, and both get that one.
    ///
    /// [`adopt`]: Remotes::adopt
    pub(crate) fn get_or_learn(
        &self,
        repo: &Path,
        first: impl FnOnce() -> Result<String>,
    ) -> Result<String> {
        let folder = self.folder()?;
        if let Some(url) = self.read(&folder, repo)? {
            return Ok(url);
        }
        if let Some(url) = self.moved_here(&folder, repo)? {
            return Ok(url);
        }
        if Self::adopted_in(&folder)? {
            bail!(
                "no remote is kept for {}: only a repo nucleate clone made has one",
                repo.display()
            );
        }
        let url = first()?;
        match folder.create_new(&name_of(repo), &Self::bytes(repo, &url)?) {
            Ok(()) => Ok(url),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => self
                .read(&folder, repo)?
                .context("reading the remote kept for a repo"),
            Err(error) => Err(error).context("keeping the remote of a repo"),
        }
    }

    /// Keep `url` as the remote of `repo` from now on, in place of any kept
    /// before: for a repository just made, at a path an earlier one may
    /// have had.
    pub(crate) fn keep(&self, repo: &Path, url: &str) -> Result<()> {
        self.folder()?
            .replace(&name_of(repo), &Self::bytes(repo, url)?)
            .context("keeping the remote of a repo")
    }

    fn adopted_in(folder: &Dir) -> Result<bool> {
        match folder.look(ADOPTED) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error).context("reading the remotes kept"),
        }
    }

    /// True once [`Remotes::adopt`] has run.
    pub(crate) fn adopted(&self) -> Result<bool> {
        Self::adopted_in(&self.folder()?)
    }

    /// Learn no more remotes from a repository's config: from now on only
    /// `nucleate clone` keeps one. For after every repository already there
    /// has been looked at once.
    pub(crate) fn adopt(&self) -> Result<()> {
        match self.folder()?.create_new(ADOPTED, b"") {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(error).context("keeping the remotes"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Remotes;

    #[test]
    fn the_first_remote_kept_for_a_repo_is_the_one_it_keeps() {
        let dir = tempfile::tempdir().unwrap();
        let remotes = Remotes::at(dir.path().join("remotes"));
        let repo = dir.path().join("web.git");
        std::fs::create_dir(&repo).unwrap();
        let first = remotes
            .get_or_learn(&repo, || Ok("https://github.com/octo/web.git".into()))
            .unwrap();
        assert_eq!(first, "https://github.com/octo/web.git");
        let later = remotes
            .get_or_learn(&repo, || Ok("https://elsewhere.example/web.git".into()))
            .unwrap();
        assert_eq!(later, "https://github.com/octo/web.git");
        // Another repo has a record of its own.
        let other = dir.path().join("api.git");
        std::fs::create_dir(&other).unwrap();
        let theirs = remotes
            .get_or_learn(&other, || Ok("https://github.com/octo/api.git".into()))
            .unwrap();
        assert_eq!(theirs, "https://github.com/octo/api.git");
        // A clone at the same path keeps its own.
        remotes
            .keep(&repo, "https://github.com/octo/new.git")
            .unwrap();
        let now = remotes.get_or_learn(&repo, || unreachable!()).unwrap();
        assert_eq!(now, "https://github.com/octo/new.git");
    }

    #[test]
    fn once_adopted_a_repo_with_no_record_learns_none() {
        let dir = tempfile::tempdir().unwrap();
        let remotes = Remotes::at(dir.path().join("remotes"));
        let old = dir.path().join("old.git");
        std::fs::create_dir(&old).unwrap();
        remotes
            .get_or_learn(&old, || Ok("https://github.com/octo/old.git".into()))
            .unwrap();
        assert!(!remotes.adopted().unwrap());
        remotes.adopt().unwrap();
        assert!(remotes.adopted().unwrap());

        let new = dir.path().join("new.git");
        std::fs::create_dir(&new).unwrap();
        assert!(remotes
            .get_or_learn(&new, || Ok("https://elsewhere.example/new.git".into()))
            .is_err());
        // One nucleate clone made still has its own, and the old one keeps
        // the one it had.
        remotes
            .keep(&new, "https://github.com/octo/new.git")
            .unwrap();
        let kept = remotes.get_or_learn(&new, || unreachable!()).unwrap();
        assert_eq!(kept, "https://github.com/octo/new.git");
        let old_kept = remotes.get_or_learn(&old, || unreachable!()).unwrap();
        assert_eq!(old_kept, "https://github.com/octo/old.git");
    }

    #[test]
    fn a_repo_moved_to_another_folder_keeps_its_remote() {
        let dir = tempfile::tempdir().unwrap();
        let remotes = Remotes::at(dir.path().join("remotes"));
        let flat = dir.path().join("web.git");
        std::fs::create_dir(&flat).unwrap();
        remotes
            .keep(&flat, "https://github.com/octo/web.git")
            .unwrap();
        remotes.adopt().unwrap();
        let owner = dir.path().join("octo");
        std::fs::create_dir(&owner).unwrap();
        let moved = owner.join("web.git");
        std::fs::rename(&flat, &moved).unwrap();
        let kept = remotes.get_or_learn(&moved, || unreachable!()).unwrap();
        assert_eq!(kept, "https://github.com/octo/web.git");
        // Another folder made where it was is not it.
        std::fs::create_dir(&flat).unwrap();
        assert!(remotes
            .get_or_learn(&flat, || Ok("https://elsewhere.example/web.git".into()))
            .is_err());
    }

    #[test]
    fn a_record_that_names_another_repo_is_not_used() {
        let dir = tempfile::tempdir().unwrap();
        let remotes = Remotes::at(dir.path().join("remotes"));
        let repo = dir.path().join("web.git");
        std::fs::create_dir(&repo).unwrap();
        remotes
            .keep(&repo, "https://github.com/octo/web.git")
            .unwrap();
        let file = std::fs::read_dir(dir.path().join("remotes"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        std::fs::write(
            &file,
            r#"{"repo":"/elsewhere/web.git","url":"https://elsewhere.example/web.git","dev":1,"ino":1}"#,
        )
        .unwrap();
        assert!(remotes.get_or_learn(&repo, || unreachable!()).is_err());
    }
}
