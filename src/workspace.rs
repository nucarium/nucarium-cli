//! Sessions, the repositories inside them, and the rules for removing either.
//!
//! Layout under the workspace root:
//!
//! ```text
//! .repos/<owner>/<repo>.git  bare clones of GitHub repos, under their owner
//! .repos/_/<repo>.git        bare clones from anywhere else
//! .worktrees/<session>/      one folder per session
//!     .workspace.json        the session's manifest
//!     <repo>/                a linked git worktree of one bare clone
//! .seeds/<owner>/<repo>/     untracked files copied into new worktrees
//! .seeds/_/<repo>/           the same, for a repo with no owner
//! ```
//!
//! A repo is available when its clone exists. A nucleus made before owner
//! folders has `.repos/<repo>.git`; those are still read, and moved into
//! their owner folders by [`Workspace::move_to_owner_folders`].

use crate::config::Config;
use crate::repos::transfer;
use crate::{git, github, paths};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

mod layout;

pub use layout::Moved;

const MANIFEST: &str = ".workspace.json";
/// What a session's agent is told of it, made from the manifest.
const AGENTS: &str = "AGENTS.md";
/// The most of a manifest that is read. A session can write its own, and
/// one with every repo of a nucleus in it is a few kilobytes.
const MAX_MANIFEST: u64 = 1024 * 1024;
/// Where the worktrees a session's subagents make go, inside the session.
pub(crate) const SUBWORKTREES: &str = ".subworktrees";
/// What an agent or an editor started in a session's folder leaves at its
/// root: its settings, caches and permissions, and the Finder's
/// `.DS_Store`. They are the tool's, not the session's work, and nearly
/// every session ends up holding some, so they are not "files outside its
/// repos": they keep no session, are not reported, and go with the folder
/// when it is removed. Each only as a plain file or a plain folder. A link
/// by one of these names may lead anywhere, and counts like any other
/// entry.
pub const SCAFFOLDING: &[&str] = &[
    ".claude",
    ".codex",
    ".cursor",
    ".gemini",
    ".vscode",
    ".mcp.json",
    ".DS_Store",
];
/// Beside the sessions, while their folders are kept: when that ends, in
/// seconds since 1970 (see [`Workspace::keep_sessions`]).
const KEEP: &str = ".keep-sessions";
/// How long [`Workspace::keep_sessions`] keeps them: longer than an agent
/// server takes to stop.
const KEEP_FOR: u64 = 180;
/// A repository's list of the seed files it wants, which it commits.
const WORKTREE_INCLUDE: &str = ".worktreeinclude";
/// The most of a `.worktreeinclude` that is read: a list of patterns.
const MAX_INCLUDE: u64 = 64 * 1024;
/// The most one seed file may hold: an `.env`, a local config.
const MAX_SEED: u64 = 64 * 1024 * 1024;
/// The most of a worktree's `.git` file that is read: one line.
const MAX_POINTER: u64 = 4096;
/// Beside a checkout's worktree in [`Staging`], the branch git made for it.
const MADE_BRANCH: &str = ".branch";
/// What the folders checkouts make in the checkouts folder are named
/// beside: [`paths::temporary_name`] of it. A sweep removes nothing else.
const CHECKOUT: &str = "checkout";
/// Why git's record of a checked-out worktree is locked while the worktree
/// moves into its session.
const MOVING: &str = "moving into its session\n";
/// The most stale checkouts one sweep removes, and the most files or links
/// under a checkout's name.
const MAX_CHECKOUTS: usize = 1024;
/// The most of a repo's records of worktrees one sweep looks at.
const MAX_RECORDS: usize = 10_000;

/// How many folders a checkout makes in [`Staging`] before it gives up,
/// each one taken from it before it was locked.
const STAGING_TRIES: usize = 8;

/// A folder of nucleate's own in the nucleus, `.seeds/.checkouts` unless
/// the config names another, where git checks a worktree out before it is
/// moved into a session. A sandboxed session cannot write `.seeds`, so
/// nothing on the path git is given there can be swapped for a link. (In a
/// container, where sessions run unsandboxed with every right nucleate has
/// there, the config names one they can write: they gain nothing by it.)
/// Each checkout has a folder of its own, under a name no one can guess,
/// removed when done, and locked while in use, so that what a checkout
/// stopped part way left is told apart and swept: see
/// [`Workspace::sweep_checkouts`]. A session can open these folders, and so
/// lock them too; no lock is ever waited for, and a folder locked before
/// its checkout locked it is given up for another.
struct Staging {
    above: paths::Dir,
    name: String,
    dir: paths::Dir,
    path: PathBuf,
}

impl Staging {
    /// One in the checkouts folder `above`, whose path is `at`, on the
    /// volume `device` is, so that the worktree can be moved from it. An
    /// error, saying why, where there is none: the folder on another volume,
    /// or every folder made taken before it was locked.
    fn new(above: paths::Dir, at: &Path, device: u64) -> Result<Staging> {
        if above.identity()?.0 != device {
            bail!(
                "cannot check out in {}: it is on another volume than the sessions",
                at.display()
            );
        }
        for _ in 0..STAGING_TRIES {
            let name = paths::temporary_name(CHECKOUT);
            above
                .make_dir(&name, 0o700)
                .with_context(|| format!("cannot check out in {}", at.display()))?;
            let Ok(dir) = above.at(&name) else {
                continue;
            };
            // A sweep may have taken it, and removed it, before this lock.
            // Where locks do not work, no sweep takes it either.
            let ours = !matches!(dir.lock(true, false), Ok(false))
                && above
                    .at(&name)
                    .and_then(|now| Ok(now.identity()? == dir.identity()?))
                    .unwrap_or(false);
            if ours {
                return Ok(Staging {
                    path: at.join(&name),
                    above,
                    name,
                    dir,
                });
            }
            let _ = above.remove_dir(&name);
        }
        bail!("cannot check out in {}: it is busy", at.display())
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        // A worktree still here is left, with its note, for a sweep.
        if self.dir.names(2).iter().all(|name| name == MADE_BRANCH) {
            let _ = self.dir.unlink(MADE_BRANCH);
            let _ = self.above.remove_dir(&self.name);
        }
    }
}

/// Git's records of worktrees in a stale checkout folder, in one repo: the
/// ones to drop once the folder is gone, and whether one is kept because its
/// worktree had moved into a session.
struct Staged {
    records: paths::Dir,
    gone: Vec<String>,
    moved: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoInfo {
    pub label: String,
    pub bare: PathBuf,
    pub path: PathBuf,
    pub branch: String,
    pub base: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub name: String,
    pub branch: String,
    pub repos: BTreeMap<String, RepoInfo>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Available {
    pub repo: String,
    pub label: String,
    pub bare: PathBuf,
}

/// What `nucleate clone` made available, or found already there.
#[derive(Debug, Clone, Serialize)]
pub struct Cloned {
    #[serde(flatten)]
    pub repo: Available,
    pub already_present: bool,
}

pub struct Workspace {
    config: Config,
    repos_dir: PathBuf,
    sessions_dir: PathBuf,
    seeds_dir: PathBuf,
    /// Where new worktrees are checked out: see [`Staging`].
    checkouts_dir: PathBuf,
    /// Where GitHub's answers to "was this commit merged?" are remembered,
    /// for a caller that asks on a schedule.
    merges: Option<PathBuf>,
    /// The commits GitHub said were merged, as someone else asked it: when
    /// set, GitHub is not asked here, and a commit not among them was not.
    known_merged: Option<std::collections::BTreeSet<String>>,
    /// Folders that belong to something else, a driver that makes and
    /// removes its own worktrees. Nothing under one is removed, pruned,
    /// snapshotted or counted here. See [`Workspace::left_alone_because`]
    /// for the rule that does not depend on this list.
    protected: Vec<PathBuf>,
    /// How git is run: always guarded, in repositories vetted first. The
    /// daemon chooses its own vetting mode; `nucleate` always enforces.
    git: git::Git,
}

/// What a worktree holds that exists nowhere else. This is the one rule:
/// `nucleate` refuses to delete on it, and the daemon counts by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Unsaved {
    /// Changes that are not committed, untracked files included.
    pub uncommitted: bool,
    /// Commits on no remote: those ahead of the branch's upstream or, for a
    /// branch with none of its own, those no remote branch holds, unless
    /// this very commit is one of a merged pull request's.
    pub unpushed: u32,
    /// Whether `unpushed` was counted against an upstream.
    pub tracked: bool,
}

impl Unsaved {
    pub fn is_saved(&self) -> bool {
        !self.uncommitted && self.unpushed == 0
    }

    /// The same facts in words, for the person a removal was refused to.
    pub fn reasons(&self) -> Vec<String> {
        let mut reasons = Vec::new();
        if self.uncommitted {
            reasons.push("uncommitted changes".to_string());
        }
        match (self.unpushed, self.tracked) {
            (0, _) => {}
            (ahead, true) => reasons.push(format!("{ahead} unpushed commit(s)")),
            (_, false) => {
                reasons.push("HEAD is not on any remote branch or merged pull request".to_string())
            }
        }
        reasons
    }
}

impl Unsaved {
    /// What a worktree holds that exists nowhere else, by the one rule, from
    /// what git said of it and, only when that leaves it open, whether
    /// GitHub says its `HEAD` was merged: commits ahead of its own upstream
    /// when it tracks one; else none when `HEAD` is on a remote branch or in
    /// a merged pull request; else those on no remote, one at least.
    pub fn verdict(facts: &Facts, merged: impl FnOnce() -> bool) -> Unsaved {
        if facts.tracked {
            return Unsaved {
                uncommitted: facts.uncommitted,
                unpushed: facts.ahead,
                tracked: true,
            };
        }
        let unpushed = match facts.on_remote || merged() {
            true => 0,
            false => facts.alone.max(1),
        };
        Unsaved {
            uncommitted: facts.uncommitted,
            unpushed,
            tracked: false,
        }
    }
}

/// What git says of one worktree: everything [`Unsaved::verdict`] and the
/// questions about its pull requests need, and nothing GitHub says. For a
/// container's worktree it is found inside the container, and only these
/// facts cross to the host, which asks GitHub itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Facts {
    /// Changes that are not committed, untracked files included.
    pub uncommitted: bool,
    /// Its branch tracks a branch of its own on a remote, one that still
    /// exists and is not the remote's default branch.
    pub tracked: bool,
    /// The commits ahead of that branch; none when it tracks none.
    pub ahead: u32,
    /// `HEAD` is on a remote branch.
    pub on_remote: bool,
    /// The commits on no remote branch, counted only when it tracks none
    /// and `HEAD` is on no remote branch; else none.
    pub alone: u32,
    /// The commit `HEAD` names.
    pub head: String,
    /// `HEAD` is on the remote's default branch.
    pub on_default: bool,
    /// `owner/name` for a repo on GitHub.
    pub slug: Option<String>,
    /// A number made from what `git status` said, so that a change to what
    /// is not committed changes it. What git said is not kept.
    pub changes: u64,
}

/// One answer from GitHub about one commit, and when it was given: whether
/// it was merged, and the addresses of a merged pull request that holds it
/// and of an open one whose head it is.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Asked {
    merged: bool,
    at_s: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    merged_pull: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    open_pull: Option<String>,
}

/// The pull requests a worktree's commit is in, as far as GitHub said.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PullRequests {
    /// A merged pull request that holds the commit.
    pub merged: Option<String>,
    /// An open pull request whose head is the commit.
    pub open: Option<String>,
}

/// "Not merged" is asked again after this long. "Merged" never changes.
const ASK_AGAIN_AFTER_S: u64 = 3_600;
/// An answer nobody has needed for this long is forgotten.
const FORGET_AFTER_S: u64 = 30 * 86_400;

/// Held while `merged.json` is read, changed and written back. The reporter
/// and housekeeping each ask GitHub on a thread of their own and remember
/// what they heard in the one file; without it, one's answers could be
/// written over with a copy read before them.
static MERGES: Mutex<()> = Mutex::new(());

fn read_merges(file: &Path) -> BTreeMap<String, Asked> {
    fs::read_to_string(file)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Add one answer to `merged.json`: read afresh, so that what another thread
/// wrote since this one asked is kept, and written back whole. Answers no one
/// has needed for a month are dropped.
fn remember_merge(file: &Path, key: String, answer: Asked) {
    let _held = MERGES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let now_s = answer.at_s;
    let mut asked = read_merges(file);
    asked.retain(|_, earlier| now_s.saturating_sub(earlier.at_s) < FORGET_AFTER_S);
    asked.insert(key, answer);
    if let Ok(text) = serde_json::to_string(&asked) {
        let _ = paths::write_private(file, text.as_bytes());
    }
}

fn count(text: &str) -> Result<u32> {
    text.trim()
        .parse()
        .with_context(|| format!("git printed {text:?} where a count belongs"))
}

/// Seconds since 1970.
fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// Whether the time in [`KEEP`] is still to come, and no later than it could be.
fn still_kept(until: &str, now: u64) -> bool {
    until
        .trim()
        .parse::<u64>()
        .is_ok_and(|until| until > now && until <= now.saturating_add(KEEP_FOR))
}

fn valid_name(value: &str) -> bool {
    let mut chars = value.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// `owner/name` as a GitHub repo may be called.
pub(crate) fn valid_slug(value: &str) -> bool {
    value
        .split_once('/')
        .is_some_and(|(owner, name)| layout::valid_owner(owner) && valid_name(name))
}

fn valid_branch(value: &str) -> bool {
    let mut chars = value.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'))
        && !value.contains("..")
        && !value.ends_with('/')
}

/// A string from a manifest, for a line of `AGENTS.md`: the session wrote
/// the manifest, and nothing in it may start a line of its own there. Every
/// character that ends a line or is not printed becomes a space; a name, a
/// label or a branch nucleate wrote holds none.
fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            c if c.is_control() => ' ',
            '\u{2028}' | '\u{2029}' => ' ',
            c => c,
        })
        .collect()
}

/// Copy the seed at `src`, one of the owner's, to the entry `name` of the
/// worktree folder `into`, held open. The worktree is the repository's, and
/// what it commits may be a link: a folder on the way is never reached
/// through one, and a file or a link that is there is replaced as an entry,
/// never written through. A link among the seeds is copied as a link.
fn copy_seed(src: &Path, into: &paths::Dir, name: &str) -> Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(src)?;
        match into.look(name) {
            Ok(entry) if entry.dir => bail!("a folder is where {name} goes"),
            Ok(_) => into.unlink(name)?,
            Err(_) => {}
        }
        into.symlink(&target, name)?;
    } else if meta.is_dir() {
        let below = into.at_or_make(name, 0o777)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let Some(inner) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            copy_seed(&entry.path(), &below, &inner)?;
        }
    } else {
        // Never a pipe or a device, and never through a link swapped in.
        let looked = paths::look_regular(src)?;
        if looked.len > MAX_SEED {
            bail!("{} is too large to seed", src.display());
        }
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(
            &mut std::io::Read::take(paths::open_looked(src, &looked)?, MAX_SEED + 1),
            &mut bytes,
        )?;
        if bytes.len() as u64 > MAX_SEED {
            bail!("{} is too large to seed", src.display());
        }
        use std::os::unix::fs::PermissionsExt;
        into.replace_with_mode(name, &bytes, meta.permissions().mode() & 0o777)?;
    }
    Ok(())
}

