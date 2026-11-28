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
//! repositories already in a nucleus when the daemon first looks at it are
//! learned once, from their config, by its sweep ([`Remotes::adopt`]),
//! which then marks that nucleus done; after that, a repository there with
//! no record has no remote, whatever its config says. One a session made
//! itself is never given one. One the sweep could not learn then, refused
//! by the check, say, is noted as waiting, and learns its remote from its
//! config the first time it passes the check, as long as it is still the
//! same folder.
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

#[derive(Debug, Clone)]
pub(crate) struct Remotes {
    dir: PathBuf,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Record {
    /// The repository's git folder, resolved: what the record is of.
    repo: PathBuf,
    /// None while the repository waits to learn its remote from its config.
    #[serde(default)]
    url: Option<String>,
    /// The folder itself, which a move does not change.
    dev: u64,
    ino: u64,
}

/// FNV-1a, 64 bits, of a path.
fn hash_of(path: &Path) -> u64 {
    use std::os::unix::ffi::OsStrExt;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in path.as_os_str().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// A record's file name: a hash of the repository's resolved path, which
/// the record holds as well, so that two that hash alike are told apart.
fn name_of(repo: &Path) -> String {
    format!("{:016x}.json", hash_of(repo))
}

/// The name of the file whose presence says a nucleus's repositories have
/// been swept: a hash of its repos folder, resolved, which the file holds.
fn mark_of(nucleus: &Path) -> String {
    format!("adopted-{:016x}", hash_of(nucleus))
}

/// The folder a path names, as `(dev, ino)`.
fn identity(repo: &Path) -> Result<(u64, u64)> {
    let meta = std::fs::metadata(repo).with_context(|| format!("reading {}", repo.display()))?;
    Ok((meta.dev(), meta.ino()))
}

/// What is kept for a repository.
enum Kept {
    /// Its remote.
    At(String),
    /// Nothing yet: it learns its remote from its config once it passes the
    /// check, while it is still this folder.
    Waiting { dev: u64, ino: u64 },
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

    /// What is kept for `repo`, a resolved git folder, if anything is.
    fn read(&self, folder: &Dir, repo: &Path) -> Result<Option<Kept>> {
        let Some(record) = Self::read_record(folder, &name_of(repo))? else {
            return Ok(None);
        };
        if record.repo != repo {
            bail!("the remote kept for {} is another repo's", repo.display());
        }
        Ok(Some(match record.url {
            Some(url) => Kept::At(url),
            None => Kept::Waiting {
                dev: record.dev,
                ino: record.ino,
            },
        }))
    }

    fn bytes(repo: &Path, url: Option<&str>) -> Result<Vec<u8>> {
        let (dev, ino) = identity(repo)?;
        Ok(serde_json::to_vec(&Record {
            repo: repo.to_path_buf(),
            url: url.map(str::to_string),
            dev,
            ino,
        })?)
    }

    /// The record of a repository that was at another path and is now at
    /// `repo`, the same folder, moved: kept under its new path from now on.
    fn moved_here(&self, folder: &Dir, repo: &Path) -> Result<Option<Kept>> {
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
            return match folder
                .create_new(&name_of(repo), &Self::bytes(repo, record.url.as_deref())?)
            {
                Ok(()) => {
                    let _ = folder.unlink(name);
                    self.read(folder, repo)
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    self.read(folder, repo)
                }
                Err(error) => Err(error).context("keeping the remote of a repo"),
            };
        }
        Ok(None)
    }

    /// What is kept for `repo`, here or under the path it was moved from.
    fn kept(&self, folder: &Dir, repo: &Path) -> Result<Option<Kept>> {
        match self.read(folder, repo)? {
            Some(kept) => Ok(Some(kept)),
            None => self.moved_here(folder, repo),
        }
    }

    /// The remote kept for `repo`, a resolved git folder. A repository with
    /// none gets `first()` kept as its remote while `may_learn` (its nucleus
    /// has not been swept), or while it waits to learn one and is still the
    /// folder that waits; otherwise it has none. Of two callers keeping one
    /// at once for a repository with no record, the first to write it wins,
    /// and both get that one.
    pub(crate) fn get_or_learn(
        &self,
        repo: &Path,
        may_learn: bool,
        first: impl FnOnce() -> Result<String>,
    ) -> Result<String> {
        let folder = self.folder()?;
        match self.kept(&folder, repo)? {
            Some(Kept::At(url)) => Ok(url),
            Some(Kept::Waiting { dev, ino }) => {
                if identity(repo)? != (dev, ino) {
                    bail!(none_kept(repo));
                }
                let url = first()?;
                folder
                    .replace(&name_of(repo), &Self::bytes(repo, Some(&url))?)
                    .context("keeping the remote of a repo")?;
                Ok(url)
            }
            None if !may_learn => bail!(none_kept(repo)),
            None => {
                let url = first()?;
                match folder.create_new(&name_of(repo), &Self::bytes(repo, Some(&url))?) {
                    Ok(()) => Ok(url),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                        match self.read(&folder, repo)? {
                            Some(Kept::At(url)) => Ok(url),
                            _ => bail!(none_kept(repo)),
                        }
                    }
                    Err(error) => Err(error).context("keeping the remote of a repo"),
                }
            }
        }
    }

