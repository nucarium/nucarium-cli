//! Where each repository's remote is kept, out of the sessions' reach.
//!
//! A repository's `remote.origin.url` is in its config, which every session
//! of that repository can write. The daemon pushes every session's unsaved
//! work to its remote, from outside any session's sandbox, so it takes the
//! address from here instead: one small file per repository in the daemon's
//! cache folder, which no session's sandbox can write and which, unlike the
//! state folder, may hold a path and an address. It is written when
//! `nucleate clone` makes the repository, or, for one made before this was
//! kept or after the folder was cleared, the first time its remote is
//! needed, from its config then, if the check takes that address.

use crate::paths::{self, Dir};
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

/// The most of one record that is read.
const MAX_RECORD: u64 = 16 * 1024;

#[derive(Debug, Clone)]
pub(crate) struct Remotes {
    dir: PathBuf,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Record {
    /// The repository's git folder, resolved: what the record is of.
    repo: PathBuf,
    url: String,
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

impl Remotes {
    pub(crate) fn at(dir: PathBuf) -> Remotes {
        Remotes { dir }
    }

    fn folder(&self) -> Result<Dir> {
        paths::create_private_dir(&self.dir)?;
        Dir::open(&self.dir, false).with_context(|| format!("opening {}", self.dir.display()))
    }

    /// The remote kept for `repo`, a resolved git folder, if one is.
    fn read(&self, folder: &Dir, repo: &Path) -> Result<Option<String>> {
        let text = match folder.read_plain(&name_of(repo), MAX_RECORD) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("reading the remote kept for a repo"),
        };
        let record: Record =
            serde_json::from_str(&text).context("reading the remote kept for a repo")?;
        if record.repo != repo {
            bail!("the remote kept for {} is another repo's", repo.display());
        }
        Ok(Some(record.url))
    }

    fn bytes(repo: &Path, url: &str) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&Record {
            repo: repo.to_path_buf(),
            url: url.to_string(),
        })?)
    }

    /// The remote kept for `repo`, or, when none is, `first()` kept as its
    /// remote from now on. Of two callers keeping one at once, the first to
    /// write it wins, and both get that one.
    pub(crate) fn get_or_keep(
        &self,
        repo: &Path,
        first: impl FnOnce() -> Result<String>,
    ) -> Result<String> {
        let folder = self.folder()?;
        if let Some(url) = self.read(&folder, repo)? {
            return Ok(url);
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
}

#[cfg(test)]
mod tests {
    use super::Remotes;

    #[test]
    fn the_first_remote_kept_for_a_repo_is_the_one_it_keeps() {
        let dir = tempfile::tempdir().unwrap();
        let remotes = Remotes::at(dir.path().join("remotes"));
        let repo = dir.path().join("web.git");
        let first = remotes
            .get_or_keep(&repo, || Ok("https://github.com/octo/web.git".into()))
            .unwrap();
        assert_eq!(first, "https://github.com/octo/web.git");
        let later = remotes
            .get_or_keep(&repo, || Ok("https://elsewhere.example/web.git".into()))
            .unwrap();
        assert_eq!(later, "https://github.com/octo/web.git");
        // Another repo has a record of its own.
        let other = dir.path().join("api.git");
        let theirs = remotes
            .get_or_keep(&other, || Ok("https://github.com/octo/api.git".into()))
            .unwrap();
        assert_eq!(theirs, "https://github.com/octo/api.git");
        // A clone at the same path keeps its own.
        remotes
            .keep(&repo, "https://github.com/octo/new.git")
            .unwrap();
        let now = remotes.get_or_keep(&repo, || unreachable!()).unwrap();
        assert_eq!(now, "https://github.com/octo/new.git");
    }

    #[test]
    fn a_record_that_names_another_repo_is_not_used() {
        let dir = tempfile::tempdir().unwrap();
        let remotes = Remotes::at(dir.path().join("remotes"));
        let repo = dir.path().join("web.git");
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
            r#"{"repo":"/elsewhere/web.git","url":"https://elsewhere.example/web.git"}"#,
        )
        .unwrap();
        assert!(remotes.get_or_keep(&repo, || unreachable!()).is_err());
    }
}