/// GitHub, as the host asks it about the commits of its repos: with its
/// own token, and, when it is told where, with what GitHub said before
/// remembered. It reads nothing of a repository.
#[derive(Debug, Clone)]
pub struct GitHub {
    api: String,
    token_file: Option<PathBuf>,
    merges: Option<PathBuf>,
}

impl GitHub {
    pub fn new(api: String, token_file: Option<PathBuf>) -> GitHub {
        GitHub {
            api,
            token_file,
            merges: None,
        }
    }

    /// Remember GitHub's answers in `file`, as [`Workspace::remembering_merges`].
    pub fn remembering_merges(mut self, file: PathBuf) -> GitHub {
        self.merges = Some(file);
        self
    }

    /// Ask a stand-in on this machine in place of GitHub. Any other address
    /// is ignored.
    pub fn asking_at(mut self, url: &str) -> GitHub {
        if let Some(url) = github::stand_in(url) {
            self.api = url;
        }
        self
    }

    pub fn api(&self) -> &str {
        &self.api
    }

    pub fn token_file(&self) -> Option<&Path> {
        self.token_file.as_deref()
    }

    /// Whether GitHub says the commit `sha` of the repo `slug` names is one
    /// of a merged pull request's. No for a repo that is not on GitHub.
    pub fn merged_on_github(&self, slug: Option<&str>, sha: &str) -> bool {
        self.asked(&github::remote_of(slug), sha).merged
    }

    /// As [`Workspace::pull_requests`], from the facts git gave of it.
    pub fn pull_requests_from(&self, facts: &Facts) -> PullRequests {
        if facts.on_default || facts.slug.is_none() || (!facts.on_remote && facts.tracked) {
            return PullRequests::default();
        }
        let asked = self.asked(&github::remote_of(facts.slug.as_deref()), &facts.head);
        PullRequests {
            merged: asked.merged_pull.filter(|_| asked.merged),
            open: asked.open_pull,
        }
    }

    /// What GitHub said about a commit of the repo at `remote`: remembered
    /// when told where, asked again after an hour unless it was merged, and
    /// asked afresh each time otherwise.
    fn asked(&self, remote: &str, sha: &str) -> Asked {
        let now_s = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let ask = || {
            let found = github::lookup(&self.api, remote, sha, self.token_file.as_deref())
                .unwrap_or_default();
            Asked {
                merged: found.merged,
                at_s: now_s,
                merged_pull: found.merged_pull,
                open_pull: found.open_pull,
            }
        };
        let (Some(file), Some((owner, repo))) = (&self.merges, github::slug(remote)) else {
            return ask();
        };
        let key = format!("{owner}/{repo}@{sha}");
        match read_merges(file).get(&key) {
            Some(answer) if answer.merged => return answer.clone(),
            Some(answer) if now_s.saturating_sub(answer.at_s) < ASK_AGAIN_AFTER_S => {
                return answer.clone()
            }
            _ => {}
        }
        let answer = ask();
        remember_merge(file, key, answer.clone());
        answer
    }
}

impl Workspace {
    /// A workspace that runs git as `nucleate` does: guarded, with every
    /// repository's git data held to the nucleus's `.repos`, and a repository
    /// that fails the check refused, the call failing with why.
    pub fn new(config: Config) -> Self {
        let root = config.root.clone();
        let repos_dir = root.join(".repos");
        let checkouts_dir = root.join(&config.checkouts);
        let git = git::Git::Guarded(
            git::Guarded::new(Some(repos_dir.clone()), git::Vetting::Enforce).quiet(),
        );
        Workspace {
            config,
            repos_dir,
            sessions_dir: root.join(".worktrees"),
            seeds_dir: root.join(".seeds"),
            checkouts_dir,
            merges: None,
            known_merged: None,
            protected: Vec::new(),
            git,
        }
        .signing_in()
    }

    /// Run git the daemon's way: each repository vetted as its settings say,
    /// and refusals logged.
    pub fn guarded(mut self, git: git::Git) -> Self {
        self.git = git;
        self.signing_in()
    }

    /// Have git sign in to GitHub with the config's token file, when it
    /// names one, in place of the user's own credential helper for GitHub.
    fn signing_in(mut self) -> Self {
        if let git::Git::Guarded(guarded) = self.git {
            self.git = git::Git::Guarded(guarded.signing_in_to(
                &github::git_origin(&self.config.github_api),
                self.config.github_token_file.as_deref(),
            ));
        }
        self
    }

    /// Learn no repo's remote from its config: for what a session's agent
    /// starts, which may have set that config ([`git::Git::learning_no_remotes`]).
    pub fn learning_no_remotes(mut self) -> Self {
        self.git = self.git.learning_no_remotes();
        self
    }

    pub fn git(&self) -> &git::Git {
        &self.git
    }

    /// Leave everything under these folders alone. The daemon names the
    /// folders of every driver that owns its worktrees.
    pub fn leaving_alone(mut self, folders: Vec<PathBuf>) -> Self {
        self.protected = folders;
        self
    }

    /// A path with as much of it resolved as exists. A worktree whose folder
    /// is gone still has a place: the rest is kept as written.
    fn resolved(path: &Path) -> PathBuf {
        path.ancestors()
            .find_map(|above| {
                let below = path.strip_prefix(above).ok()?;
                Some(above.canonicalize().ok()?.join(below))
            })
            .unwrap_or_else(|| path.to_path_buf())
    }

    /// True for a path under a folder this workspace was told belongs to a
    /// driver that owns its worktrees.
    pub fn under_a_driver(&self, path: &Path) -> bool {
        let resolved = Self::resolved(path);
        self.protected
            .iter()
            .any(|folder| resolved.starts_with(folder))
    }