    /// Keep `url` as the remote of `repo` from now on, in place of any kept
    /// before: for a repository just made, at a path an earlier one may
    /// have had.
    pub(crate) fn keep(&self, repo: &Path, url: &str) -> Result<()> {
        self.folder()?
            .replace(&name_of(repo), &Self::bytes(repo, Some(url))?)
            .context("keeping the remote of a repo")
    }

    /// Keep `url` as the remote of `repo` if it has none: for one cloned
    /// again from where it is already. True if it was kept; false if the
    /// repository already had one, which it keeps.
    pub(crate) fn keep_if_none(&self, repo: &Path, url: &str) -> Result<bool> {
        let folder = self.folder()?;
        match self.kept(&folder, repo)? {
            Some(Kept::At(_)) => Ok(false),
            Some(Kept::Waiting { .. }) => {
                folder
                    .replace(&name_of(repo), &Self::bytes(repo, Some(url))?)
                    .context("keeping the remote of a repo")?;
                Ok(true)
            }
            None => match folder.create_new(&name_of(repo), &Self::bytes(repo, Some(url))?) {
                Ok(()) => Ok(true),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
                Err(error) => Err(error).context("keeping the remote of a repo"),
            },
        }
    }

    /// Note `repo`, a resolved git folder with nothing kept, as waiting to
    /// learn its remote: the sweep found it and could not learn it then.
    pub(crate) fn wait(&self, repo: &Path) -> Result<()> {
        let folder = self.folder()?;
        if self.kept(&folder, repo)?.is_some() {
            return Ok(());
        }
        match folder.create_new(&name_of(repo), &Self::bytes(repo, None)?) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(error).context("keeping the remote of a repo"),
        }
    }

    /// True once [`Remotes::adopt`] has run for the nucleus whose repos
    /// folder, resolved, is `nucleus`.
    pub(crate) fn adopted(&self, nucleus: &Path) -> Result<bool> {
        match self.folder()?.read_plain(&mark_of(nucleus), MAX_RECORD) {
            Ok(text) => Ok(Path::new(&text) == nucleus),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error).context("reading the remotes kept"),
        }
    }

    /// Learn no more remotes from the config of a repository in `nucleus`,
    /// a resolved repos folder: from now on only `nucleate clone` keeps one
    /// there, and a repository noted as waiting learns its own. For after
    /// every repository already there has been looked at once.
    pub(crate) fn adopt(&self, nucleus: &Path) -> Result<()> {
        let text = nucleus
            .to_str()
            .context("a nucleus whose path is not text")?;
        match self
            .folder()?
            .create_new(&mark_of(nucleus), text.as_bytes())
        {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(error).context("keeping the remotes"),
        }
    }
}