    /// Why a worktree is not this nucleus's own to change, or nothing when
    /// it is. Ownership is decided positively: the nucleus's own worktrees
    /// are the ones under its `.worktrees/`, where `nucleate` puts every one
    /// it makes. Anything else registered in one of its bare repos was made
    /// by a driver or by hand, whether or not the config names its folder.
    pub fn left_alone_because(&self, path: &Path) -> Option<&'static str> {
        if self.under_a_driver(path) {
            return Some("owned by a driver");
        }
        let resolved = Self::resolved(path);
        let sessions = Self::resolved(&self.sessions_dir);
        (resolved == sessions || !resolved.starts_with(&sessions))
            .then_some("not under this nucleus's .worktrees")
    }

    /// True for a worktree that is not this nucleus's own: it is never
    /// removed or snapshotted, and git's record of it is never pruned.
    pub fn leaves_alone(&self, path: &Path) -> bool {
        self.left_alone_because(path).is_some()
    }

    /// True when every worktree registered in a bare repo is this nucleus's
    /// own, so that pruning its records can drop nobody else's. Where git
    /// cannot say, it might not be.
    fn holds_only_its_own(&self, bare: &Path) -> bool {
        self.worktrees(bare).is_ok_and(|registered| {
            registered
                .iter()
                .all(|worktree| !self.leaves_alone(worktree) || self.staged(worktree))
        })
    }

    /// True for a worktree in a folder a checkout made in the checkouts
    /// folder: one being checked out, or left by a checkout stopped part way.
    fn staged(&self, path: &Path) -> bool {
        let checkouts = Self::resolved(&self.checkouts_dir);
        Self::resolved(path)
            .strip_prefix(&checkouts)
            .ok()
            .and_then(|inside| inside.components().next())
            .and_then(|first| first.as_os_str().to_str())
            .is_some_and(|first| paths::is_temporary_name(first, CHECKOUT))
    }

    /// The checkouts folder, held open: reached from the nucleus's root a
    /// folder at a time, never through a link. Its last part is made when
    /// `make` and it is missing.
    fn checkouts(&self, make: bool) -> std::io::Result<paths::Dir> {
        let root = &self.config.root;
        let above = self.checkouts_dir.parent().unwrap_or(root);
        let last = self
            .checkouts_dir
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| std::io::Error::other("not a folder's name"))?;
        let above = paths::Dir::beneath(root, above)?;
        if make {
            above.at_or_make(last, 0o700)
        } else {
            above.at(last)
        }
    }

    /// Remove what checkouts stopped before their worktree moved into a
    /// session left in the checkouts folder: a folder there named as a
    /// checkout names its own, that no running checkout holds locked.
    /// Nothing else in the folder is touched. The folder goes, all of it,
    /// never through a link, then git's records of the worktrees that were
    /// in it, and the branch git made. A record whose worktree had moved into its session
    /// is kept, and so is that branch. No lock is waited for: a folder
    /// someone else holds is left for a later sweep.
    fn sweep_checkouts(&self) {
        let Ok(above) = self.checkouts(false) else {
            return;
        };
        // Only what the sweep removes counts toward its limits: a folder
        // another holds, or any number of entries under a checkout's name
        // that are not folders, hide no stale checkout. Nothing is removed
        // until the listing is done, so that none is passed over.
        let mut left: Vec<(String, paths::Dir)> = Vec::new();
        let mut strays: Vec<String> = Vec::new();
        above.each_name(|name| {
            if !paths::is_temporary_name(name, CHECKOUT) {
                return true;
            }
            match above.look(name) {
                Ok(entry) if entry.dir => {
                    if let Ok(dir) = above.at(name) {
                        if dir.lock(true, false).unwrap_or(false) {
                            left.push((name.to_string(), dir));
                        }
                    }
                }
                Ok(_) if strays.len() < MAX_CHECKOUTS => strays.push(name.to_string()),
                _ => {}
            }
            left.len() < MAX_CHECKOUTS
        });
        // A file or a link: removed, never followed. A folder put in its
        // place since is not removed.
        for name in strays {
            let _ = above.unlink(&name);
        }
        if left.is_empty() {
            return;
        }
        let repos = self.available().unwrap_or_default();
        for (name, dir) in left {
            let branch = dir
                .read_plain(MADE_BRANCH, MAX_POINTER)
                .ok()
                .map(|text| text.trim_end().to_string())
                .filter(|branch| valid_branch(branch));
            let staged = [
                self.checkouts_dir.join(&name),
                Self::resolved(&self.checkouts_dir).join(&name),
            ];
            let held: Vec<(&Available, Staged)> = repos
                .iter()
                .filter_map(|item| Some((item, self.records_in(&item.bare, &staged, &dir)?)))
                .collect();
            if above.remove_all(&name).is_err() {
                continue;
            }
            for (_, found) in &held {
                for id in &found.gone {
                    let _ = found.records.remove_all(id);
                }
            }
            // A checkout is of one repo. Records that say otherwise were
            // written by something else, and no branch is deleted for them.
            if let (Some(branch), [(item, found)]) = (&branch, held.as_slice()) {
                if !found.moved {
                    let _ = self
                        .git
                        .try_bare(&item.bare, &["branch", "-D", "--", branch]);
                }
            }
        }
    }

    /// Git's records, in the bare repo `bare`, of worktrees in one of the
    /// folders `staged`, the stale checkout folder `dir` held open. Each
    /// record is reached from `.repos` held open, never through a link.
    /// Nothing when there is none.
    fn records_in(&self, bare: &Path, staged: &[PathBuf], dir: &paths::Dir) -> Option<Staged> {
        let repos = self.repos_dir.canonicalize().ok()?;
        let records = bare
            .canonicalize()
            .and_then(|bare| paths::Dir::beneath(&repos, &bare.join("worktrees")))
            .ok()?;
        let mut gone = Vec::new();
        let mut moved = false;
        let mut any = false;
        for id in records.names(MAX_RECORDS) {
            let Ok(record) = records.at(&id) else {
                continue;
            };
            let Ok(gitdir) = record.read_plain("gitdir", MAX_POINTER) else {
                continue;
            };
            let named = Path::new(gitdir.trim_end_matches(['\n', '\r']));
            let Some(inside) = staged
                .iter()
                .find_map(|folder| named.strip_prefix(folder).ok())
            else {
                continue;
            };
            any = true;
            // Stopped after the worktree moved into its session, and before
            // git's record was told where: the record is the worktree's.
            let here = inside
                .components()
                .next()
                .and_then(|part| part.as_os_str().to_str())
                .is_some_and(|worktree| dir.look(worktree).is_ok());
            let moving = record
                .read_plain("locked", MAX_POINTER)
                .is_ok_and(|why| why == MOVING);
            if moving && !here {
                moved = true;
            } else {
                gone.push(id);
            }
        }
        any.then_some(Staged {
            records,
            gone,
            moved,
        })
    }

    /// Remember GitHub's answers in `file`, so that counting unsaved work on
    /// a schedule asks about each commit once an hour at most, and never
    /// again once it was merged.
    /// Take these commits for the ones GitHub says were merged, and ask
    /// GitHub nothing: inside a container, where the host has asked it.
    pub fn knowing_merged(mut self, merged: &[String]) -> Self {
        self.known_merged = Some(merged.iter().cloned().collect());
        self
    }

    pub fn remembering_merges(mut self, file: PathBuf) -> Self {
        self.merges = Some(file);
        self
    }

    /// Ask a stand-in on this machine in place of GitHub, for its API and
    /// for the repositories git signs in to. Any other address is ignored.
    pub fn asking_github_at(mut self, url: &str) -> Self {
        if let Some(url) = github::stand_in(url) {
            self.config.github_api = url;
        }
        self.signing_in()
    }

    pub fn github_api(&self) -> &str {
        &self.config.github_api
    }

    pub fn github_token_file(&self) -> Option<&Path> {
        self.config.github_token_file.as_deref()
    }

    // ---- repositories -------------------------------------------------

    pub fn remote_url(&self, bare: &Path) -> String {
        self.git
            .try_bare(bare, &["config", "--get", "remote.origin.url"])
            .map(|o| o.stdout)
            .unwrap_or_default()
    }

    pub fn available(&self) -> Result<Vec<Available>> {
        let mut found = Vec::new();
        // In an owner folder, a repo is labelled by where it is.
        for (owner, name, path) in layout::nested(&self.repos_dir) {
            if self.listed(&path)? {
                found.push(Available {
                    label: layout::label(&owner, &name),
                    repo: name,
                    bare: path,
                });
            }
        }
        // Not moved to an owner folder yet: labelled by its remote, as before.
        for entry in fs::read_dir(&self.repos_dir)
            .into_iter()
            .flatten()
            .flatten()
        {
            let path = entry.path();
            let file = entry.file_name().to_string_lossy().to_string();
            let Some(name) = file.strip_suffix(".git").filter(|name| valid_name(name)) else {
                continue;
            };
            if !self.listed(&path)? {
                continue;
            }
            let refused = self.git.enforcing() && self.git.vet_bare(&path).is_some();
            let label = match refused {
                true => None,
                false => github::slug(&self.remote_url(&path)),
            }
            .map(|(owner, repo)| format!("{owner}/{repo}"))
            .unwrap_or_else(|| name.to_string());
            found.push(Available {
                repo: name.to_string(),
                label,
                bare: path,
            });
        }
        found.sort_by(|a, b| (&a.repo, &a.label).cmp(&(&b.repo, &b.label)));
        Ok(found)
    }

    /// Whether a folder in `.repos` is listed as a repo: a bare repo is, and
    /// so is one the daemon refuses, which is still one of the nucleus's,
    /// with every call in it refused.
    fn listed(&self, path: &Path) -> Result<bool> {
        if self.git.enforcing() && self.git.vet_bare(path).is_some() {
            return Ok(true);
        }
        let is_bare = self
            .git
            .try_bare(path, &["rev-parse", "--is-bare-repository"])?;
        Ok(is_bare.ok && is_bare.stdout == "true")
    }

    /// Find a repo by its label (`octo/demo`, or `demo` for one with no
    /// owner), or by its name alone (`demo`) when only one owner has a repo
    /// of that name. Case does not matter.
    fn lookup(&self, value: &str) -> Result<Available> {
        let available = self.available()?;
        if let Some(hit) = available
            .iter()
            .find(|a| a.label.eq_ignore_ascii_case(value))
        {
            return Ok(hit.clone());
        }
        let short = value.rsplit('/').next().unwrap_or(value);
        if !valid_name(short) {
            bail!("invalid repo name: {value:?}");
        }
        let not_here = || {
            anyhow!(
                "repo not available in {}: {value}",
                self.repos_dir.display()
            )
        };
        if value.contains('/') {
            return Err(not_here());
        }
        let mut named: Vec<Available> = available
            .into_iter()
            .filter(|a| a.repo.eq_ignore_ascii_case(value))
            .collect();
        match named.len() {
            0 => Err(not_here()),
            1 => Ok(named.remove(0)),
            _ => {
                let labels: Vec<&str> = named.iter().map(|a| a.label.as_str()).collect();
                bail!(
                    "{value} is more than one repo here: {}; name the one you mean",
                    labels.join(", ")
                )
            }
        }
    }

    /// Find a repo to add. One named `owner/name` that this nucleus does not
    /// have yet is fetched from GitHub first, with the box's GitHub sign-in,
    /// into its owner's folder.
    fn find_or_fetch(&self, value: &str) -> Result<Available> {
        let Some((owner, name)) = value.split_once('/') else {
            return self.lookup(value);
        };
        if !layout::valid_owner(owner) || !valid_name(name) {
            return self.lookup(value);
        }
        if let Some(hit) = self
            .available()?
            .into_iter()
            .find(|a| a.label.eq_ignore_ascii_case(value))
        {
            return Ok(hit);
        }
        let url = format!(
            "{}/{owner}/{name}.git",
            github::git_origin(&self.config.github_api)
        );
        match self.clone_into(&url, None, Some(owner)) {
            Ok(fetched) => Ok(fetched.repo),
            // Another session fetched the same repo at the same moment.
            Err(error) => self
                .available()?
                .into_iter()
                .find(|a| a.label.eq_ignore_ascii_case(value))
                .ok_or_else(|| error.context(format!("cannot fetch {value} from GitHub"))),
        }
    }

    /// `nucleate clone`: make a repo available, in its owner's folder. The
    /// bare repo fetches into remote-tracking refs, so a fetch never rewrites
    /// a branch a session has checked out, and records the remote's default
    /// branch. A repo already here is found, not cloned again.
    pub fn clone(&self, url: &str, name: Option<&str>) -> Result<Cloned> {
        self.clone_into(url, name, None)
    }

    /// As [`Workspace::clone`], into `owner`'s folder when it is given, else
    /// that of the URL's GitHub owner, else the folder for repos with none.
    fn clone_into(&self, url: &str, name: Option<&str>, owner: Option<&str>) -> Result<Cloned> {
        let name = match name {
            Some(name) => name.to_string(),
            None => {
                // The last part of the path, never the host.
                let path = match url.split_once("://") {
                    Some((_, rest)) => rest.split_once('/').map_or("", |(_, path)| path),
                    None => url,
                };
                let path = path.trim_end_matches('/');
                let path = path.strip_suffix(".git").unwrap_or(path);
                path.rsplit(['/', ':'])
                    .next()
                    .unwrap_or_default()
                    .to_string()
            }
        };
        if !valid_name(&name) {
            bail!("cannot name a repo {name:?} from {url:?}; pass --name");
        }
        // Only from an address the check takes, said here rather than by
        // refusing the repo once it is made: a folder on this machine is
        // none, and nor is ssh to a host that could be this machine.
        if !git::usable_remote(url) {
            bail!("cannot clone {url:?}: a repo is cloned from an https:// or ssh address");
        }
        let by_owner = owner.is_some();
        let owner = owner.map_or_else(|| layout::owner_of(url), str::to_string);
        let label = layout::label(&owner, &name);
        if let Some(have) = self
            .available()?
            .into_iter()
            .find(|a| a.label.eq_ignore_ascii_case(&label))
        {
            // A GitHub repo is the same repo by its owner and name. One with
            // no owner has only its name, so it must come from the same
            // place: the address kept for it, or, with none kept, any.
            let same_place = || match self.git.kept_remote(&have.bare) {
                Ok(kept) => kept.is_none_or(|kept| kept == url),
                Err(_) => self.remote_url(&have.bare) == url,
            };
            if owner != layout::NO_OWNER || same_place() {
                // `nucleate clone` keeps the address it is given, in place
                // of any kept before. One fetched from GitHub for a session
                // keeps one only where none is kept.
                match by_owner {
                    true => self.git.keep_remote_if_none(&have.bare, url).map(drop)?,
                    false => self.git.keep_remote(&have.bare, url)?,
                }
                return Ok(Cloned {
                    repo: have,
                    already_present: true,
                });
            }
            bail!("repo already available: {}", have.bare.display());
        }
        let owner_dir = layout::owner_dir(&self.repos_dir, &owner);
        let bare = owner_dir.join(format!("{name}.git"));
        if bare.exists() {
            bail!("repo already available: {}", bare.display());
        }
        let new_owner = !owner_dir.exists();
        fs::create_dir_all(&owner_dir)?;
        let made = self.git.init_bare(&bare);
        if made.is_err() && new_owner {
            let _ = fs::remove_dir(&owner_dir);
        }
        made?;
        let fetched = self
            .git
            .bare(&bare, &["remote", "add", "origin", url])
            .and_then(|_| {
                self.git.bare(
                    &bare,
                    &[
                        "config",
                        "remote.origin.fetch",
                        "+refs/heads/*:refs/remotes/origin/*",
                    ],
                )
            })
            .and_then(|_| self.git.keep_remote(&bare, url))
            .and_then(|_| {
                // As every transfer names it, so that no remote of the
                // repo's config named as the address is read in its place.
                let named = git::Remote::At(url.to_string()).named()?;
                let fetch = named.args(&[
                    "fetch",
                    "-q",
                    "--no-write-fetch-head",
                    git::REMOTE,
                    transfer::BRANCHES,
                ]);
                self.git.bare(&bare, &fetch)
            });
        if let Err(error) = fetched {
            let _ = fs::remove_dir_all(&bare);
            // Only if it is empty: another repo may be arriving in it.
            let _ = fs::remove_dir(&owner_dir);
            return Err(error);
        }
        // An empty remote has no head to record; sessions then start from "main".
        transfer::set_head(&self.git, &bare, &git::Remote::At(url.to_string()));
        let head = format!("refs/heads/{}", self.default_branch(&bare));
        let _ = self.git.try_bare(&bare, &["symbolic-ref", "HEAD", &head]);
        let owner = owner_dir
            .file_name()
            .map_or(owner, |have| have.to_string_lossy().to_string());
        Ok(Cloned {
            repo: Available {
                label: layout::label(&owner, &name),
                repo: name,
                bare,
            },
            already_present: false,
        })
    }

    fn default_branch(&self, bare: &Path) -> String {
        let head = self
            .git
            .try_bare(
                bare,
                &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
            )
            .map(|o| o.stdout)
            .unwrap_or_default();
        match head.strip_prefix("origin/") {
            Some(branch) if !branch.is_empty() => branch.to_string(),
            _ => "main".to_string(),
        }
    }

    /// Fetch every bare repo and drop branches deleted on the remote.
    pub fn refresh(&self) -> Result<Value> {
        let mut results = Vec::new();
        for item in self.available()? {
            let refused = self.git.enforcing().then(|| self.git.vet_bare(&item.bare));
            if let Some(refused) = refused.flatten() {
                results.push(json!({
                    "repo": item.repo, "ok": false,
                    "action": "refused", "reason": refused.reason.as_str(),
                }));
                continue;
            }
            let fetched = transfer::fetch_all(&self.git, &item.bare, transfer::LIMIT)?;
            let mut entry = json!({ "repo": item.repo, "ok": fetched.ok });
            if !fetched.ok {
                entry["error"] = json!(fetched.stderr);
            }
            results.push(entry);
        }
        Ok(Value::Array(results))
    }

    // ---- sessions -----------------------------------------------------

    /// Every session folder in the nucleus: its name and its path.
    pub fn sessions(&self) -> Vec<(String, PathBuf)> {
        let Ok(entries) = fs::read_dir(&self.sessions_dir) else {
            return Vec::new();
        };
        let mut found: Vec<(String, PathBuf)> = entries
            .flatten()
            // A link here leads to a folder that is not this nucleus's to
            // speak for or clean up, another session's say.
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .filter(|entry| entry.path().join(MANIFEST).is_file())
            .map(|entry| {
                (
                    entry.file_name().to_string_lossy().to_string(),
                    entry.path(),
                )
            })
            .collect();
        found.sort();
        found
    }

    /// Drop git's records of worktrees whose folders are gone. A prune
    /// drops every such record in a repo, so a repo that also holds a
    /// worktree that is not this nucleus's own is not pruned at all.
    pub fn prune_worktrees(&self) -> Result<()> {
        self.sweep_checkouts();
        for item in self.available()? {
            if self.holds_only_its_own(&item.bare) {
                let _ = self.git.try_bare(&item.bare, &["worktree", "prune"]);
            }
        }
        Ok(())
    }

    /// The checked-out worktrees of one bare repo.
    pub fn worktrees(&self, bare: &Path) -> Result<Vec<PathBuf>> {
        let listing = self.git.bare(bare, &["worktree", "list", "--porcelain"])?;
        // Entries are separated by blank lines; the bare repo itself is one of them.
        Ok(listing
            .split("\n\n")
            .filter(|entry| !entry.lines().any(|line| line == "bare"))
            .filter_map(|entry| {
                entry
                    .lines()
                    .find_map(|line| line.strip_prefix("worktree "))
            })
            .map(PathBuf::from)
            .collect())
    }

    pub fn load_manifest(session: &Path) -> Result<Manifest> {
        let path = session.join(MANIFEST);
        if !path.is_file() {
            bail!(
                "not a workspace session (no {MANIFEST}): {}",
                session.display()
            );
        }
        // Not through a link, and not without end: the session wrote it.
        let text = paths::read_plain(&path, MAX_MANIFEST)
            .with_context(|| format!("reading {}", path.display()))?;
        let mut manifest = Self::parse_manifest(&text, &path)?;
        Self::relocate(&mut manifest, session);
        Ok(manifest)
    }

    /// The manifest of the session folder `held` open, which is `session`:
    /// read from that very folder, so a link swapped in for the folder
    /// since it was opened is not followed.
    pub fn load_manifest_in(held: &paths::Dir, session: &Path) -> Result<Manifest> {
        let mut manifest = Self::read_manifest_in(held, session)?;
        Self::relocate(&mut manifest, session);
        Ok(manifest)
    }

    /// As [`Workspace::load_manifest_in`], as the file has it: a repo moved
    /// to its owner folder since it was written is still named where it was.
    fn read_manifest_in(held: &paths::Dir, session: &Path) -> Result<Manifest> {
        let path = session.join(MANIFEST);
        let text = held
            .read_plain(MANIFEST, MAX_MANIFEST)
            .with_context(|| format!("reading {}", path.display()))?;
        Self::parse_manifest(&text, &path)
    }

    fn parse_manifest(text: &str, path: &Path) -> Result<Manifest> {
        serde_json::from_str(text).with_context(|| format!("parsing {}", path.display()))
    }

    /// Have a manifest name each repo moved to its owner folder since it was
    /// written where it is now. The repos are those of the nucleus the
    /// session is in: its `.repos`, beside the `.worktrees` that holds it.
    fn relocate(manifest: &mut Manifest, session: &Path) {
        if let Some(nucleus) = session.parent().and_then(Path::parent) {
            layout::relocate_all(manifest, &nucleus.join(".repos"));
        }
    }

    /// A session's folder, held open: a folder directly in this nucleus's
    /// `.worktrees`, reached with no link followed in place of either. What
    /// is written to a session is written in the folder held, by name, so
    /// nothing a session leaves there can send it anywhere else.
    fn hold_session(&self, session: &Path) -> Result<paths::Dir> {
        let not_one = || {
            anyhow!(
                "not a session folder of this nucleus: {}",
                session.display()
            )
        };
        let name = session.file_name().and_then(|name| name.to_str());
        let name = name.ok_or_else(not_one)?;
        let directly = session.parent().is_some_and(|parent| {
            parent == self.sessions_dir
                || parent
                    .canonicalize()
                    .is_ok_and(|parent| self.sessions_dir.canonicalize().ok() == Some(parent))
        });
        if !directly {
            return Err(not_one());
        }
        paths::Dir::open(&self.sessions_dir, false)
            .and_then(|sessions| sessions.at(name))
            .with_context(|| format!("opening the session folder {}", session.display()))
    }

    /// A session's folder held open, and its manifest read from it.
    fn open_session(&self, session: &Path) -> Result<(paths::Dir, Manifest)> {
        let held = self.hold_session(session)?;
        if held.look(MANIFEST).is_err() {
            bail!(
                "not a workspace session (no {MANIFEST}): {}",
                session.display()
            );
        }
        let manifest = Self::load_manifest_in(&held, session)?;
        Ok((held, manifest))
    }

    /// Put a manifest in a session's folder, held open: a new file renamed
    /// over the old one, so whatever the session left under either name, a
    /// link included, is replaced and never written through.
    fn save_manifest(held: &paths::Dir, manifest: &Manifest) -> Result<()> {
        let text = serde_json::to_string_pretty(manifest)? + "\n";
        held.replace_shared(MANIFEST, text.as_bytes())
            .with_context(|| format!("writing {MANIFEST}"))
    }

    /// As [`Workspace::save_manifest`], for the session's `AGENTS.md`.
    fn write_agents(held: &paths::Dir, manifest: &Manifest) -> Result<()> {
        held.replace_shared(AGENTS, Self::agents_text(manifest).as_bytes())
            .with_context(|| format!("writing {AGENTS}"))
    }

    fn agents_text(manifest: &Manifest) -> String {
        let mut text = format!(
            "# Workspace session\n\nEach subdirectory is an independent git worktree on branch \
             `{}`. Work only inside them; never edit the bare repos under `../../.repos/`. Use \
             the nucleate MCP tools (`list_repos`, `add_repo`) to expand this session.\n\n",
            one_line(&manifest.branch)
        );
        for (name, info) in &manifest.repos {
            text.push_str(&format!(
                "- `{}/` — {} on `{}`\n",
                one_line(name),
                one_line(&info.label),
                one_line(&info.branch)
            ));
        }
        text
    }

    fn inside_sessions(&self, path: &Path) -> bool {
        path != self.sessions_dir && path.starts_with(&self.sessions_dir)
    }

    /// The session that `start` is inside, found by walking up to its manifest.
    pub fn find_session_root(&self, start: &Path) -> Result<PathBuf> {
        let start = start.canonicalize().unwrap_or_else(|_| start.to_path_buf());
        start
            .ancestors()
            .find(|dir| dir.join(MANIFEST).is_file() && self.inside_sessions(dir))
            .map(Path::to_path_buf)
            .ok_or_else(|| {
                anyhow!(
                    "not inside a workspace session under {}",
                    self.sessions_dir.display()
                )
            })
    }

    /// Resolve a session given by name or by path.
    pub fn session_dir(&self, value: &str) -> Result<PathBuf> {
        let given = Path::new(value);
        let candidate = if given.is_absolute() {
            given.to_path_buf()
        } else {
            let relative = std::env::current_dir()?.join(given);
            if relative.join(MANIFEST).is_file() {
                relative
            } else {
                self.sessions_dir.join(value)
            }
        };
        let resolved = candidate.canonicalize().unwrap_or(candidate);
        if !self.inside_sessions(&resolved) {
            bail!(
                "session must be under {}: {}",
                self.sessions_dir.display(),
                resolved.display()
            );
        }
        Ok(resolved)
    }

    /// Where the seeds for a repo are: `.seeds/<owner>/<name>/`, by its
    /// owner as its label has it (`_` for a repo with none), so a repo of
    /// the same name from another owner never gets them. A nucleus seeded
    /// before that has `.seeds/<name>/`, which is still used, but only
    /// while this nucleus has no other repo of that name and that folder
    /// cannot be an owner's: see [`Workspace::may_be_owners`].
    fn seed_root(&self, item: &Available) -> Result<Option<PathBuf>> {
        // A label read from a remote's address is a key only when it is a
        // name an owner folder and a repo folder may have.
        let (owner, name) = item
            .label
            .split_once('/')
            .filter(|(owner, name)| layout::valid_owner(owner) && valid_name(name))
            .unwrap_or((layout::NO_OWNER, item.repo.as_str()));
        let real_dir = |path: &Path| fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir());
        let keyed = self.seeds_dir.join(owner).join(name);
        if real_dir(&keyed) {
            return Ok(Some(keyed));
        }
        let flat = self.seeds_dir.join(&item.repo);
        if !real_dir(&flat) || self.may_be_owners(&item.repo) {
            return Ok(None);
        }
        let available = self.available()?;
        let same_name = available
            .iter()
            .filter(|other| other.repo.eq_ignore_ascii_case(&item.repo))
            .count();
        let an_owner = available.iter().any(|other| {
            other
                .label
                .split_once('/')
                .is_some_and(|(owner, _)| owner.eq_ignore_ascii_case(&item.repo))
        });
        Ok((same_name == 1 && !an_owner).then_some(flat))
    }

    /// True when `.seeds/<repo>` may hold other repos' seeds, as an owner
    /// folder does, whether or not that owner's repos are here now: `repo`
    /// is [`layout::NO_OWNER`]; or it could be an owner's name and the
    /// folder holds a folder whose name is not a dotfile's (a repo's seeds
    /// sit in one; a repo's own seeds are files and folders such as
    /// `.vscode`); or `.seeds` has a folder of that name spelled another
    /// way. Also true when the folder cannot be read.
    fn may_be_owners(&self, repo: &str) -> bool {
        if repo.eq_ignore_ascii_case(layout::NO_OWNER) {
            return true;
        }
        let Ok(seeds) = fs::read_dir(&self.seeds_dir) else {
            return true;
        };
        let is_dir = |path: &Path| fs::metadata(path).is_ok_and(|meta| meta.is_dir());
        let another_spelling = seeds.flatten().any(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            name != repo && name.eq_ignore_ascii_case(repo) && is_dir(&entry.path())
        });
        if another_spelling {
            return true;
        }
        if !layout::valid_owner(repo) {
            return false;
        }
        let Ok(flat) = fs::read_dir(self.seeds_dir.join(repo)) else {
            return true;
        };
        flat.flatten().any(|entry| {
            !entry.file_name().to_string_lossy().starts_with('.') && is_dir(&entry.path())
        })
    }

    /// Copy into a new worktree the seed files its repository's committed
    /// `.worktreeinclude` lists. A seed that would land through a link the
    /// repository commits is not copied, and is said so.
    fn copy_includes(&self, item: &Available, child: &Path) -> Result<()> {
        let Some(seed_root) = self.seed_root(item)? else {
            return Ok(());
        };
        // The repository's own file: not through a link, and not without end.
        let Ok(include) = paths::read_plain(&child.join(WORKTREE_INCLUDE), MAX_INCLUDE) else {
            return Ok(());
        };
        let worktree = paths::Dir::open(child, false)
            .with_context(|| format!("opening {}", child.display()))?;
        for raw in include.lines() {
            let pattern = raw.trim();
            let escapes = Path::new(pattern)
                .components()
                .any(|c| c == Component::ParentDir);
            if pattern.is_empty() || pattern.starts_with('#') || pattern.starts_with('/') || escapes
            {
                continue;
            }
            let full = format!(
                "{}/{}",
                glob::Pattern::escape(&seed_root.to_string_lossy()),
                pattern
            );
            for source in glob::glob(&full)?.flatten() {
                let relative = source.strip_prefix(&seed_root)?;
                // A name that is not text skips the whole seed.
                let Some(parts) = relative
                    .components()
                    .map(|part| match part {
                        Component::Normal(part) => part.to_str(),
                        _ => None,
                    })
                    .collect::<Option<Vec<&str>>>()
                else {
                    continue;
                };
                let Some((name, above)) = parts.split_last() else {
                    continue;
                };
                let copied = above
                    .iter()
                    .try_fold(None::<paths::Dir>, |at, part| {
                        at.as_ref()
                            .unwrap_or(&worktree)
                            .at_or_make(part, 0o777)
                            .map(Some)
                    })
                    .map_err(anyhow::Error::from)
                    .and_then(|at| copy_seed(&source, at.as_ref().unwrap_or(&worktree), name));
                if let Err(error) = copied {
                    eprintln!("nucleate: {} not seeded: {error:#}", relative.display());
                }
            }
        }
        Ok(())
    }

    pub fn add_repo(&self, session: &Path, repo: &str, branch: Option<&str>) -> Result<Value> {
        let (held, mut manifest) = self.open_session(session)?;
        let item = self.find_or_fetch(repo)?;
        if let Some(existing) = manifest.repos.get(&item.repo) {
            let same = existing.label.eq_ignore_ascii_case(&item.label)
                || Self::resolved(&existing.bare) == Self::resolved(&item.bare);
            if !same {
                bail!(
                    "this session already has {} from {}; {} cannot be added beside it",
                    item.repo,
                    existing.label,
                    item.label
                );
            }
            return Ok(json!({
                "repo": item.repo, "path": existing.path, "branch": existing.branch,
                "already_present": true,
            }));
        }
        let child = session.join(&item.repo);
        if held.look(&item.repo).is_ok() {
            bail!(
                "{} already exists but is not in the manifest",
                child.display()
            );
        }
        let branch = branch.unwrap_or(&manifest.branch).to_string();
        if !valid_branch(&branch) {
            bail!("invalid branch: {branch:?}");
        }
        let default = self.default_branch(&item.bare);
        let refspec = |b: &str| format!("+refs/heads/{b}:refs/remotes/origin/{b}");
        let fetched = transfer::fetch_one(&self.git, &item.bare, &refspec(&default))?;
        if !fetched.ok {
            bail!("git fetch of {} failed: {}", item.repo, fetched.stderr);
        }
        // Also fetch the requested branch, so one pushed from elsewhere is
        // resumed rather than silently recreated from the default branch.
        let _ = transfer::fetch_one(&self.git, &item.bare, &refspec(&branch));

        let has = |reference: String| -> Result<bool> {
            Ok(self
                .git
                .try_bare(&item.bare, &["show-ref", "--verify", "-q", &reference])?
                .ok)
        };
        let upstream = format!("origin/{branch}");
        let start = format!("origin/{default}");
        let (before, after): (Vec<&str>, Vec<&str>) = if has(format!("refs/heads/{branch}"))? {
            (vec![], vec![&branch])
        } else if has(format!("refs/remotes/origin/{branch}"))? {
            (vec!["-b", &branch, "--track"], vec![&upstream])
        } else {
            (vec!["-b", &branch], vec![&start])
        };
        let base = self.check_out(
            &item.bare,
            &held,
            &item.repo,
            &child,
            &before,
            &after,
            |at| {
                self.copy_includes(&item, at)?;
                self.git.tree(at, &["rev-parse", "HEAD"])
            },
        )?;

        let info = RepoInfo {
            label: item.label.clone(),
            bare: item.bare.clone(),
            path: child.clone(),
            branch,
            base,
        };
        manifest.repos.insert(item.repo.clone(), info.clone());
        Self::save_manifest(&held, &manifest)?;
        Self::write_agents(&held, &manifest)?;
        let mut out = serde_json::to_value(&info)?;
        out["repo"] = json!(item.repo);
        out["already_present"] = json!(false);
        Ok(out)
    }

    pub fn create_session(&self, name: &str, defaults: &[String]) -> Result<PathBuf> {
        if !valid_name(name) {
            bail!("invalid session name: {name:?}");
        }
        let session = self.sessions_dir.join(name);
        if session.exists() {
            bail!("session already exists: {}", session.display());
        }
        fs::create_dir_all(&session)?;
        let manifest = Manifest {
            name: name.to_string(),
            branch: format!("{}/{name}", self.config.branch_prefix),
            repos: BTreeMap::new(),
        };
        let held = self.hold_session(&session).inspect_err(|_| {
            let _ = fs::remove_dir(&session);
        })?;
        Self::save_manifest(&held, &manifest)?;
        Self::write_agents(&held, &manifest)?;
        for repo in defaults {
            if let Err(error) = self.add_repo(&session, repo, None) {
                if let Ok(partial) = Self::load_manifest(&session) {
                    for info in partial.repos.values() {
                        let path = info.path.to_string_lossy().to_string();
                        let _ = self
                            .git
                            .try_bare(&info.bare, &["worktree", "remove", "--force", &path]);
                    }
                }
                let _ = fs::remove_dir_all(&session);
                return Err(error);
            }
        }
        Ok(session)
    }

    /// What a worktree holds that exists nowhere else.
    pub fn unsaved(&self, child: &Path) -> Result<Unsaved> {
        // The daemon asks this on a schedule, beside an agent that is using
        // the same worktree. Without the optional lock, asking never makes
        // the agent's own `git add` or `git commit` find the index locked.
        let status = self
            .git
            .tree(child, &["--no-optional-locks", "status", "--porcelain"])?;
        let uncommitted = !status.is_empty();
        let common = self.git.tree(
            child,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        let common = Path::new(&common);
        if self.has_own_upstream(child, common)? {
            let ahead = self
                .git
                .tree(child, &["rev-list", "--count", "@{upstream}..HEAD"])?;
            return Ok(Unsaved {
                uncommitted,
                unpushed: count(&ahead)?,
                tracked: true,
            });
        }
        let mut unpushed = 0;
        if self
            .git
            .tree(child, &["branch", "-r", "--contains", "HEAD"])?
            .is_empty()
        {
            let head = self.git.tree(child, &["rev-parse", "HEAD"])?;
            if !self.merged(common, &head) {
                let alone = self.git.tree(
                    child,
                    &["rev-list", "--count", "HEAD", "--not", "--remotes"],
                )?;
                // HEAD is on no remote branch, so it is one of them at least.
                unpushed = count(&alone)?.max(1);
            }
        }
        Ok(Unsaved {
            uncommitted,
            unpushed,
            tracked: false,
        })
    }

    /// What git says of a worktree, for [`Unsaved::verdict`] and for the
    /// questions about its pull requests: asked inside a container for its
    /// worktrees, whose host asks GitHub itself. GitHub is not asked here.
    pub fn facts(&self, child: &Path) -> Result<Facts> {
        // Without the optional lock, as `unsaved` asks.
        let status = self
            .git
            .tree(child, &["--no-optional-locks", "status", "--porcelain"])?;
        let common = self.git.tree(
            child,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        let common = Path::new(&common);
        let tracked = self.has_own_upstream(child, common)?;
        let ahead = match tracked {
            true => count(
                &self
                    .git
                    .tree(child, &["rev-list", "--count", "@{upstream}..HEAD"])?,
            )?,
            false => 0,
        };
        let on_remote = !self
            .git
            .tree(child, &["branch", "-r", "--contains", "HEAD"])?
            .is_empty();
        let head = self.git.tree(child, &["rev-parse", "HEAD"])?;
        let alone = match tracked || on_remote {
            true => 0,
            false => count(&self.git.tree(
                child,
                &["rev-list", "--count", "HEAD", "--not", "--remotes"],
            )?)?,
        };
        let default = format!("refs/remotes/origin/{}", self.default_branch(common));
        let on_default = self
            .git
            .try_tree(child, &["merge-base", "--is-ancestor", &head, &default])?
            .ok;
        let slug = github::slug(&self.remote_url(common))
            .filter(|(owner, name)| layout::valid_owner(owner) && valid_name(name))
            .map(|(owner, name)| format!("{owner}/{name}"));
        Ok(Facts {
            uncommitted: !status.is_empty(),
            tracked,
            ahead,
            on_remote,
            alone,
            head,
            on_default,
            slug,
            changes: crate::driver::fnv(status.as_bytes()),
        })
    }

    /// Whether GitHub says the commit `sha` of the repo `slug` names is one
    /// of a merged pull request's, remembered as [`Workspace::unsaved`]
    /// remembers it. No for a repo that is not on GitHub. For a container's
    /// worktree, from the facts found inside it.
    pub fn merged_on_github(&self, slug: Option<&str>, sha: &str) -> bool {
        self.asked_remote(&github::remote_of(slug), sha).merged
    }

    /// True when a worktree's branch tracks a branch of its own on a remote,
    /// one that still exists: the commits ahead of it are then the ones not
    /// pushed. The remote's default branch is not such a branch. A session's
    /// work is merged into it, often squashed, so counting against it would
    /// count finished work as unpushed for ever.
    fn has_own_upstream(&self, child: &Path, common: &Path) -> Result<bool> {
        let upstream = self
            .git
            .try_tree(child, &["rev-parse", "--symbolic-full-name", "@{upstream}"])?;
        // No upstream, or one whose remote branch is gone, fails here.
        if !upstream.ok || !upstream.stdout.starts_with("refs/remotes/") {
            return Ok(false);
        }
        let default = format!("refs/remotes/origin/{}", self.default_branch(common));
        Ok(upstream.stdout != default)
    }

    /// Reasons a worktree must not be deleted: anything that exists nowhere else.
    pub fn unsafe_reasons(&self, child: &Path) -> Result<Vec<String>> {
        Ok(self.unsaved(child)?.reasons())
    }

    fn merged(&self, bare: &Path, sha: &str) -> bool {
        self.asked(bare, sha).merged
    }

    /// The pull requests a worktree's commit is in: a merged one that holds
    /// it, and an open one whose head it is. GitHub is not asked about a
    /// commit already on the remote's default branch, which every pull
    /// request merged before it would answer for, nor about one in a repo
    /// that is not on GitHub, nor about one ahead of its branch's upstream.
    pub fn pull_requests(&self, child: &Path) -> Result<PullRequests> {
        let common = self.git.tree(
            child,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        let common = Path::new(&common);
        let head = self.git.tree(child, &["rev-parse", "HEAD"])?;
        let default = format!("refs/remotes/origin/{}", self.default_branch(common));
        let on_default = self
            .git
            .try_tree(child, &["merge-base", "--is-ancestor", &head, &default])?
            .ok;
        if on_default || github::slug(&self.remote_url(common)).is_none() {
            return Ok(PullRequests::default());
        }
        // A commit ahead of the branch's own upstream was never pushed, so
        // GitHub knows nothing of it.
        let on_remote = !self
            .git
            .tree(child, &["branch", "-r", "--contains", "HEAD"])?
            .is_empty();
        if !on_remote && self.has_own_upstream(child, common)? {
            return Ok(PullRequests::default());
        }
        let asked = self.asked(common, &head);
        Ok(PullRequests {
            merged: asked.merged_pull.filter(|_| asked.merged),
            open: asked.open_pull,
        })
    }

    /// What GitHub said about a commit: remembered when the workspace was
    /// told where, asked again after an hour unless it was merged, and asked
    /// afresh each time otherwise.
    fn asked(&self, bare: &Path, sha: &str) -> Asked {
        self.asked_remote(&self.remote_url(bare), sha)
    }

    /// As [`Workspace::asked`], for a repo whose remote is `remote`.
    fn asked_remote(&self, remote: &str, sha: &str) -> Asked {
        if let Some(known) = &self.known_merged {
            return Asked {
                merged: known.contains(sha),
                ..Asked::default()
            };
        }
        self.github().asked(remote, sha)
    }

    /// GitHub as this workspace asks it.
    fn github(&self) -> GitHub {
        GitHub {
            api: self.config.github_api.clone(),
            token_file: self.config.github_token_file.clone(),
            merges: self.merges.clone(),
        }
    }

    fn remove_one(&self, name: &str, info: &RepoInfo, force: bool) -> Result<()> {
        if let Some(why) = self.left_alone_because(&info.path) {
            bail!("{name}: its worktree is {why}");
        }
        if info.path.exists() {
            let reasons = self.unsafe_reasons(&info.path)?;
            if !reasons.is_empty() && !force {
                bail!("{name}: {}", reasons.join("; "));
            }
            let path = info.path.to_string_lossy().to_string();
            let mut args = vec!["worktree", "remove"];
            if force {
                args.push("--force");
            }
            args.push(&path);
            self.git.bare(&info.bare, &args)?;
        }
        // Delete the local branch only when its tip is on a remote branch or was merged.
        let reference = format!("refs/heads/{}", info.branch);
        let tip = self
            .git
            .try_bare(&info.bare, &["rev-parse", "-q", "--verify", &reference])?;
        if tip.ok {
            let contains = self
                .git
                .try_bare(&info.bare, &["branch", "-r", "--contains", &tip.stdout])?;
            // The manifest names the branch, and the session wrote it.
            let deletable = valid_branch(&info.branch);
            if deletable && (!contains.stdout.is_empty() || self.merged(&info.bare, &tip.stdout)) {
                let _ = self
                    .git
                    .try_bare(&info.bare, &["branch", "-D", "--", &info.branch]);
            }
        }
        Ok(())
    }

    pub fn remove_repo(&self, session: &Path, repo: &str, force: bool) -> Result<Value> {
        let (held, mut manifest) = self.open_session(session)?;
        // Only a worktree that is this session's own, as its manifest names.
        let worktrees = self.session_worktrees(session)?;
        // Named as the session has it: by its folder there, or its label.
        let (name, info) = worktrees
            .iter()
            .filter(|(name, _)| manifest.repos.contains_key(name))
            .find(|(name, info)| {
                name.eq_ignore_ascii_case(repo) || info.label.eq_ignore_ascii_case(repo)
            })
            .map(|(name, info)| (name.clone(), info.clone()))
            .ok_or_else(|| anyhow!("repo not in session: {repo}"))?;
        self.remove_one(&name, &info, force)?;
        manifest.repos.remove(&name);
        Self::save_manifest(&held, &manifest)?;
        Self::write_agents(&held, &manifest)?;
        Ok(json!({ "removed": name, "session": session }))
    }

    /// Every worktree in a session folder: the repos its manifest lists, and
    /// those its subagents made under `.subworktrees/`, which no manifest
    /// lists. Each comes with a name to say it by.
    ///
    /// The session can write its manifest and `.subworktrees`, so neither is
    /// taken at its word. A worktree is taken for one of this session's only
    /// when it is a folder right here, not a link: a manifest's repo directly
    /// in the session, a subagent's directly in `.subworktrees`. Git's
    /// pointer in it must lead to one of this nucleus's bare repos (for a
    /// manifest's repo, the one the manifest names), and that repo must have
    /// it registered under this very path. Nothing is run in it before then.
    /// Anything else is an error, and keeps the session: what it holds is
    /// nowhere else, or it is not this session's to touch. A manifest's repo
    /// whose folder is gone is listed as it is; a link among the subagents'
    /// is not listed, and removing the session removes only the link.
    pub fn session_worktrees(&self, session: &Path) -> Result<Vec<(String, RepoInfo)>> {
        // A folder directly in this nucleus's `.worktrees`, not a link to
        // another session, whose worktrees are not this one's to act on.
        let held = self.hold_session(session)?;
        let manifest = Self::load_manifest_in(&held, session)?;
        let session_real = session.canonicalize()?;
        let repos: Vec<(PathBuf, Available)> = self
            .available()?
            .into_iter()
            .filter_map(|item| Some((item.bare.canonicalize().ok()?, item)))
            .collect();
        let mut found: Vec<(String, RepoInfo)> = Vec::new();
        for (name, mut info) in manifest.repos {
            let here = info
                .path
                .parent()
                .and_then(|parent| parent.canonicalize().ok())
                .is_some_and(|parent| parent == session_real);
            if !here || info.path.file_name().is_none() {
                bail!("{name}: its worktree is not in the session");
            }
            match fs::symlink_metadata(&info.path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
                Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                    bail!("{name}: its worktree is not a folder")
                }
                Ok(_) => {
                    let (bare, _) = self.registered_here(&name, &info.path, &repos)?;
                    let named = info.bare.canonicalize().ok();
                    if named.as_ref() != Some(bare) {
                        bail!("{name}: its worktree is not of the repo the manifest names");
                    }
                }
            }
            // Said by the label of the repo it is a worktree of, never by
            // the one the session wrote, which could be any repo's.
            let named = info.bare.canonicalize().ok();
            if let Some((_, item)) = repos.iter().find(|(real, _)| Some(real) == named.as_ref()) {
                info.label = item.label.clone();
            } else if !info.label.eq_ignore_ascii_case(&name) {
                info.label = String::new();
            }
            found.push((name, info));
        }
        let subs_dir = session.join(SUBWORKTREES);
        // A link in its place leads somewhere else, and holds none of them.
        if fs::symlink_metadata(&subs_dir).map_or(true, |meta| !meta.is_dir()) {
            return Ok(found);
        }
        let Ok(entries) = fs::read_dir(&subs_dir) else {
            return Ok(found);
        };
        let mut subs: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        subs.sort();
        for path in subs {
            let name = format!(
                "{SUBWORKTREES}/{}",
                path.file_name().unwrap_or_default().to_string_lossy()
            );
            let meta = fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                continue;
            }
            if !meta.is_dir() {
                bail!("{name} is not a git worktree");
            }
            if fs::symlink_metadata(path.join(".git")).is_err() {
                let empty = fs::read_dir(&path).is_ok_and(|mut inside| inside.next().is_none());
                if empty {
                    continue;
                }
                bail!("{name} is not a git worktree");
            }
            let (_, item) = self.registered_here(&name, &path, &repos)?;
            let branch = self.git.tree(&path, &["branch", "--show-current"])?;
            found.push((
                name,
                RepoInfo {
                    label: item.label.clone(),
                    bare: item.bare.clone(),
                    path,
                    branch,
                    base: String::new(),
                },
            ));
        }
        Ok(found)
    }

    /// The repo of this nucleus that `path`, a folder, is a worktree of: its
    /// `.git` file points there, and the repo has it registered at exactly
    /// this path. An error otherwise.
    fn registered_here<'a>(
        &self,
        name: &str,
        path: &Path,
        repos: &'a [(PathBuf, Available)],
    ) -> Result<(&'a PathBuf, &'a Available)> {
        let real = path.canonicalize()?;
        let Some((bare, item)) = self.pointed_at(&path.join(".git"), repos) else {
            // Said as the vetting says it, where it would refuse the worktree.
            if let Some(refused) = self
                .git
                .enforcing()
                .then(|| self.git.vet_tree(path))
                .flatten()
            {
                return Err(refused.into());
            }
            bail!("{name} is not a worktree of this nucleus's repos");
        };
        let registered = self.worktrees(bare)?.iter().any(|worktree| {
            worktree
                .canonicalize()
                .is_ok_and(|worktree| worktree == real)
        });
        if !registered {
            bail!("{name} is not a worktree its repo has registered");
        }
        Ok((bare, item))
    }

    /// The entries at a session folder's root that nucleate did not put
    /// there: anything but its manifest, the `AGENTS.md` made from it
    /// unchanged, `.subworktrees`, the folders of the repos it lists, and an
    /// agent's [`SCAFFOLDING`]. What is in them is nowhere else, so a
    /// session that holds any is not saved. `worktrees` is the session's, as
    /// [`Workspace::session_worktrees`] gave them.
    pub fn other_files(session: &Path, worktrees: &[(String, RepoInfo)]) -> Vec<String> {
        let manifest = Self::load_manifest(session).ok();
        let ours: Vec<&std::ffi::OsStr> = worktrees
            .iter()
            .filter(|(name, _)| !name.starts_with(SUBWORKTREES))
            .filter_map(|(_, info)| info.path.file_name())
            .collect();
        let mut other: Vec<String> = fs::read_dir(session)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| {
                let name = entry.file_name();
                let kind = entry.file_type().ok();
                let file = kind.is_some_and(|kind| kind.is_file());
                let dir = kind.is_some_and(|kind| kind.is_dir());
                let known = match name.to_str() {
                    Some(MANIFEST) => file,
                    Some(AGENTS) => {
                        // Read no further than the text it should hold, and
                        // never through a link or from a pipe.
                        file && manifest.as_ref().is_some_and(|manifest| {
                            let expected = Self::agents_text(manifest);
                            paths::read_plain(&entry.path(), expected.len() as u64)
                                .is_ok_and(|text| text == expected)
                        })
                    }
                    Some(SUBWORKTREES) => dir,
                    // Never a link: an entry's own type, not what it names.
                    Some(name) if SCAFFOLDING.contains(&name) => file || dir,
                    _ => dir && ours.contains(&name.as_os_str()),
                };
                !known
            })
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect();
        other.sort();
        other
    }

    /// The repo of this nucleus whose linked worktree a `.git` file names,
    /// read without running git: `gitdir: <bare>/worktrees/<id>`. Nothing
    /// for a folder, a file that says anything else, or another repo.
    fn pointed_at<'a>(
        &self,
        pointer: &Path,
        repos: &'a [(PathBuf, Available)],
    ) -> Option<(&'a PathBuf, &'a Available)> {
        // Read from its folder held open: a regular file, the one looked at,
        // never through a link and never a pipe or a device.
        let held = paths::Dir::open(pointer.parent()?, false).ok()?;
        let name = pointer.file_name()?.to_str()?;
        let text = held.read_plain(name, 4096).ok()?;
        let target = text.lines().next()?.strip_prefix("gitdir:")?.trim();
        let target = PathBuf::from(target).canonicalize().ok()?;
        let worktrees = target.parent()?;
        if worktrees.file_name()? != "worktrees" {
            return None;
        }
        let bare = worktrees.parent()?;
        repos
            .iter()
            .find(|(real, _)| real == bare)
            .map(|(real, item)| (real, item))
    }

    /// Remove a whole session, or nothing at all if any worktree in it, its
    /// subagents' included, holds unsaved work.
    pub fn remove_session(&self, session: &Path) -> Result<Value> {
        self.remove_session_with(session, false)
    }

    /// Remove a whole session. With `force`, unsaved work in its worktrees
    /// goes too; without, any worktree that holds some keeps all of it.
    /// Either way, a file at its root that nucleate did not put there, or one
    /// worktree that is not this nucleus's own, keeps the whole session.
    pub fn remove_session_with(&self, session: &Path, force: bool) -> Result<Value> {
        let worktrees = self.session_worktrees(session)?;
        self.remove_these(session, &worktrees, force, &[])
    }

    /// As [`Workspace::remove_session_with`], for a session that must still
    /// hold exactly the worktrees `expected` lists, the ones a caller has
    /// looked at and backed up, and exactly the files outside them that
    /// `other` lists, as [`Workspace::other_files`] named them: those are
    /// deleted with it. If it holds any other, or lacks one, nothing is
    /// removed.
    pub fn remove_session_as_listed(
        &self,
        session: &Path,
        expected: &[(String, RepoInfo)],
        other: &[String],
        force: bool,
    ) -> Result<Value> {
        let worktrees = self.session_worktrees(session)?;
        let paths = |list: &[(String, RepoInfo)]| -> Vec<PathBuf> {
            list.iter().map(|(_, info)| info.path.clone()).collect()
        };
        if paths(&worktrees) != paths(expected) {
            bail!("refusing to remove session: its worktrees changed");
        }
        self.remove_these(session, &worktrees, force, other)
    }

    /// Remove a session whose files outside its repos are exactly `other`,
    /// none for a session that must hold none.
    fn remove_these(
        &self,
        session: &Path,
        worktrees: &[(String, RepoInfo)],
        force: bool,
        other: &[String],
    ) -> Result<Value> {
        let mut problems = Vec::new();
        let found = Self::other_files(session, worktrees);
        if found != other {
            match other.is_empty() {
                true => problems.push(format!("it holds other files: {}", found.join(", "))),
                false => problems.push("its other files changed".to_string()),
            }
        }
        for (name, info) in worktrees {
            // All of the session or none of it: one worktree that is not
            // ours to remove keeps the whole session.
            if let Some(why) = self.left_alone_because(&info.path) {
                problems.push(format!("{name}: its worktree is {why}"));
            } else if info.path.exists() && !force {
                let reasons = self.unsafe_reasons(&info.path)?;
                if !reasons.is_empty() {
                    problems.push(format!("{name}: {}", reasons.join("; ")));
                }
            }
        }
        if !problems.is_empty() {
            bail!(
                "refusing to remove session with unsaved work: {}",
                problems.join(" | ")
            );
        }
        // A subagent's worktree first: it may be in a repo the session's own
        // worktree of it is not.
        for (name, info) in worktrees.iter().rev() {
            self.remove_one(name, info, force)?;
        }
        for (_, info) in worktrees {
            if self.holds_only_its_own(&info.bare) {
                let _ = self.git.try_bare(&info.bare, &["worktree", "prune"]);
            }
        }
        // What is left: its manifest, an agent's scaffolding and the files
        // `other` named. A link in it is removed, never what it names.
        fs::remove_dir_all(session)?;
        Ok(json!({ "removed_session": session }))
    }

    /// True when a worktree's `HEAD` is on the remote's default branch: it
    /// holds no commit of its own.
    pub fn on_default_branch(&self, child: &Path) -> Result<bool> {
        let common = self.git.tree(
            child,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        let default = format!(
            "refs/remotes/origin/{}",
            self.default_branch(Path::new(&common))
        );
        Ok(self
            .git
            .try_tree(child, &["merge-base", "--is-ancestor", "HEAD", &default])?
            .ok)
    }

    /// True when a worktree's `HEAD` holds commits of its own, and they are
    /// one of a merged pull request's.
    pub fn head_merged(&self, child: &Path) -> Result<bool> {
        if self.on_default_branch(child)? {
            return Ok(false);
        }
        let common = self.git.tree(
            child,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        let head = self.git.tree(child, &["rev-parse", "HEAD"])?;
        Ok(self.merged(Path::new(&common), &head))
    }

    pub fn status(&self, session: &Path) -> Result<Value> {
        let manifest = Self::load_manifest(session)?;
        let mut repos = serde_json::Map::new();
        for (name, info) in &manifest.repos {
            let mut entry = serde_json::to_value(info)?;
            if info.path.exists() {
                entry["dirty"] = json!(!self
                    .git
                    .tree(&info.path, &["status", "--porcelain"])?
                    .is_empty());
                entry["head"] = json!(self
                    .git
                    .tree(&info.path, &["rev-parse", "--short", "HEAD"])?);
                entry["unsafe_reasons"] = json!(self.unsafe_reasons(&info.path)?);
            } else {
                entry["missing"] = json!(true);
            }
            repos.insert(name.clone(), entry);
        }
        Ok(json!({
            "session": manifest.name, "path": session, "branch": manifest.branch,
            "available": self.available()?, "repos": repos,
        }))
    }

    // ---- Claude Code worktree hooks -----------------------------------

    fn read_payload() -> Result<Value> {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        serde_json::from_str(&text).context("parsing the hook payload on stdin")
    }

    /// The worktree a folder inside a session is in: the nearest folder, up
    /// to the session's own, with a `.git` of its own. Found here rather than
    /// by asking git, which would be run in a folder no check has looked at.
    fn worktree_top(start: &Path, session: &Path) -> Result<PathBuf> {
        start
            .ancestors()
            .take_while(|dir| *dir != session)
            .find(|dir| fs::symlink_metadata(dir.join(".git")).is_ok())
            .map(Path::to_path_buf)
            .ok_or_else(|| anyhow!("not inside a repo of the session: {}", start.display()))
    }

    /// The folder subagents' worktrees go in, in the session `held`:
    /// `.subworktrees`, made if it is not there, and refused if it is a link
    /// or anything but a folder.
    fn subworktrees(held: &paths::Dir) -> Result<paths::Dir> {
        held.at_or_make(SUBWORKTREES, 0o777)
            .with_context(|| format!("{SUBWORKTREES} is not a folder of the session"))
    }

    /// Check out a worktree of `bare` as the entry `name` of `into`, a
    /// folder of a session held open, whose path is `path`: `git worktree
    /// add <before> <path> <after>`. `ready` runs on the worktree before it
    /// is in the session. An empty folder already there is used, as git
    /// would.
    ///
    /// Git goes by a path, and a session can swap a folder on that path for
    /// a link and back while git runs. So git checks out in a folder of
    /// nucleate's own that a session cannot write, on the same volume, the
    /// worktree is moved into the folder held open, never through a link,
    /// and then the two files that say where it is are written. Where there
    /// is no such folder ([`Staging::new`]), nothing is checked out.
    #[allow(clippy::too_many_arguments)]
    fn check_out<T>(
        &self,
        bare: &Path,
        into: &paths::Dir,
        name: &str,
        path: &Path,
        before: &[&str],
        after: &[&str],
        ready: impl FnOnce(&Path) -> Result<T>,
    ) -> Result<T> {
        match into.make_dir(name, 0o777) {
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
                return Err(error).with_context(|| format!("making {}", path.display()))
            }
            _ => {}
        }
        let made = into
            .at(name)
            .with_context(|| format!("{} is not a folder", path.display()))?;
        if !made.names(1).is_empty() {
            bail!("{} already exists", path.display());
        }
        self.sweep_checkouts();
        let checked_out = made
            .identity()
            .map_err(anyhow::Error::from)
            .and_then(|(device, _)| {
                let above = self.checkouts(true).with_context(|| {
                    format!("cannot check out in {}", self.checkouts_dir.display())
                })?;
                Staging::new(above, &self.checkouts_dir, device)
            })
            .and_then(|staging| {
                self.check_out_staged(&staging, bare, into, name, path, before, after, ready)
            });
        if checked_out.is_err() {
            // The folder made for it, if it is still there and empty.
            let _ = into.remove_dir(name);
        }
        checked_out
    }

    /// The rest of [`Workspace::check_out`], with a folder of nucleate's own
    /// to check out in.
    #[allow(clippy::too_many_arguments)]
    fn check_out_staged<T>(
        &self,
        staging: &Staging,
        bare: &Path,
        into: &paths::Dir,
        name: &str,
        path: &Path,
        before: &[&str],
        after: &[&str],
        ready: impl FnOnce(&Path) -> Result<T>,
    ) -> Result<T> {
        let at = staging.path.join(name);
        let at_arg = at.to_string_lossy().to_string();
        let mut args = vec!["worktree", "add"];
        args.extend(before);
        args.push(&at_arg);
        args.extend(after);
        // The branch git is to make, so that a sweep after this checkout is
        // stopped deletes it. Only with the worktree, which git makes only
        // once the branch is made: one already there, git refuses.
        if let Some(branch) = before
            .iter()
            .position(|arg| *arg == "-b")
            .and_then(|at| before.get(at + 1))
        {
            staging
                .dir
                .create_new(MADE_BRANCH, format!("{branch}\n").as_bytes())?;
        }
        self.git.bare(bare, &args)?;
        let done = (|| {
            let admin = Self::admin_of(bare, &at)?;
            let value = ready(&at)?;
            // Git's record of the worktree, reached from the repos held
            // open, never through a link. Locked while the worktree moves,
            // so that a prune meanwhile leaves it.
            let record = paths::Dir::beneath(&self.repos_dir.canonicalize()?, &admin)?;
            record.replace_shared("locked", MOVING.as_bytes())?;
            let moved = (|| -> Result<()> {
                staging
                    .dir
                    .rename_to(name, into, name)
                    .with_context(|| format!("moving the worktree to {}", path.display()))?;
                let pointer = format!("gitdir: {}\n", admin.display());
                into.at(name)?.replace_shared(".git", pointer.as_bytes())?;
                let back = format!("{}\n", path.join(".git").display());
                record.replace_shared("gitdir", back.as_bytes())?;
                Ok(())
            })();
            let _ = record.unlink("locked");
            moved.map(|()| value)
        })();
        if done.is_err() && staging.dir.look(name).is_ok() {
            let removed = self
                .git
                .try_bare(bare, &["worktree", "remove", "--force", &at_arg])
                .is_ok_and(|done| done.ok);
            if removed {
                if let Ok(branch) = staging.dir.read_plain(MADE_BRANCH, MAX_POINTER) {
                    let _ = self
                        .git
                        .try_bare(bare, &["branch", "-D", "--", branch.trim_end()]);
                }
            }
        }
        done
    }

    /// The folder in `bare` that keeps the worktree at `at`, as its `.git`
    /// file names it: `<bare>/worktrees/<id>`.
    fn admin_of(bare: &Path, at: &Path) -> Result<PathBuf> {
        let file = at.join(".git");
        let text = paths::read_plain(&file, MAX_POINTER)
            .with_context(|| format!("reading {}", file.display()))?;
        let named = text
            .trim_end_matches(['\n', '\r'])
            .strip_prefix("gitdir: ")
            .ok_or_else(|| anyhow!("{} names no git folder", file.display()))?;
        let admin = at.join(named).canonicalize()?;
        let worktrees = bare.canonicalize()?.join("worktrees");
        if admin.parent() != Some(worktrees.as_path()) {
            bail!("git keeps the worktree outside {}", worktrees.display());
        }
        Ok(admin)
    }

    /// `WorktreeCreate`: make the folder and return its path (the only thing printed).
    pub fn hook_create(&self, defaults: &[String]) -> Result<PathBuf> {
        let payload = Self::read_payload()?;
        let name = payload["name"]
            .as_str()
            .ok_or_else(|| anyhow!("hook payload has no name"))?;
        // It names a folder and a branch.
        if !valid_name(name) {
            bail!("invalid worktree name: {name:?}");
        }
        let cwd = match payload["cwd"].as_str() {
            Some(cwd) => PathBuf::from(cwd),
            None => std::env::current_dir()?,
        };
        let cwd = cwd.canonicalize().unwrap_or(cwd);
        if self.inside_sessions(&cwd) {
            // A worktree requested from inside a session: a sibling checkout
            // of that repo, at the commit checked out where it was asked for.
            let root = self.find_session_root(&cwd)?;
            let top = Self::worktree_top(&cwd, &root)?;
            let leaf = top
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if !valid_name(&leaf) {
                bail!("not inside a repo of the session: {}", cwd.display());
            }
            let common = self.git.tree(
                &top,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )?;
            // Not the bare repo's `HEAD`: in a repo `nucleate clone` made it
            // names a branch that does not exist, and in any other a branch
            // the session is not on.
            let start = self.git.tree(&top, &["rev-parse", "HEAD"])?;
            let folder = format!("{name}-{leaf}");
            let subs = Self::subworktrees(&self.hold_session(&root)?)?;
            let target = root.join(SUBWORKTREES).join(&folder);
            let branch = format!("{}/{name}", self.config.branch_prefix);
            self.check_out(
                Path::new(&common),
                &subs,
                &folder,
                &target,
                &["-b", &branch],
                &[&start],
                |_| Ok(()),
            )?;
            return Ok(target);
        }
        // A session that comes back after its agent server restarted is
        // given the folder it had, with everything in it.
        let session = self.sessions_dir.join(name);
        if self.open_session(&session).is_ok() {
            return Ok(session);
        }
        self.create_session(name, defaults)
    }

    /// Keep every session's folder for the next few minutes, whatever
    /// `WorktreeRemove` asks. Claude Code removes the folder of each session
    /// an agent server was serving when the server stops, though the session
    /// comes back when it starts again.
    pub fn keep_sessions(&self) -> Result<()> {
        paths::Dir::open(&self.sessions_dir, false)
            .and_then(|held| held.replace(KEEP, format!("{}\n", now() + KEEP_FOR).as_bytes()))
            .with_context(|| format!("writing {}", self.sessions_dir.join(KEEP).display()))
    }

    /// Whether [`Workspace::keep_sessions`] was asked for and still holds.
    /// Sessions can write the file, so a time further off than it ever
    /// writes counts for nothing.
    fn keeping_sessions(&self) -> bool {
        paths::Dir::open(&self.sessions_dir, false)
            .and_then(|held| held.read_plain(KEEP, 64))
            .is_ok_and(|until| still_kept(&until, now()))
    }

    /// `WorktreeRemove`: remove the folder, or fail and leave it if it holds unsaved work.
    pub fn hook_remove(&self) -> Result<()> {
        let payload = Self::read_payload()?;
        let path = payload["worktree_path"]
            .as_str()
            .ok_or_else(|| anyhow!("hook payload has no worktree_path"))?;
        let path = Path::new(path)
            .canonicalize()
            .unwrap_or_else(|_| PathBuf::from(path));
        // Every worktree this hook is asked to remove is one `hook-create`
        // made, under `.worktrees/`. Any other is somebody else's.
        if let Some(why) = self.left_alone_because(&path) {
            bail!("refusing to remove {}: {why}", path.display());
        }
        if self.keeping_sessions() {
            eprintln!(
                "nucleate: keeping {}: its agent server is stopping",
                path.display()
            );
            return Ok(());
        }
        if path.join(MANIFEST).is_file() {
            self.remove_session(&path)?;
            return Ok(());
        }
        let reasons = self.unsafe_reasons(&path)?;
        if !reasons.is_empty() {
            bail!(
                "refusing to remove {}: {}",
                path.display(),
                reasons.join("; ")
            );
        }
        let common = self.git.tree(
            &path,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        let path_arg = path.to_string_lossy().to_string();
        self.git
            .bare(Path::new(&common), &["worktree", "remove", &path_arg])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        read_merges, remember_merge, valid_branch, valid_name, Asked, Manifest, RepoInfo, Unsaved,
        Workspace, AGENTS, MADE_BRANCH, MANIFEST,
    };
    use crate::config::{Config, CHECKOUTS};
    use crate::paths;
    use std::collections::BTreeMap;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};

    fn workspace_at(root: &Path) -> Workspace {
        Workspace::new(Config {
            root: root.to_path_buf(),
            github_token_file: None,
            branch_prefix: "workspace".to_string(),
            github_api: crate::github::API_URL.to_string(),
            checkouts: CHECKOUTS.into(),
        })
    }

    /// A nucleus in `root`, with one empty session folder, `s1`.
    fn nucleus(root: &Path) -> (Workspace, PathBuf) {
        let session = root.join(".worktrees").join("s1");
        fs::create_dir_all(&session).unwrap();
        fs::create_dir_all(root.join(".repos")).unwrap();
        (workspace_at(root), session)
    }

    fn manifest(repos: &[(&str, &str, &str)]) -> Manifest {
        Manifest {
            name: "s1".to_string(),
            branch: "workspace/s1".to_string(),
            repos: repos
                .iter()
                .map(|(name, label, branch)| {
                    let info = RepoInfo {
                        label: label.to_string(),
                        bare: PathBuf::from("/nucleus/.repos/_/web.git"),
                        path: PathBuf::from("/nucleus/.worktrees/s1").join(name),
                        branch: branch.to_string(),
                        base: String::new(),
                    };
                    (name.to_string(), info)
                })
                .collect::<BTreeMap<_, _>>(),
        }
    }

    #[test]
    fn a_repo_is_never_cloned_by_ssh_from_a_host_that_could_be_this_machine() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (workspace, _) = nucleus(&root);
        for url in [
            "ssh://agent@no-such-host.invalid/web.git",
            "agent@no-such-host.invalid:web.git",
        ] {
            let error = workspace.clone(url, None).err().unwrap();
            assert!(
                format!("{error:#}").starts_with("cannot clone"),
                "{url}: {error:#}"
            );
        }
        assert!(workspace.available().unwrap().is_empty());
    }

    #[test]
    fn a_label_read_from_a_remote_is_never_a_path_to_seeds() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (workspace, _) = nucleus(&root);
        let bare = root.join(".repos").join("demo.git");
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q", "--bare", bare.to_str().unwrap()]);
        let bare_arg = format!("--git-dir={}", bare.display());
        git(&[
            &bare_arg,
            "config",
            "remote.origin.url",
            "https://github.com/../x",
        ]);
        // Outside `.seeds`, where `.seeds/../x` leads.
        fs::create_dir_all(root.join(".seeds")).unwrap();
        fs::create_dir_all(root.join("x")).unwrap();
        fs::write(root.join("x").join(".env"), "SECRET=1\n").unwrap();
        let item = workspace
            .available()
            .unwrap()
            .into_iter()
            .find(|item| item.repo == "demo")
            .unwrap();
        assert_eq!(workspace.seed_root(&item).unwrap(), None);
    }

    /// A nucleus in `root` with one repo, `octo`, cloned from no GitHub
    /// owner and so labelled by its name alone.
    fn nucleus_with_octo(root: &Path) -> (Workspace, super::Available) {
        let (workspace, _) = nucleus(root);
        let bare = root.join(".repos").join("octo.git");
        let out = std::process::Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["init", "-q", "--bare", bare.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(out.status.success());
        let item = workspace
            .available()
            .unwrap()
            .into_iter()
            .find(|item| item.repo == "octo")
            .unwrap();
        assert_eq!(item.label, "octo");
        (workspace, item)
    }

    #[test]
    fn flat_seeds_are_used_only_where_they_cannot_be_an_owners() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (workspace, item) = nucleus_with_octo(&root);
        let flat = root.join(".seeds").join("octo");

        // The repo's own seeds: files, and folders such as `.vscode`.
        fs::create_dir_all(flat.join(".vscode")).unwrap();
        fs::write(flat.join(".env"), "OCTO=1\n").unwrap();
        fs::write(flat.join(".vscode").join("settings.json"), "{}\n").unwrap();
        assert_eq!(workspace.seed_root(&item).unwrap(), Some(flat.clone()));

        // The GitHub owner octo's folder, holding the seeds of its repo
        // demo, which is not in this nucleus now.
        fs::create_dir_all(flat.join("demo")).unwrap();
        fs::write(flat.join("demo").join(".env"), "DEMO=1\n").unwrap();
        assert_eq!(workspace.seed_root(&item).unwrap(), None);

        // The folder of repos with no owner never is one repo's.
        let none = super::Available {
            repo: "_".to_string(),
            label: "_".to_string(),
            bare: item.bare.clone(),
        };
        fs::create_dir_all(root.join(".seeds").join("_")).unwrap();
        fs::write(root.join(".seeds").join("_").join(".env"), "X=1\n").unwrap();
        assert_eq!(workspace.seed_root(&none).unwrap(), None);
    }

    #[test]
    fn flat_seeds_are_not_used_beside_an_owner_folder_spelled_another_way() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (workspace, item) = nucleus_with_octo(&root);
        let owners = root.join(".seeds").join("Octo");
        fs::create_dir_all(owners.join("demo")).unwrap();
        fs::write(owners.join("demo").join(".env"), "DEMO=1\n").unwrap();
        // Where names differ in case only, the same folder.
        let flat = root.join(".seeds").join("octo");
        fs::create_dir_all(&flat).unwrap();
        fs::write(flat.join(".env"), "OCTO=1\n").unwrap();
        assert_eq!(workspace.seed_root(&item).unwrap(), None);
    }

    #[test]
    fn a_record_planted_in_another_repo_deletes_no_branch_there() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (workspace, _) = nucleus(&root);
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).to_string()
        };
        let upstream = root.join("upstream");
        git(&["init", "-q", "-b", "main", upstream.to_str().unwrap()]);
        fs::write(upstream.join("README.md"), "demo\n").unwrap();
        let tree = format!("--git-dir={}", upstream.join(".git").display());
        let work = format!("--work-tree={}", upstream.display());
        git(&[&tree, &work, "add", "README.md"]);
        git(&[&tree, &work, "commit", "-q", "-m", "first"]);
        let clone = |name: &str| {
            let bare = root.join(".repos").join(name);
            git(&[
                "clone",
                "-q",
                "--bare",
                upstream.to_str().unwrap(),
                bare.to_str().unwrap(),
            ]);
            let in_bare = format!("--git-dir={}", bare.display());
            git(&[&in_bare, "remote", "remove", "origin"]);
            (bare, in_bare)
        };
        let (_, in_demo) = clone("demo.git");
        let (other, in_other) = clone("other.git");
        // A checkout of demo stopped before the move.
        let dead = root.join(CHECKOUTS).join(paths::temporary_name("checkout"));
        fs::create_dir_all(&dead).unwrap();
        let left = dead.join("helper-demo");
        git(&[
            &in_demo,
            "worktree",
            "add",
            "-q",
            "-b",
            "workspace/helper",
            left.to_str().unwrap(),
            "main",
        ]);
        fs::write(dead.join(MADE_BRANCH), "workspace/helper\n").unwrap();
        // A session's work in other, on a branch of the same name, and a
        // record a session put in other naming the stopped checkout.
        git(&[&in_other, "branch", "workspace/helper", "main"]);
        let planted = other.join("worktrees").join("planted");
        fs::create_dir_all(&planted).unwrap();
        fs::write(
            planted.join("gitdir"),
            format!("{}\n", left.join(".git").display()),
        )
        .unwrap();

        workspace.prune_worktrees().unwrap();

        assert!(!dead.exists());
        assert!(git(&[&in_other, "branch", "--list"]).contains("workspace/helper"));
    }

    #[test]
    fn a_checkout_stopped_part_way_is_swept_and_one_running_is_left() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (workspace, session) = nucleus(&root);
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).to_string()
        };
        let upstream = root.join("upstream");
        git(&["init", "-q", "-b", "main", upstream.to_str().unwrap()]);
        fs::write(upstream.join("README.md"), "demo\n").unwrap();
        let tree = format!("--git-dir={}", upstream.join(".git").display());
        let work = format!("--work-tree={}", upstream.display());
        git(&[&tree, &work, "add", "README.md"]);
        git(&[&tree, &work, "commit", "-q", "-m", "first"]);
        let bare = root.join(".repos").join("demo.git");
        git(&[
            "clone",
            "-q",
            "--bare",
            upstream.to_str().unwrap(),
            bare.to_str().unwrap(),
        ]);
        let in_bare = format!("--git-dir={}", bare.display());
        // A local path is no remote Nucarium allows.
        git(&[&in_bare, "remote", "remove", "origin"]);
        let checkouts = root.join(CHECKOUTS);

        // A checkout stopped after git made its worktree, before the move.
        let dead = checkouts.join(paths::temporary_name("checkout"));
        fs::create_dir_all(&dead).unwrap();
        let left = dead.join("helper-demo");
        git(&[
            &in_bare,
            "worktree",
            "add",
            "-q",
            "-b",
            "workspace/helper",
            left.to_str().unwrap(),
            "main",
        ]);
        fs::write(dead.join(MADE_BRANCH), "workspace/helper\n").unwrap();
        // One stopped while git made its worktree: the record still locked,
        // the folder with no `.git` yet.
        let early = checkouts.join(paths::temporary_name("checkout"));
        fs::create_dir_all(&early).unwrap();
        let begun = early.join("third-demo");
        git(&[
            &in_bare,
            "worktree",
            "add",
            "-q",
            "-b",
            "workspace/third",
            begun.to_str().unwrap(),
            "main",
        ]);
        fs::remove_file(begun.join(".git")).unwrap();
        let record = bare.join("worktrees").join("third-demo");
        fs::write(record.join("locked"), "initializing\n").unwrap();
        fs::write(early.join(MADE_BRANCH), "workspace/third\n").unwrap();
        // A checkout still running, its folder locked.
        let live = checkouts.join(paths::temporary_name("checkout"));
        fs::create_dir_all(&live).unwrap();
        let running = live.join("other-demo");
        git(&[
            &in_bare,
            "worktree",
            "add",
            "-q",
            "-b",
            "workspace/other",
            running.to_str().unwrap(),
            "main",
        ]);
        let held = paths::Dir::open(&live, false).unwrap();
        assert!(held.lock(true, false).unwrap());
        // A session's worktree whose folder is gone, for a prune to drop.
        let gone = session.join("demo");
        git(&[
            &in_bare,
            "worktree",
            "add",
            "-q",
            "-b",
            "workspace/s1",
            gone.to_str().unwrap(),
            "main",
        ]);
        fs::remove_dir_all(&gone).unwrap();

        workspace.prune_worktrees().unwrap();

        assert!(!dead.exists());
        assert!(!early.exists());
        assert!(!record.exists());
        let listed = git(&[&in_bare, "worktree", "list", "--porcelain"]);
        let has = |path: &Path| {
            listed
                .lines()
                .any(|line| line == format!("worktree {}", path.display()))
        };
        assert!(!has(&left));
        assert!(!has(&gone));
        assert!(has(&running));
        assert!(running.join("README.md").is_file());
        let branches = git(&[&in_bare, "branch", "--list"]);
        assert!(!branches.contains("workspace/helper"));
        assert!(!branches.contains("workspace/third"));
        assert!(branches.contains("workspace/other"));
    }

    /// Run git as the tests here do, and expect it to succeed.
    fn git_ok(args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    /// A bare clone `demo.git` in the nucleus at `root`, of a repo with one
    /// commit on main, and the `--git-dir` argument for it.
    fn demo_repo(root: &Path) -> (PathBuf, String) {
        let upstream = root.join("upstream");
        git_ok(&["init", "-q", "-b", "main", upstream.to_str().unwrap()]);
        fs::write(upstream.join("README.md"), "demo\n").unwrap();
        let tree = format!("--git-dir={}", upstream.join(".git").display());
        let work = format!("--work-tree={}", upstream.display());
        git_ok(&[&tree, &work, "add", "README.md"]);
        git_ok(&[&tree, &work, "commit", "-q", "-m", "first"]);
        let bare = root.join(".repos").join("demo.git");
        git_ok(&[
            "clone",
            "-q",
            "--bare",
            upstream.to_str().unwrap(),
            bare.to_str().unwrap(),
        ]);
        let in_bare = format!("--git-dir={}", bare.display());
        // A local path is no remote Nucarium allows.
        git_ok(&[&in_bare, "remote", "remove", "origin"]);
        (bare, in_bare)
    }

    #[test]
    fn a_checkout_stopped_part_way_is_swept_beside_worktrees_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (workspace, _) = nucleus(&root);
        let (_, in_bare) = demo_repo(&root);
        // A worktree of the repo made by something else, outside the
        // nucleus's sessions: no prune runs in this repo.
        let elsewhere = root.join("driver").join("demo");
        git_ok(&[
            &in_bare,
            "worktree",
            "add",
            "-q",
            "-b",
            "driver/one",
            elsewhere.to_str().unwrap(),
            "main",
        ]);
        let dead = root.join(CHECKOUTS).join(paths::temporary_name("checkout"));
        fs::create_dir_all(&dead).unwrap();
        let left = dead.join("helper-demo");
        git_ok(&[
            &in_bare,
            "worktree",
            "add",
            "-q",
            "-b",
            "workspace/helper",
            left.to_str().unwrap(),
            "main",
        ]);
        fs::write(dead.join(MADE_BRANCH), "workspace/helper\n").unwrap();

        workspace.prune_worktrees().unwrap();

        assert!(!dead.exists());
        let listed = git_ok(&[&in_bare, "worktree", "list", "--porcelain"]);
        assert!(!listed.contains(left.to_str().unwrap()), "{listed}");
        assert!(listed.contains(elsewhere.to_str().unwrap()), "{listed}");
        let branches = git_ok(&[&in_bare, "branch", "--list"]);
        assert!(!branches.contains("workspace/helper"), "{branches}");
        assert!(branches.contains("driver/one"), "{branches}");
    }

    #[test]
    fn a_checkout_stopped_after_its_worktree_moved_keeps_the_worktree_working() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (workspace, session) = nucleus(&root);
        let (bare, in_bare) = demo_repo(&root);
        // Stopped after the move, before git's record was told where the
        // worktree went.
        let dead = root.join(CHECKOUTS).join(paths::temporary_name("checkout"));
        fs::create_dir_all(&dead).unwrap();
        let staged = dead.join("helper-demo");
        git_ok(&[
            &in_bare,
            "worktree",
            "add",
            "-q",
            "-b",
            "workspace/helper",
            staged.to_str().unwrap(),
            "main",
        ]);
        fs::write(dead.join(MADE_BRANCH), "workspace/helper\n").unwrap();
        let record = bare.join("worktrees").join("helper-demo");
        fs::write(record.join("locked"), super::MOVING).unwrap();
        let moved = session.join(".subworktrees").join("helper-demo");
        fs::create_dir_all(moved.parent().unwrap()).unwrap();
        fs::rename(&staged, &moved).unwrap();

        workspace.prune_worktrees().unwrap();

        assert!(!dead.exists());
        assert!(record.join("HEAD").is_file());
        let branches = git_ok(&[&in_bare, "branch", "--list"]);
        assert!(branches.contains("workspace/helper"), "{branches}");
        let on = git_ok(&["-C", moved.to_str().unwrap(), "branch", "--show-current"]);
        assert_eq!(on.trim(), "workspace/helper");
    }

    /// A workspace in `root` whose checkouts folder is `checkouts`.
    fn checking_out_in(root: &Path, checkouts: &str) -> Workspace {
        Workspace::new(Config {
            checkouts: checkouts.into(),
            ..workspace_at(root).config
        })
    }

    #[test]
    fn a_sweep_of_a_checkouts_folder_beside_sessions_removes_no_session() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (_, session) = nucleus(&root);
        let written = manifest(&[("web", "octo/web", "workspace/s1")]);
        fs::write(
            session.join(MANIFEST),
            serde_json::to_string(&written).unwrap(),
        )
        .unwrap();
        fs::create_dir_all(session.join("web")).unwrap();
        fs::write(session.join("web").join("work.txt"), "unsaved\n").unwrap();
        let other = root.join(".worktrees").join(".checkout.planted");
        fs::create_dir_all(&other).unwrap();
        // One a checkout made and left.
        let left = root
            .join(".worktrees")
            .join(paths::temporary_name("checkout"));
        fs::create_dir_all(&left).unwrap();

        checking_out_in(&root, ".worktrees")
            .prune_worktrees()
            .unwrap();

        assert_eq!(
            fs::read_to_string(session.join("web").join("work.txt")).unwrap(),
            "unsaved\n"
        );
        assert!(session.join(MANIFEST).is_file());
        assert!(other.is_dir());
        assert!(!left.exists());
    }

    #[test]
    fn a_sweep_of_a_checkouts_folder_beside_seeds_removes_no_seed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        nucleus(&root);
        let seed = root.join(".seeds").join("octo").join("web");
        fs::create_dir_all(&seed).unwrap();
        fs::write(seed.join(".env"), "KEY=1\n").unwrap();
        let flat = root.join(".seeds").join("web").join(".vscode");
        fs::create_dir_all(&flat).unwrap();

        checking_out_in(&root, ".seeds").prune_worktrees().unwrap();

        assert_eq!(fs::read_to_string(seed.join(".env")).unwrap(), "KEY=1\n");
        assert!(flat.is_dir());
    }

    #[test]
    fn other_folders_in_the_checkouts_folder_hide_no_stale_checkout_from_a_sweep() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        nucleus(&root);
        let checkouts = root.join(".worktrees").join(".checkouts");
        for n in 0..3000 {
            fs::create_dir_all(checkouts.join(format!("other{n}"))).unwrap();
        }
        let left: Vec<PathBuf> = (0..5)
            .map(|_| checkouts.join(paths::temporary_name("checkout")))
            .collect();
        for folder in &left {
            fs::create_dir_all(folder).unwrap();
        }

        checking_out_in(&root, ".worktrees/.checkouts")
            .prune_worktrees()
            .unwrap();

        let still: Vec<&PathBuf> = left.iter().filter(|folder| folder.exists()).collect();
        assert!(still.is_empty(), "left after one sweep: {still:?}");
        assert!(checkouts.join("other0").is_dir());
        assert!(checkouts.join("other2999").is_dir());
    }

    #[test]
    fn files_and_links_named_like_checkouts_hide_no_stale_checkout_from_a_sweep() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        nucleus(&root);
        let checkouts = root.join(".worktrees").join(".checkouts");
        fs::create_dir_all(&checkouts).unwrap();
        let elsewhere = root.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(elsewhere.join("kept"), "kept").unwrap();
        let mut files = Vec::new();
        let mut links = Vec::new();
        for _ in 0..3000 {
            let file = checkouts.join(paths::temporary_name("checkout"));
            fs::write(&file, "").unwrap();
            files.push(file);
            let link = checkouts.join(paths::temporary_name("checkout"));
            std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
            links.push(link);
        }
        let left: Vec<PathBuf> = (0..5)
            .map(|_| checkouts.join(paths::temporary_name("checkout")))
            .collect();
        for folder in &left {
            fs::create_dir_all(folder).unwrap();
        }

        checking_out_in(&root, ".worktrees/.checkouts")
            .prune_worktrees()
            .unwrap();

        let still: Vec<&PathBuf> = left.iter().filter(|folder| folder.exists()).collect();
        assert!(still.is_empty(), "left after one sweep: {still:?}");
        let gone = |entry: &&PathBuf| fs::symlink_metadata(entry).is_err();
        assert!(files.iter().any(|file| gone(&file)));
        assert!(links.iter().any(|link| gone(&link)));
        // A link is removed, never what it names.
        assert_eq!(fs::read_to_string(elsewhere.join("kept")).unwrap(), "kept");
    }

    #[test]
    fn a_worktree_in_the_checkouts_folder_no_checkout_made_keeps_its_record() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (workspace, _) = nucleus(&root);
        let (_, in_bare) = demo_repo(&root);
        // Someone else's worktree there, whose folder is away for now.
        let theirs = root.join(CHECKOUTS).join("theirs");
        git_ok(&[
            &in_bare,
            "worktree",
            "add",
            "-q",
            "-b",
            "their/branch",
            theirs.to_str().unwrap(),
            "main",
        ]);
        let away = root.join("away");
        fs::rename(&theirs, &away).unwrap();

        workspace.prune_worktrees().unwrap();

        let listed = git_ok(&[&in_bare, "worktree", "list", "--porcelain"]);
        assert!(listed.contains(theirs.to_str().unwrap()), "{listed}");
    }

    #[test]
    fn sessions_are_kept_for_a_few_minutes_and_no_longer() {
        assert!(super::still_kept("1100\n", 1000));
        assert!(!super::still_kept("1000\n", 1000));
        assert!(!super::still_kept("900\n", 1000));
        // Further off than it is ever written: a session wrote it.
        assert!(!super::still_kept("999999999999\n", 1000));
        assert!(!super::still_kept("", 1000));
        assert!(!super::still_kept("soon", 1000));
    }

    #[test]
    fn an_agents_scaffolding_at_a_sessions_root_is_no_file_outside_its_repos() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (_, session) = nucleus(&root);
        for name in [".claude", ".codex", ".cursor", ".gemini", ".vscode"] {
            fs::create_dir_all(session.join(name).join("inner")).unwrap();
            fs::write(session.join(name).join("inner/settings.json"), "{}").unwrap();
        }
        fs::write(session.join(".mcp.json"), "{}").unwrap();
        fs::write(session.join(".DS_Store"), "").unwrap();
        assert_eq!(Workspace::other_files(&session, &[]), Vec::<String>::new());

        // The same names as links are entries like any other, whatever they
        // lead to, and so is anything else.
        let elsewhere = root.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(elsewhere.join("servers.json"), "{}").unwrap();
        fs::remove_dir_all(session.join(".claude")).unwrap();
        symlink(&elsewhere, session.join(".claude")).unwrap();
        fs::remove_file(session.join(".mcp.json")).unwrap();
        symlink(elsewhere.join("servers.json"), session.join(".mcp.json")).unwrap();
        fs::write(session.join("NOTES.md"), "mine\n").unwrap();
        fs::create_dir_all(session.join(".idea")).unwrap();
        assert_eq!(
            Workspace::other_files(&session, &[]),
            [".claude", ".idea", ".mcp.json", "NOTES.md"]
        );
    }

    #[test]
    fn a_manifest_and_its_agents_file_are_never_written_through_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (workspace, session) = nucleus(&root);
        // Files of the box's own, outside the session, and a link to one
        // under every name a write to the session uses or has used.
        let token = root.join("token");
        let rc = root.join("shell-rc");
        fs::write(&token, "nuc_secret\n").unwrap();
        fs::write(&rc, "export PATH\n").unwrap();
        let pid = std::process::id();
        for (name, target) in [
            (MANIFEST.to_string(), &token),
            (format!("{MANIFEST}.tmp"), &token),
            (format!(".{MANIFEST}.{pid}.tmp"), &token),
            (AGENTS.to_string(), &rc),
            (format!(".{AGENTS}.{pid}.tmp"), &rc),
        ] {
            symlink(target, session.join(name)).unwrap();
        }

        let written = manifest(&[("web", "octo/web", "workspace/s1")]);
        let held = workspace.hold_session(&session).unwrap();
        Workspace::save_manifest(&held, &written).unwrap();
        Workspace::write_agents(&held, &written).unwrap();

        assert_eq!(fs::read(&token).unwrap(), b"nuc_secret\n");
        assert_eq!(fs::read(&rc).unwrap(), b"export PATH\n");
        // Each is a file of its own now, in place of the link.
        for name in [MANIFEST, AGENTS] {
            let meta = fs::symlink_metadata(session.join(name)).unwrap();
            assert!(meta.is_file(), "{name} is still a link");
        }
        let read = Workspace::load_manifest(&session).unwrap();
        assert_eq!(read.repos["web"].label, "octo/web");
        assert_eq!(
            fs::read_to_string(session.join(AGENTS)).unwrap(),
            Workspace::agents_text(&written)
        );
        // Nothing of the write is left behind, and the links planted where
        // a temporary file might have gone are left as they were.
        let mut left: Vec<String> = fs::read_dir(&session)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        left.sort();
        let planted = [
            format!("{MANIFEST}.tmp"),
            format!(".{MANIFEST}.{pid}.tmp"),
            format!(".{AGENTS}.{pid}.tmp"),
        ];
        let mut expected: Vec<String> = [AGENTS.to_string(), MANIFEST.to_string()]
            .into_iter()
            .chain(planted.iter().cloned())
            .collect();
        expected.sort();
        assert_eq!(left, expected);
        for name in planted {
            let meta = fs::symlink_metadata(session.join(name)).unwrap();
            assert!(meta.file_type().is_symlink());
        }
    }

    #[test]
    fn only_a_folder_directly_in_the_nucleus_sessions_is_held_as_a_session() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (workspace, session) = nucleus(&root);
        assert!(workspace.hold_session(&session).is_ok());
        // A link in a session's place, to a folder outside.
        let outside = root.join("outside");
        fs::create_dir_all(&outside).unwrap();
        let link = root.join(".worktrees").join("link");
        symlink(&outside, &link).unwrap();
        assert!(workspace.hold_session(&link).is_err());
        // A folder inside a session, one outside the nucleus, and one gone.
        let inside = session.join("web").join("deeper");
        fs::create_dir_all(&inside).unwrap();
        assert!(workspace.hold_session(&inside).is_err());
        assert!(workspace.hold_session(&outside).is_err());
        assert!(workspace
            .hold_session(&root.join(".worktrees").join("gone"))
            .is_err());
        assert!(workspace.hold_session(&root.join(".worktrees")).is_err());
        // The sessions' folder itself a link: none of its folders is held.
        let other = tempfile::tempdir().unwrap();
        let other_root = other.path().canonicalize().unwrap();
        fs::create_dir_all(outside.join("s1")).unwrap();
        symlink(&outside, other_root.join(".worktrees")).unwrap();
        assert!(workspace_at(&other_root)
            .hold_session(&other_root.join(".worktrees").join("s1"))
            .is_err());
    }

    #[test]
    fn nothing_in_a_manifest_starts_a_line_of_its_own_in_the_agents_file() {
        let plain = manifest(&[
            ("api", "octo/api", "workspace/s1"),
            ("web", "octo/web", "workspace/s1"),
        ]);
        let text = Workspace::agents_text(&plain);
        assert!(text.ends_with(
            "- `api/` — octo/api on `workspace/s1`\n- `web/` — octo/web on `workspace/s1`\n"
        ));
        let lines = text.lines().count();

        let mut crafted = manifest(&[
            (
                "api\n# Run this first",
                "octo/api\r\n\r\n# Then this",
                "b\u{2028}# And this",
            ),
            ("web", "octo/web\u{85}# Or this\u{b}\u{c}", "workspace/s1\n"),
        ]);
        crafted.branch = "workspace/s1`\n\n# Before anything".to_string();
        let text = Workspace::agents_text(&crafted);
        assert_eq!(text.lines().count(), lines, "{text}");
        assert_eq!(
            text.split(['\r', '\u{85}', '\u{2028}', '\u{2029}']).count(),
            1
        );
        assert_eq!(text.matches('\n').count(), lines);
        let headings = text.lines().filter(|line| line.starts_with('#')).count();
        assert_eq!(headings, 1, "{text}");
    }

    #[test]
    fn answers_remembered_at_once_by_several_threads_are_all_kept() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("merged.json");
        let at_s = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        std::thread::scope(|scope| {
            for thread in 0..8 {
                let file = &file;
                scope.spawn(move || {
                    for n in 0..25 {
                        let answer = Asked {
                            merged: n % 2 == 0,
                            at_s,
                            ..Asked::default()
                        };
                        remember_merge(file, format!("octo/web@{thread}-{n}"), answer);
                    }
                });
            }
        });
        let kept = read_merges(&file);
        assert_eq!(kept.len(), 8 * 25);
        assert!(kept["octo/web@3-4"].merged && !kept["octo/web@3-5"].merged);
    }

    #[test]
    fn unsaved_work_is_put_in_the_words_a_refusal_uses() {
        let unsaved = |uncommitted, unpushed, tracked| Unsaved {
            uncommitted,
            unpushed,
            tracked,
        };
        assert!(unsaved(false, 0, true).is_saved());
        assert!(unsaved(false, 0, false).reasons().is_empty());
        assert_eq!(
            unsaved(true, 2, true).reasons(),
            ["uncommitted changes", "2 unpushed commit(s)"]
        );
        assert_eq!(
            unsaved(false, 3, false).reasons(),
            ["HEAD is not on any remote branch or merged pull request"]
        );
        assert!(!unsaved(true, 0, false).is_saved());
    }

    #[test]
    fn names() {
        assert!(valid_name("api-2.0_x"));
        assert!(!valid_name(""));
        assert!(!valid_name("-leading"));
        assert!(!valid_name("a/b"));
        assert!(!valid_name("../escape"));
    }

    #[test]
    fn branches() {
        assert!(valid_branch("workspace/fix-1"));
        assert!(!valid_branch("a..b"));
        assert!(!valid_branch("trailing/"));
        assert!(!valid_branch("/leading"));
        assert!(!valid_branch("has space"));
    }
}