/// What a repository with no remote kept says when one is asked for.
fn none_kept(repo: &Path) -> String {
    format!(
        "no remote is kept for {}: clone it again with nucleate clone and its address",
        repo.display()
    )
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
            .get_or_learn(&repo, true, || Ok("https://github.com/octo/web.git".into()))
            .unwrap();
        assert_eq!(first, "https://github.com/octo/web.git");
        let later = remotes
            .get_or_learn(&repo, true, || {
                Ok("https://elsewhere.example/web.git".into())
            })
            .unwrap();
        assert_eq!(later, "https://github.com/octo/web.git");
        // Another repo has a record of its own.
        let other = dir.path().join("api.git");
        std::fs::create_dir(&other).unwrap();
        let theirs = remotes
            .get_or_learn(
                &other,
                true,
                || Ok("https://github.com/octo/api.git".into()),
            )
            .unwrap();
        assert_eq!(theirs, "https://github.com/octo/api.git");
        // A clone at the same path keeps its own.
        remotes
            .keep(&repo, "https://github.com/octo/new.git")
            .unwrap();
        let now = remotes
            .get_or_learn(&repo, false, || unreachable!())
            .unwrap();
        assert_eq!(now, "https://github.com/octo/new.git");
    }

    #[test]
    fn once_its_nucleus_is_adopted_a_repo_with_no_record_learns_none() {
        let dir = tempfile::tempdir().unwrap();
        let remotes = Remotes::at(dir.path().join("remotes"));
        let nucleus = dir.path().join("work/.repos");
        let other = dir.path().join("other/.repos");
        let old = dir.path().join("old.git");
        std::fs::create_dir(&old).unwrap();
        remotes
            .get_or_learn(&old, true, || Ok("https://github.com/octo/old.git".into()))
            .unwrap();
        assert!(!remotes.adopted(&nucleus).unwrap());
        remotes.adopt(&nucleus).unwrap();
        assert!(remotes.adopted(&nucleus).unwrap());
        // Each nucleus is adopted on its own.
        assert!(!remotes.adopted(&other).unwrap());

        let new = dir.path().join("new.git");
        std::fs::create_dir(&new).unwrap();
        assert!(remotes
            .get_or_learn(&new, false, || Ok(
                "https://elsewhere.example/new.git".into()
            ))
            .is_err());
        // One nucleate clone made still has its own, and the old one keeps
        // the one it had.
        remotes
            .keep(&new, "https://github.com/octo/new.git")
            .unwrap();
        let kept = remotes
            .get_or_learn(&new, false, || unreachable!())
            .unwrap();
        assert_eq!(kept, "https://github.com/octo/new.git");
        let old_kept = remotes
            .get_or_learn(&old, false, || unreachable!())
            .unwrap();
        assert_eq!(old_kept, "https://github.com/octo/old.git");
    }

    #[test]
    fn a_waiting_repo_learns_its_remote_later_while_it_is_the_same_folder() {
        let dir = tempfile::tempdir().unwrap();
        let remotes = Remotes::at(dir.path().join("remotes"));
        let repo = dir.path().join("web.git");
        std::fs::create_dir(&repo).unwrap();
        remotes.wait(&repo).unwrap();
        let learned = remotes
            .get_or_learn(
                &repo,
                false,
                || Ok("https://github.com/octo/web.git".into()),
            )
            .unwrap();
        assert_eq!(learned, "https://github.com/octo/web.git");
        // Learned once: later its config does not count.
        let later = remotes
            .get_or_learn(&repo, false, || unreachable!())
            .unwrap();
        assert_eq!(later, "https://github.com/octo/web.git");
        // Waiting is never noted over a remote already kept.
        remotes.wait(&repo).unwrap();
        let still = remotes
            .get_or_learn(&repo, false, || unreachable!())
            .unwrap();
        assert_eq!(still, "https://github.com/octo/web.git");

        // Another folder put where a waiting one was learns nothing.
        let api = dir.path().join("api.git");
        std::fs::create_dir(&api).unwrap();
        remotes.wait(&api).unwrap();
        std::fs::create_dir(dir.path().join("spare")).unwrap();
        std::fs::remove_dir(&api).unwrap();
        std::fs::rename(dir.path().join("spare"), &api).unwrap();
        assert!(remotes
            .get_or_learn(&api, false, || Ok(
                "https://elsewhere.example/api.git".into()
            ))
            .is_err());
    }

    #[test]
    fn cloning_again_keeps_a_remote_only_where_there_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let remotes = Remotes::at(dir.path().join("remotes"));
        let repo = dir.path().join("web.git");
        std::fs::create_dir(&repo).unwrap();
        assert!(remotes
            .keep_if_none(&repo, "https://github.com/octo/web.git")
            .unwrap());
        assert!(!remotes
            .keep_if_none(&repo, "https://elsewhere.example/web.git")
            .unwrap());
        let kept = remotes
            .get_or_learn(&repo, false, || unreachable!())
            .unwrap();
        assert_eq!(kept, "https://github.com/octo/web.git");
        // One waiting to learn takes the address it is cloned from.
        let api = dir.path().join("api.git");
        std::fs::create_dir(&api).unwrap();
        remotes.wait(&api).unwrap();
        assert!(remotes
            .keep_if_none(&api, "https://github.com/octo/api.git")
            .unwrap());
        let kept = remotes
            .get_or_learn(&api, false, || unreachable!())
            .unwrap();
        assert_eq!(kept, "https://github.com/octo/api.git");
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
        let owner = dir.path().join("octo");
        std::fs::create_dir(&owner).unwrap();
        let moved = owner.join("web.git");
        std::fs::rename(&flat, &moved).unwrap();
        let kept = remotes
            .get_or_learn(&moved, false, || unreachable!())
            .unwrap();
        assert_eq!(kept, "https://github.com/octo/web.git");
        // Another folder made where it was is not it.
        std::fs::create_dir(&flat).unwrap();
        assert!(remotes
            .get_or_learn(&flat, false, || Ok(
                "https://elsewhere.example/web.git".into()
            ))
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
        assert!(remotes
            .get_or_learn(&repo, false, || unreachable!())
            .is_err());
    }
}
