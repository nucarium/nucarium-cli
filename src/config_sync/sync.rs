//! The work of a config sync: fetch the pinned branch, verify its tip, read
//! the allowlisted paths from the tree, and write them into each
//! environment's config folder.
//!
//! Everything that knows what an agent's config folder looks like is in this
//! file; what git is asked is in [`repo`], and how the owner's settings are
//! laid under the entries `nucleate` and `nucleated` own is in [`merge`].
//!
//! Where things rest. The config folders hold what the owner's repository
//! says they hold. The cache folder holds the clone, a note per environment
//! of the files a sync wrote (with their names), the owner's settings as
//! last applied, and one copy of what the last sync replaced. The state
//! folder holds `config-sync.json` and nothing else of this feature: commit
//! ids, yes-or-noes, times and words from the fixed list in [`Why`].
//!
//! What is never said. The repository's address and branch, a file's name
//! or content, and git's own words for a failure are not logged, not put in
//! the state folder and not sent. A log line says an environment's name and
//! fixed words.

use super::{read_status, write_status, State, Status, Synced};
use crate::envelope::{unix_ms, valid_commit_id};
use crate::paths;
use crate::settings::{ConfigSync, Environment, OnDrift, Settings};
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod merge;
mod repo;

use repo::{Entry, FetchFailure, Repo};

/// The most files one environment's config may come to, the most one file
/// may hold, and the most they may hold together.
const MAX_FILES: usize = 2_000;
const MAX_FILE: u64 = 1024 * 1024;
const MAX_TOTAL: u64 = 20 * 1024 * 1024;
/// A fetch that failed, or a commit that could not be written, is tried
/// again this soon, or at the sync's own interval when that is sooner.
const RETRY: Duration = Duration::from_secs(300);
/// How long `nucleated config sync` waits for a pass that is under way.
const WAIT_FOR_PASS: Duration = Duration::from_secs(60);

/// What one agent's config folder looks like: the only names a sync reads
/// from the repository and writes under the folder. An agent with no entry
/// here is not synced. The repository uses the same names.
struct Layout {
    /// The settings file. Merged, never copied.
    settings: &'static str,
    /// The instructions file.
    instructions: &'static str,
    /// The folder of skills, one folder each.
    skills: &'static str,
    /// The variable that names a login's config folder. The owner's
    /// settings may not set it.
    config_dir_var: &'static str,
    /// Skill folder names that are the vendor's own and never synced.
    reserved_skill: fn(&str) -> bool,
}

/// Claude Code, from <https://code.claude.com/docs/en/claude-directory> and
/// <https://code.claude.com/docs/en/skills>: `settings.json`, `CLAUDE.md`
/// and `skills/<name>/` are files a person authors in the user scope. A
/// skill folder named `synced` is the vendor's own sync from claude.ai,
/// names starting `anthropic-skills` are the vendor's, and a name starting
/// with `.` (`.trash`) is the vendor's bookkeeping.
const CLAUDE_CODE: Layout = Layout {
    settings: "settings.json",
    instructions: "CLAUDE.md",
    skills: "skills",
    config_dir_var: "CLAUDE_CONFIG_DIR",
    reserved_skill: |name| {
        name.starts_with('.')
            || name.eq_ignore_ascii_case("synced")
            || name.to_ascii_lowercase().starts_with("anthropic-skills")
    },
};

fn layout(agent: &str) -> Option<&'static Layout> {
    match agent {
        "claude-code" => Some(&CLAUDE_CODE),
        _ => None,
    }
}

/// Why a sync stopped, as the finer fixed word `nucleated status` shows.
/// Each belongs to one of the words a heartbeat carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Why {
    FetchFailed,
    NoGit,
    FetchTimeout,
    AwaitingDryRun,
    HandChange,
    NoSigners,
    Unverified,
    NotDescendant,
    InvalidSettings,
    ForbiddenKey,
    UnsafeEntry,
    TooLarge,
    ReadFailed,
    NoConfigDir,
    SettingsUnreadable,
    UnsafeDestination,
    WriteFailed,
}

impl Why {
    const ALL: [Why; 17] = [
        Why::FetchFailed,
        Why::NoGit,
        Why::FetchTimeout,
        Why::AwaitingDryRun,
        Why::HandChange,
        Why::NoSigners,
        Why::Unverified,
        Why::NotDescendant,
        Why::InvalidSettings,
        Why::ForbiddenKey,
        Why::UnsafeEntry,
        Why::TooLarge,
        Why::ReadFailed,
        Why::NoConfigDir,
        Why::SettingsUnreadable,
        Why::UnsafeDestination,
        Why::WriteFailed,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Why::FetchFailed => "fetch_failed",
            Why::NoGit => "no_git",
            Why::FetchTimeout => "fetch_timeout",
            Why::AwaitingDryRun => "awaiting_dry_run",
            Why::HandChange => "hand_change",
            Why::NoSigners => "no_signers",
            Why::Unverified => "unverified",
            Why::NotDescendant => "not_descendant",
            Why::InvalidSettings => "invalid_settings",
            Why::ForbiddenKey => "forbidden_key",
            Why::UnsafeEntry => "unsafe_entry",
            Why::TooLarge => "too_large",
            Why::ReadFailed => "read_failed",
            Why::NoConfigDir => "no_config_dir",
            Why::SettingsUnreadable => "settings_unreadable",
            Why::UnsafeDestination => "unsafe_destination",
            Why::WriteFailed => "write_failed",
        }
    }

    fn parse(word: &str) -> Option<Why> {
        Why::ALL.into_iter().find(|why| why.as_str() == word)
    }

    fn state(self) -> State {
        match self {
            Why::FetchFailed | Why::NoGit | Why::FetchTimeout => State::Unreachable,
            Why::AwaitingDryRun => State::Pending,
            Why::HandChange => State::Held,
            Why::NoSigners
            | Why::Unverified
            | Why::NotDescendant
            | Why::InvalidSettings
            | Why::ForbiddenKey
            | Why::UnsafeEntry
            | Why::TooLarge => State::Rejected,
            Why::ReadFailed
            | Why::NoConfigDir
            | Why::SettingsUnreadable
            | Why::UnsafeDestination
            | Why::WriteFailed => State::Failed,
        }
    }
}

/// Which repository and branch something in the cache came from. Kept in
/// the cache folder only.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Source {
    repository: String,
    branch: String,
}

/// What the last fetch found.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Fetched {
    #[serde(default)]
    source: Source,
    #[serde(default)]
    attempted_at_ms: u64,
    #[serde(default)]
    ok: bool,
    /// For a fetch that failed, which way: one of the fixed words of
    /// [`Why`] that stand for an unreachable repository.
    #[serde(default)]
    failure: Option<String>,
    #[serde(default)]
    tip: Option<String>,
}

/// What a file looked like when it was last known to be right, or wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Stat {
    size: u64,
    mtime_s: u64,
    mtime_ns: u32,
    executable: bool,
}

/// One file a sync wrote.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Written {
    /// Git's id for what was written.
    id: String,
    stat: Stat,
    /// Set when the file was last found changed, so that it is not read
    /// again until it changes again.
    #[serde(default)]
    dirty: Option<Stat>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SettingsKept {
    #[serde(default)]
    stat: Option<Stat>,
    #[serde(default)]
    modified: bool,
}

/// What the signature check went by: whether one was asked for, and the
/// signers file as it was.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Signers {
    #[serde(default)]
    required: bool,
    #[serde(default)]
    file: Option<Stat>,
}

/// A commit that could not be applied, so it is not tried at every pass.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Stuck {
    commit: String,
    detail: String,
    #[serde(default)]
    at_ms: u64,
    #[serde(default)]
    signers: Signers,
}

/// What is kept about one environment, in the cache folder.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Kept {
    #[serde(default)]
    source: Source,
    /// The owner has run a dry run for this environment and this
    /// repository. Nothing is applied to it before.
    #[serde(default)]
    approved: bool,
    #[serde(default)]
    commit: Option<String>,
    #[serde(default)]
    applied_at_ms: Option<u64>,
    /// The files a sync wrote, by their path under the config folder.
    #[serde(default)]
    files: BTreeMap<String, Written>,
    /// Set while the settings file is one the sync writes.
    #[serde(default)]
    settings: Option<SettingsKept>,
    #[serde(default)]
    stuck: Option<Stuck>,
}

impl Kept {
    fn file(dir: &Path) -> PathBuf {
        dir.join("sync.json")
    }

    fn load(dir: &Path) -> Kept {
        fs::read_to_string(Kept::file(dir))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn save(&self, dir: &Path) -> bool {
        serde_json::to_vec(self)
            .ok()
            .is_some_and(|bytes| paths::write_private(&Kept::file(dir), &bytes).is_ok())
    }

    /// The reason this commit was last stopped for, while that reason can
    /// still hold: a refusal until the signers change, a failure to write
    /// until it is time to try again.
    fn still_stuck(&self, commit: &str, signers: &Signers, now_ms: u64) -> Option<Why> {
        let stuck = self.stuck.as_ref().filter(|stuck| stuck.commit == commit)?;
        let why = Why::parse(&stuck.detail)?;
        let holds = match why.state() {
            State::Rejected => stuck.signers == *signers,
            _ => now_ms
                .checked_sub(stuck.at_ms)
                .is_some_and(|age| age < RETRY.as_millis() as u64),
        };
        holds.then_some(why)
    }
}

/// One file a commit says the config folder holds.
#[derive(Debug, Clone)]
struct Planned {
    id: String,
    size: u64,
    executable: bool,
}

/// What a commit says one environment's config folder holds.
struct Plan {
    files: BTreeMap<String, Planned>,
    /// The owner's settings, checked and with nothing owned in them.
    settings: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Add,
    Update,
    Remove,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Add => "add",
            Kind::Update => "update",
            Kind::Remove => "remove",
        }
    }
}

#[derive(Debug, Clone)]
struct Change {
    path: String,
    kind: Kind,
}

/// A plan held against the folder as it is: what would be written, what is
/// right already, what would go.
struct Prepared {
    /// The config folder, held open from the look to the write.
    folder: Folder,
    plan: Plan,
    changes: Vec<Change>,
    /// Files that are already what the commit says, as they are on disk.
    right: BTreeMap<String, Stat>,
    /// The settings file as it would be written, and whether that differs
    /// from what is there.
    settings: Option<(Value, bool)>,
}

/// The parts of a tree a sync may write, as found at the repository's root
/// or under one environment's own folder.
#[derive(Default)]
struct Picked {
    settings: Option<Entry>,
    instructions: Option<Entry>,
    /// By skill name, then by the file's path under the config folder.
    skills: BTreeMap<String, BTreeMap<String, Entry>>,
}

impl Picked {
    /// Take an entry if its path is on the allowlist. Anything else is
    /// passed over unread. What is on the allowlist and is not a plain file
    /// with a plain name refuses the whole commit.
    fn take(&mut self, layout: &Layout, path: &str, entry: &Entry) -> Result<(), Why> {
        let skill = if path == layout.settings || path == layout.instructions {
            None
        } else if let Some(inside) = path
            .strip_prefix(layout.skills)
            .and_then(|rest| rest.strip_prefix('/'))
        {
            let Some((name, _)) = inside.split_once('/') else {
                // A file beside the skill folders is not a skill. A link or
                // a submodule there could become one.
                return if entry.is_file() {
                    Ok(())
                } else {
                    Err(Why::UnsafeEntry)
                };
            };
            if (layout.reserved_skill)(name) {
                return Ok(());
            }
            Some(name)
        } else {
            return Ok(());
        };
        if !entry.is_file() || !plain_path(path) {
            return Err(Why::UnsafeEntry);
        }
        let mut entry = entry.clone();
        entry.path = path.to_string();
        match skill {
            Some(name) => {
                self.skills
                    .entry(name.to_string())
                    .or_default()
                    .insert(path.to_string(), entry);
            }
            None if path == layout.settings => self.settings = Some(entry),
            None => self.instructions = Some(entry),
        }
        Ok(())
    }
}

/// A path whose every part is an ordinary name.
fn plain_path(path: &str) -> bool {
    path.len() <= 1024
        && path.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && !part
                    .chars()
                    .any(|c| c.is_control() || c == '\\' || c == char::REPLACEMENT_CHARACTER)
        })
}

fn stat(path: &Path) -> Option<Stat> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let modified = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    #[cfg(unix)]
    let executable = std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 != 0;
    #[cfg(not(unix))]
    let executable = false;
    Some(Stat {
        size: meta.len(),
        mtime_s: modified.as_secs(),
        mtime_ns: modified.subsec_nanos(),
        executable,
    })
}

/// A config folder, held open. Every file under it is looked at, read,
/// written and removed in the folder that holds it, reached from this one a
/// folder at a time and never through a link: what an agent leaves in its
/// config folder, a link swapped in for a folder or a file, a pipe in place
/// of a file, never sends a read or a write anywhere else, or waits.
struct Folder(paths::Dir);

impl Folder {
    /// The folder the environment's config names. That folder itself is
    /// the owner's to name, a link or not; nothing in it is followed.
    fn open(config_dir: &Path) -> Result<Folder, Why> {
        if config_dir.as_os_str().is_empty() {
            return Err(Why::NoConfigDir);
        }
        paths::Dir::open(config_dir, true)
            .map(Folder)
            .map_err(|_| Why::NoConfigDir)
    }

    /// The folder these parts name under this one, made where it is
    /// missing when `make`. Nothing when, without `make`, one is not there;
    /// an error when one is there and is not a folder, a link included.
    fn folder(&self, parts: &[&str], make: bool) -> Result<Option<paths::Dir>, Why> {
        let mut at = self.0.at(".").map_err(|_| Why::UnsafeDestination)?;
        for part in parts {
            let next = if make {
                at.at_or_make(part, 0o777)
            } else {
                at.at(part)
            };
            at = match next {
                Ok(next) => next,
                Err(error) if !make && error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(None)
                }
                Err(_) => return Err(Why::UnsafeDestination),
            };
        }
        Ok(Some(at))
    }

    /// The folder that holds `path`, and the file's name in it.
    fn parent<'p>(&self, path: &'p str, make: bool) -> Result<Option<(paths::Dir, &'p str)>, Why> {
        let parts: Vec<&str> = path.split('/').collect();
        let Some((name, above)) = parts.split_last() else {
            return Err(Why::UnsafeDestination);
        };
        Ok(self.folder(above, make)?.map(|dir| (dir, *name)))
    }

    /// Whether `path` can be written without passing through a link: no
    /// part of the way is anything but a folder, and what is at its end,
    /// if anything, is a regular file.
    fn check(&self, path: &str) -> Result<(), Why> {
        let Some((dir, name)) = self.parent(path, false)? else {
            return Ok(());
        };
        match dir.look(name) {
            Ok(entry) if entry.regular => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            _ => Err(Why::UnsafeDestination),
        }
    }

    /// What the regular file at `path` looks like. Nothing for anything
    /// else, or nothing.
    fn stat(&self, path: &str) -> Option<Stat> {
        let (dir, name) = self.parent(path, false).ok()??;
        let entry = dir.look(name).ok().filter(|entry| entry.regular)?;
        let modified = entry.modified?.duration_since(UNIX_EPOCH).ok()?;
        Some(Stat {
            size: entry.looked.len,
            mtime_s: modified.as_secs(),
            mtime_ns: entry.modified_ns,
            executable: entry.mode & 0o111 != 0,
        })
    }

    /// The bytes of the regular file at `path`, at most `max` of them.
    fn read(&self, path: &str, max: u64) -> Option<Vec<u8>> {
        let (dir, name) = self.parent(path, false).ok()??;
        dir.read_bytes(name, max).ok()
    }

    /// Write a file whole, with exactly `mode`: a new file of its own beside
    /// its place, then renamed over whatever is there, a link included,
    /// which is replaced and never written through. Folders missing on the
    /// way are made.
    fn write(&self, path: &str, bytes: &[u8], mode: u32) -> Result<(), Why> {
        let (dir, name) = self.parent(path, true)?.ok_or(Why::UnsafeDestination)?;
        dir.replace_with_mode(name, bytes, mode)
            .map_err(|_| Why::WriteFailed)
    }

    /// Remove the file at `path`, and then each folder above it that is
    /// left empty, up to but not including `keep`, the first part of the
    /// path. A link is removed, never what it names.
    fn remove(&self, path: &str, keep: &str) -> Result<(), Why> {
        let (dir, name) = self.parent(path, false)?.ok_or(Why::WriteFailed)?;
        dir.unlink(name).map_err(|_| Why::WriteFailed)?;
        let parts: Vec<&str> = path.split('/').collect();
        if parts.first() != Some(&keep) {
            return Ok(());
        }
        // The folder parts[..at] is removed from parts[..at - 1].
        for at in (2..parts.len()).rev() {
            let Ok(Some(above)) = self.folder(&parts[..at - 1], false) else {
                break;
            };
            if above.remove_dir(parts[at - 1]).is_err() {
                break;
            }
        }
        Ok(())
    }

    /// The ids git would give the files at these paths as they are now, in
    /// order. Each is read here, as [`Folder::read`] reads one, into a copy
    /// of the daemon's own in `scratch`, and git is asked of the copies:
    /// git itself never opens a path in the config folder. A file that
    /// cannot be read so has no id, which matches none.
    fn ids(&self, repo: &Repo, scratch: &Path, paths: &[&str]) -> Option<Vec<String>> {
        let _ = fs::remove_dir_all(scratch);
        let mut copies = Vec::new();
        let mut at = Vec::with_capacity(paths.len());
        for (index, path) in paths.iter().enumerate() {
            let copy = scratch.join(index.to_string());
            match self.read(path, MAX_FILE) {
                Some(bytes) if paths::write_private(&copy, &bytes).is_ok() => {
                    at.push(Some(copies.len()));
                    copies.push(copy);
                }
                _ => at.push(None),
            }
        }
        let ids = if copies.is_empty() {
            Some(Vec::new())
        } else {
            repo.ids_of(&copies)
        };
        let _ = fs::remove_dir_all(scratch);
        let ids = ids?;
        Some(
            at.into_iter()
                .map(|at| at.map_or_else(String::new, |at| ids[at].clone()))
                .collect(),
        )
    }
}

/// The settings file in the config folder, if there is one. An error when it
/// is there and cannot be read as settings: the entries in it that are owned
/// could then not be carried over.
fn settings_on_disk(folder: &Folder, name: &str) -> Result<Option<Value>, Why> {
    let Some((dir, name)) = folder.parent(name, false)? else {
        return Ok(None);
    };
    let bytes = match dir.look(name) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Ok(entry) if entry.regular && entry.looked.len <= 4 * MAX_FILE => dir
            .read_bytes(name, 4 * MAX_FILE)
            .map_err(|_| Why::SettingsUnreadable)?,
        _ => return Err(Why::SettingsUnreadable),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| Why::SettingsUnreadable)
}

/// Held while a sync works, so the daemon's pass and a sync run by hand
/// never write the same folder at once. It lets go when dropped, and when
/// the process holding it dies.
struct Lock(fs::File);

impl Drop for Lock {
    fn drop(&mut self) {
        // Let go by name, not only by closing: a program another thread is
        // starting at this moment holds a copy of the open file for an
        // instant, and the lock would outlive this one with it.
        #[cfg(unix)]
        // SAFETY: as in `take`.
        unsafe {
            libc::flock(
                std::os::unix::io::AsRawFd::as_raw_fd(&self.0),
                libc::LOCK_UN,
            );
        }
        #[cfg(not(unix))]
        let _ = &self.0;
    }
}

impl Lock {
    fn take(root: &Path, wait: Duration) -> Option<Lock> {
        paths::create_private_dir(root).ok()?;
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(root.join("lock"))
            .ok()?;
        let deadline = Instant::now() + wait;
        loop {
            #[cfg(unix)]
            // SAFETY: `flock` takes no pointers, and the descriptor is this
            // open file's for as long as `file` lives.
            let held = unsafe {
                libc::flock(
                    std::os::unix::io::AsRawFd::as_raw_fd(&file),
                    libc::LOCK_EX | libc::LOCK_NB,
                ) == 0
            };
            #[cfg(not(unix))]
            let held = true;
            if held {
                return Some(Lock(file));
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// The daemon's own pass.
    Scheduled,
    /// `nucleated config sync --dry-run`.
    Dry,
    /// `nucleated config sync`.
    Now,
}

/// How one environment came out of a pass.
struct Outcome {
    why: Option<Why>,
    /// Nothing is known yet: no fetch has been made.
    unknown: bool,
    action: &'static str,
    changes: Vec<Change>,
    applied: bool,
}

impl Outcome {
    fn stopped(why: Why) -> Outcome {
        Outcome {
            why: Some(why),
            unknown: false,
            action: why.state().as_str(),
            changes: Vec::new(),
            applied: false,
        }
    }

    fn fine(action: &'static str, changes: Vec<Change>, applied: bool) -> Outcome {
        Outcome {
            why: None,
            unknown: false,
            action,
            changes,
            applied,
        }
    }

    fn state(&self) -> Option<State> {
        match self.why {
            Some(why) => Some(why.state()),
            None if self.unknown => None,
            None => Some(State::Ok),
        }
    }
}

/// One pass over the environments, by the daemon or by hand.
struct Run<'a> {
    config_sync: &'a ConfigSync,
    root: PathBuf,
    repo: Repo,
    source: Source,
    fetched: Fetched,
    signers: Signers,
    now_ms: u64,
    /// Commits whose signature has been checked in this pass.
    verified: HashMap<String, bool>,
}

impl<'a> Run<'a> {
    fn open(settings: &Settings, config_sync: &'a ConfigSync, now: SystemTime) -> Run<'a> {
        let root = settings.cache_dir.join("config-sync");
        let repo = Repo::at(root.join("repo.git"));
        let source = Source {
            repository: config_sync.repository.clone(),
            branch: config_sync.branch.clone(),
        };
        let mut fetched: Fetched = fs::read_to_string(root.join("fetch.json"))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        if fetched.source != source {
            // Another repository, or another branch of it: what was fetched
            // before says nothing about this one.
            repo.forget();
            fetched = Fetched {
                source: source.clone(),
                ..Fetched::default()
            };
        }
        let signers = Signers {
            required: config_sync.require_signed,
            file: config_sync
                .allowed_signers
                .as_deref()
                .filter(|_| config_sync.require_signed)
                .and_then(stat),
        };
        Run {
            config_sync,
            root,
            repo,
            source,
            fetched,
            signers,
            now_ms: unix_ms(now),
            verified: HashMap::new(),
        }
    }

    fn fetch_due(&self) -> bool {
        let Some(interval) = self.config_sync.interval else {
            return false;
        };
        if self.fetched.attempted_at_ms == 0 {
            return true;
        }
        let every = if self.fetched.ok {
            interval
        } else {
            interval.min(RETRY)
        };
        self.now_ms
            .checked_sub(self.fetched.attempted_at_ms)
            .is_none_or(|age| age >= every.as_millis() as u64)
    }

    fn fetch(&mut self) {
        let failure = self
            .repo
            .fetch(&self.source.repository, &self.source.branch)
            .err()
            .map(|failure| match failure {
                FetchFailure::NoGit => Why::NoGit,
                FetchFailure::Late => Why::FetchTimeout,
                FetchFailure::Refused => Why::FetchFailed,
            });
        self.fetched.ok = failure.is_none();
        self.fetched.attempted_at_ms = self.now_ms.max(1);
        if self.fetched.ok {
            self.fetched.tip = self.repo.tip(&self.source.branch);
            self.fetched.ok = self.fetched.tip.is_some();
        }
        self.fetched.failure =
            (!self.fetched.ok).then(|| failure.unwrap_or(Why::FetchFailed).as_str().to_string());
        if let Ok(bytes) = serde_json::to_vec(&self.fetched) {
            let _ = paths::write_private(&self.root.join("fetch.json"), &bytes);
        }
    }

    fn environment_dir(&self, environment: &Environment) -> PathBuf {
        self.root.join("env").join(&environment.name)
    }

    /// What a commit says this environment's config folder holds: the
    /// repository's root, with the environment's own folder laid over it.
    fn plan(&self, layout: &Layout, environment: &Environment, commit: &str) -> Result<Plan, Why> {
        let own = format!("environments/{}", environment.name);
        let entries = self
            .repo
            .tree(
                commit,
                &[layout.settings, layout.instructions, layout.skills, &own],
            )
            .ok_or(Why::ReadFailed)?;
        let own = format!("{own}/");
        let (mut root, mut over) = (Picked::default(), Picked::default());
        for entry in &entries {
            match entry.path.strip_prefix(&own) {
                Some(path) => over.take(layout, path, entry)?,
                None => root.take(layout, &entry.path, entry)?,
            }
        }

        let mut files = BTreeMap::new();
        let mut total = 0u64;
        let mut add = |entry: Entry| -> Result<(), Why> {
            let size = entry.size.unwrap_or(0);
            total += size;
            if size > MAX_FILE || total > MAX_TOTAL {
                return Err(Why::TooLarge);
            }
            files.insert(
                entry.path.clone(),
                Planned {
                    executable: entry.executable(),
                    id: entry.id,
                    size,
                },
            );
            Ok(())
        };
        if let Some(entry) = over.instructions.or(root.instructions) {
            add(entry)?;
        }
        // A skill the environment has of its own replaces the root's whole.
        for name in over.skills.keys() {
            root.skills.remove(name);
        }
        for entry in root
            .skills
            .into_values()
            .chain(over.skills.into_values())
            .flatten()
            .map(|(_, entry)| entry)
        {
            add(entry)?;
        }
        if files.len() > MAX_FILES {
            return Err(Why::TooLarge);
        }

        let read = |entry: Option<Entry>| -> Result<Option<Value>, Why> {
            let Some(entry) = entry else {
                return Ok(None);
            };
            if entry.size.unwrap_or(0) > MAX_FILE {
                return Err(Why::TooLarge);
            }
            let bytes = self.repo.blob(&entry.id, MAX_FILE).ok_or(Why::ReadFailed)?;
            serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|_| Why::InvalidSettings)
        };
        let settings = match (read(root.settings)?, read(over.settings)?) {
            (Some(base), Some(over)) => Some(merge::overlay(base, over)),
            (base, over) => over.or(base),
        };
        let settings = settings
            .map(|settings| {
                let ours = merge::Ours::on_this_box();
                merge::owners(&ours, settings, layout.config_dir_var).map_err(|refused| {
                    match refused {
                        merge::Refused::Invalid => Why::InvalidSettings,
                        merge::Refused::ForbiddenKey => Why::ForbiddenKey,
                    }
                })
            })
            .transpose()?;
        Ok(Plan { files, settings })
    }

    /// Check a commit, read what it holds for one environment, and hold
    /// that against the config folder as it is. Nothing is written.
    fn prepare(
        &mut self,
        layout: &Layout,
        environment: &Environment,
        config_dir: &Path,
        dir: &Path,
        kept: &Kept,
        commit: &str,
    ) -> Result<Prepared, Why> {
        if self.config_sync.require_signed {
            let signers = self
                .config_sync
                .allowed_signers
                .as_deref()
                .filter(|_| self.signers.file.is_some())
                .ok_or(Why::NoSigners)?;
            let repo = &self.repo;
            let verified = *self
                .verified
                .entry(commit.to_string())
                .or_insert_with(|| repo.verified(commit, signers));
            if !verified {
                return Err(Why::Unverified);
            }
        }
        // An older commit, however well signed, is not a newer one.
        if let Some(applied) = kept.commit.as_deref().filter(|applied| *applied != commit) {
            if !self.repo.descends(commit, applied) {
                return Err(Why::NotDescendant);
            }
        }
        let plan = self.plan(layout, environment, commit)?;
        let folder = Folder::open(config_dir)?;

        let mut changes = Vec::new();
        let mut right = BTreeMap::new();
        let mut unsure: Vec<(&String, Stat)> = Vec::new();
        for (path, planned) in &plan.files {
            folder.check(path)?;
            match folder.stat(path) {
                None => changes.push(Change {
                    path: path.clone(),
                    kind: Kind::Add,
                }),
                Some(now)
                    if kept
                        .files
                        .get(path)
                        .is_some_and(|written| written.id == planned.id && written.stat == now)
                        && now.executable == planned.executable =>
                {
                    right.insert(path.clone(), now);
                }
                Some(now) => unsure.push((path, now)),
            }
        }
        if !unsure.is_empty() {
            let files: Vec<&str> = unsure.iter().map(|(path, _)| path.as_str()).collect();
            let ids = folder
                .ids(&self.repo, &dir.join("hashing"), &files)
                .ok_or(Why::ReadFailed)?;
            for ((path, now), id) in unsure.into_iter().zip(ids) {
                let planned = &plan.files[path];
                if id == planned.id && now.executable == planned.executable {
                    right.insert(path.clone(), now);
                } else {
                    changes.push(Change {
                        path: path.clone(),
                        kind: Kind::Update,
                    });
                }
            }
        }
        // Only a file an earlier sync wrote is ever removed.
        for path in kept
            .files
            .keys()
            .filter(|path| !plan.files.contains_key(*path))
        {
            folder.check(path)?;
            if folder.stat(path).is_some() {
                changes.push(Change {
                    path: path.clone(),
                    kind: Kind::Remove,
                });
            }
        }
        // The settings file is the sync's while the repository has one, and
        // once more after it stops having one, to take the owner's out.
        let settings = if plan.settings.is_some() || kept.settings.is_some() {
            folder
                .check(layout.settings)
                .map_err(|_| Why::UnsafeDestination)?;
            let current = settings_on_disk(&folder, layout.settings)?;
            let owner = plan.settings.clone().unwrap_or_else(|| json!({}));
            let merged = merge::merged(&merge::Ours::on_this_box(), &owner, current.as_ref());
            let differs = current.as_ref() != Some(&merged);
            if differs {
                changes.push(Change {
                    path: layout.settings.to_string(),
                    kind: if current.is_some() {
                        Kind::Update
                    } else {
                        Kind::Add
                    },
                });
            }
            Some((merged, differs))
        } else {
            None
        };
        changes.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(Prepared {
            folder,
            plan,
            changes,
            right,
            settings,
        })
    }

    /// Make the config folder what the commit says. One copy of every file
    /// this replaces or removes is kept in the cache folder first.
    #[allow(clippy::too_many_arguments)]
    fn write(
        &self,
        layout: &Layout,
        dir: &Path,
        kept: &mut Kept,
        commit: &str,
        prepared: Prepared,
    ) -> Result<(), Why> {
        let Prepared {
            folder,
            plan,
            changes,
            right,
            settings,
        } = prepared;
        // Everything to be written is read first, so a commit that cannot
        // be read whole writes nothing.
        let mut contents: Vec<(&Change, Vec<u8>)> = Vec::new();
        for change in changes.iter().filter(|change| change.kind != Kind::Remove) {
            let Some(planned) = plan.files.get(&change.path) else {
                continue;
            };
            let bytes = self
                .repo
                .blob(&planned.id, MAX_FILE)
                .filter(|bytes| bytes.len() as u64 == planned.size)
                .ok_or(Why::ReadFailed)?;
            contents.push((change, bytes));
        }

        let replaced: Vec<&Change> = changes
            .iter()
            .filter(|change| change.kind != Kind::Add)
            .collect();
        if !replaced.is_empty() {
            let copy = dir.join("replaced");
            let _ = fs::remove_dir_all(&copy);
            for change in &replaced {
                // Read as any file in the config folder is: a link or a
                // pipe in its place is not followed, and is no copy.
                let bytes = folder
                    .read(&change.path, 4 * MAX_FILE)
                    .ok_or(Why::WriteFailed)?;
                paths::write_private(&copy.join(&change.path), &bytes)
                    .map_err(|_| Why::WriteFailed)?;
            }
        }

        let mut files: BTreeMap<String, Written> = BTreeMap::new();
        let known = |path: &str, now: Stat| Written {
            id: plan.files[path].id.clone(),
            stat: now,
            dirty: None,
        };
        for (path, now) in &right {
            files.insert(path.clone(), known(path, *now));
        }
        for (change, bytes) in &contents {
            let mode = if plan.files[&change.path].executable {
                0o755
            } else {
                0o644
            };
            folder.write(&change.path, bytes, mode)?;
            let now = folder.stat(&change.path).ok_or(Why::WriteFailed)?;
            files.insert(change.path.clone(), known(&change.path, now));
        }
        for change in changes.iter().filter(|change| change.kind == Kind::Remove) {
            // A skill's folder that is left empty goes too; the folder of
            // skills itself stays.
            folder.remove(&change.path, layout.skills)?;
        }

        // The settings file last: it is what turns the rest on.
        let owners = dir.join("owner-settings.json");
        match &plan.settings {
            Some(owner) => paths::write_private(&owners, merge::text(owner).as_bytes())
                .map_err(|_| Why::WriteFailed)?,
            None => {
                let _ = fs::remove_file(&owners);
            }
        }
        if let Some((merged, true)) = &settings {
            // A file that is already there keeps who may read it.
            let mode = folder
                .parent(layout.settings, false)
                .ok()
                .flatten()
                .and_then(|(dir, name)| dir.look(name).ok())
                .filter(|entry| entry.regular)
                .map_or(0o600, |entry| entry.mode & 0o777);
            folder.write(layout.settings, merge::text(merged).as_bytes(), mode)?;
        }

        kept.commit = Some(commit.to_string());
        kept.applied_at_ms = Some(self.now_ms);
        kept.files = files;
        kept.settings = plan.settings.as_ref().map(|_| SettingsKept {
            stat: folder.stat(layout.settings),
            modified: false,
        });
        kept.stuck = None;
        if kept.save(dir) {
            Ok(())
        } else {
            Err(Why::WriteFailed)
        }
    }

    /// Whether a file the sync wrote differs from the commit it was applied
    /// from. One `lstat` per file; a file is read only when that has moved.
    /// Returns the answer and whether what is kept changed.
    fn drift(
        &self,
        layout: &Layout,
        config_dir: &Path,
        dir: &Path,
        kept: &mut Kept,
    ) -> (bool, bool) {
        let (mut modified, mut changed) = (false, false);
        let folder = Folder::open(config_dir).ok();
        let stat = |path: &str| folder.as_ref().and_then(|folder| folder.stat(path));
        let mut moved: Vec<(String, Stat)> = Vec::new();
        for (path, written) in &kept.files {
            match stat(path) {
                None => modified = true,
                Some(now) if now == written.stat => {}
                Some(now) if Some(now) == written.dirty => modified = true,
                Some(now) => moved.push((path.clone(), now)),
            }
        }
        if let (false, Some(folder)) = (moved.is_empty(), &folder) {
            let files: Vec<&str> = moved.iter().map(|(path, _)| path.as_str()).collect();
            match folder.ids(&self.repo, &dir.join("hashing"), &files) {
                Some(ids) => {
                    for ((path, now), id) in moved.into_iter().zip(ids) {
                        let Some(written) = kept.files.get_mut(&path) else {
                            continue;
                        };
                        if id == written.id && now.executable == written.stat.executable {
                            written.stat = now;
                            written.dirty = None;
                        } else {
                            written.dirty = Some(now);
                            modified = true;
                        }
                        changed = true;
                    }
                }
                // It moved, and what it holds now cannot be told.
                None => modified = true,
            }
        }
        if let Some(settings) = &mut kept.settings {
            let now = stat(layout.settings);
            if now.is_none() || now != settings.stat {
                // By meaning, not by bytes: the agent rewrites this file
                // itself, and so does whoever registers the hooks.
                let owner: Option<Value> = fs::read(dir.join("owner-settings.json"))
                    .ok()
                    .and_then(|bytes| serde_json::from_slice(&bytes).ok());
                let current = folder
                    .as_ref()
                    .filter(|_| now.is_some())
                    .and_then(|folder| settings_on_disk(folder, layout.settings).ok().flatten());
                let differs = match (owner, current) {
                    (Some(owner), Some(current)) => {
                        !merge::same_but_for_owned(&merge::Ours::on_this_box(), &owner, &current)
                    }
                    _ => true,
                };
                if settings.stat != now || settings.modified != differs {
                    settings.stat = now;
                    settings.modified = differs;
                    changed = true;
                }
            }
            modified |= settings.modified;
        }
        (modified, changed)
    }

    /// One environment: see whether its files have been changed by hand,
    /// then decide, and in a pass that applies, apply.
    fn one(&mut self, environment: &Environment, layout: &Layout, mode: Mode) -> (Synced, Value) {
        let dir = self.environment_dir(environment);
        let mut kept = Kept::load(&dir);
        if kept.source != self.source {
            // The files an earlier sync wrote are still its own, to replace
            // or remove. The commit they came from, and the owner's go-ahead,
            // were for another repository.
            kept.source = self.source.clone();
            kept.approved = false;
            kept.commit = None;
            kept.applied_at_ms = None;
            kept.stuck = None;
        }
        let config_dir = environment.config_dir.clone().unwrap_or_default();
        let mut modified = None;
        if kept.commit.is_some() {
            let (differs, changed) = self.drift(layout, &config_dir, &dir, &mut kept);
            modified = Some(differs);
            if changed {
                kept.save(&dir);
            }
        }
        let outcome = self.decide(
            layout,
            environment,
            &config_dir,
            &dir,
            &mut kept,
            modified,
            mode,
        );
        if outcome.applied {
            modified = Some(false);
        }
        let commit = kept.commit.clone().filter(|id| valid_commit_id(id));
        let synced = Synced {
            modified: modified.filter(|_| commit.is_some()),
            state: outcome.state(),
            detail: outcome.why.map(|why| why.as_str().to_string()),
            checked_at_ms: self.now_ms,
            applied_at_ms: kept.applied_at_ms.filter(|_| commit.is_some()),
            commit,
        };
        let changes: Vec<Value> = outcome
            .changes
            .iter()
            .map(|change| json!({ "path": change.path, "change": change.kind.as_str() }))
            .collect();
        let report = json!({
            "environment": environment.name,
            "action": outcome.action,
            "detail": synced.detail,
            "commit": self.fetched.tip,
            "applied_commit": synced.commit,
            "modified": synced.modified,
            "changes": changes,
        });
        (synced, report)
    }

    #[allow(clippy::too_many_arguments)]
    fn decide(
        &mut self,
        layout: &Layout,
        environment: &Environment,
        config_dir: &Path,
        dir: &Path,
        kept: &mut Kept,
        modified: Option<bool>,
        mode: Mode,
    ) -> Outcome {
        if !self.fetched.ok && (self.fetched.attempted_at_ms != 0 || mode != Mode::Scheduled) {
            // The cache file is the box's own, and something else may have
            // written to it: only a word for an unreachable repository is
            // taken from it.
            let why = self
                .fetched
                .failure
                .as_deref()
                .and_then(Why::parse)
                .filter(|why| why.state() == State::Unreachable)
                .unwrap_or(Why::FetchFailed);
            return Outcome::stopped(why);
        }
        let Some(tip) = self.fetched.tip.clone() else {
            return Outcome {
                unknown: true,
                ..Outcome::fine("not_fetched", Vec::new(), false)
            };
        };
        let behind = kept.commit.as_deref() != Some(tip.as_str());
        let held = modified == Some(true) && self.config_sync.on_drift == OnDrift::Keep;
        if mode == Mode::Scheduled {
            if !behind {
                return Outcome::fine("up_to_date", Vec::new(), false);
            }
            if let Some(why) = kept.still_stuck(&tip, &self.signers, self.now_ms) {
                return Outcome::stopped(why);
            }
            if !kept.approved {
                return Outcome::stopped(Why::AwaitingDryRun);
            }
            if held {
                return Outcome::stopped(Why::HandChange);
            }
        }
        let prepared = match self.prepare(layout, environment, config_dir, dir, kept, &tip) {
            Ok(prepared) => prepared,
            Err(why) => return self.stuck(kept, dir, &tip, why),
        };
        if kept.stuck.take().is_some() {
            kept.save(dir);
        }
        let changes = prepared.changes.clone();
        let to_do = behind || !changes.is_empty();
        match mode {
            Mode::Dry => {
                // The owner has now seen what would change here.
                if !kept.approved {
                    kept.approved = true;
                    kept.save(dir);
                }
                let action = if to_do { "would_apply" } else { "up_to_date" };
                return Outcome::fine(action, changes, false);
            }
            Mode::Now if !to_do => return Outcome::fine("up_to_date", changes, false),
            Mode::Now if !kept.approved => {
                return Outcome {
                    changes,
                    ..Outcome::stopped(Why::AwaitingDryRun)
                }
            }
            Mode::Now if held => {
                return Outcome {
                    changes,
                    ..Outcome::stopped(Why::HandChange)
                }
            }
            Mode::Now | Mode::Scheduled => {}
        }
        match self.write(layout, dir, kept, &tip, prepared) {
            Ok(()) => Outcome::fine("applied", changes, true),
            Err(why) => self.stuck(kept, dir, &tip, why),
        }
    }

    /// Note why a commit was stopped, so it is not tried again at once.
    fn stuck(&self, kept: &mut Kept, dir: &Path, commit: &str, why: Why) -> Outcome {
        kept.stuck = Some(Stuck {
            commit: commit.to_string(),
            detail: why.as_str().to_string(),
            at_ms: self.now_ms,
            signers: self.signers.clone(),
        });
        kept.save(dir);
        Outcome::stopped(why)
    }
}

/// Say on the box's own log that an environment's sync now stands
/// differently: its name and fixed words, never anything of the repository.
fn log_change(name: &str, before: Option<&Synced>, after: &Synced) {
    let said = |synced: &Synced| {
        (
            synced.state,
            synced.detail.clone(),
            synced.commit.clone(),
            synced.modified,
        )
    };
    if before.map(said) == Some(said(after)) {
        return;
    }
    let mut line = format!("nucleated: config sync for {name}:");
    match after.state {
        Some(state) => line.push_str(&format!(" {}", state.as_str())),
        None => line.push_str(" not fetched yet"),
    }
    if let Some(detail) = &after.detail {
        line.push_str(&format!(" ({detail})"));
    }
    if let Some(commit) = &after.commit {
        line.push_str(&format!(", at {}", &commit[..8.min(commit.len())]));
    }
    if after.modified == Some(true) {
        line.push_str(", changed by hand");
    }
    eprintln!("{line}");
}

/// One pass, called every [`super::PASS_EVERY`] while `[config_sync]` is set.
/// It decides for itself whether a fetch is due, and records what it found
/// with [`super::write_status`]. A pass with no fetch due and nothing new to
/// apply runs no program: it looks at each synced file once.
pub fn pass(settings: &Settings, config_sync: &ConfigSync, now: SystemTime) {
    let root = settings.cache_dir.join("config-sync");
    // A sync run by hand is at work. It writes the state itself.
    let Some(_lock) = Lock::take(&root, Duration::ZERO) else {
        return;
    };
    let mut run = Run::open(settings, config_sync, now);
    if run.fetch_due() {
        run.fetch();
    }
    let before = read_status(settings).unwrap_or_default();
    let mut status = Status::default();
    for environment in super::synced_environments(settings) {
        // An agent whose config folder is not described is not synced, and
        // nothing is said about its config.
        let Some(layout) = layout(&environment.agent) else {
            continue;
        };
        let (synced, _) = run.one(environment, layout, Mode::Scheduled);
        log_change(
            &environment.name,
            before.environments.get(&environment.name),
            &synced,
        );
        status.environments.insert(environment.name.clone(), synced);
    }
    let _ = write_status(&settings.state_dir, &status);
}

/// One pass now, for the environments given. Returns the report to print and
/// whether nothing in it failed. With `dry_run` nothing is written to a
/// config folder; the report says what would be, and from then on the
/// daemon may apply to those environments.
pub fn run_now(
    settings: &Settings,
    config_sync: &ConfigSync,
    environments: &[&Environment],
    dry_run: bool,
) -> Result<(Value, bool)> {
    let root = settings.cache_dir.join("config-sync");
    let Some(_lock) = Lock::take(&root, WAIT_FOR_PASS) else {
        bail!("another config sync is at work on this box; try again in a moment");
    };
    let mut run = Run::open(settings, config_sync, SystemTime::now());
    run.fetch();
    let mode = if dry_run { Mode::Dry } else { Mode::Now };
    let mut status = read_status(settings).unwrap_or_default();
    let mut ok = true;
    let mut reports = Vec::new();
    for environment in environments {
        let Some(layout) = layout(&environment.agent) else {
            reports.push(json!({
                "environment": environment.name,
                "action": "skipped",
                "detail": "no_layout",
            }));
            continue;
        };
        let (synced, report) = run.one(environment, layout, mode);
        ok &= synced.detail.is_none();
        if !dry_run {
            status.environments.insert(environment.name.clone(), synced);
        }
        reports.push(report);
    }
    if !dry_run {
        write_status(&settings.state_dir, &status)?;
    }
    // Whoever reads a dry run is deciding whether to let the first apply go
    // ahead. Say whether a commit has to be signed to get that far: a config
    // that only looks as if it asked for signatures must not pass unseen.
    let signatures = match config_sync.require_signed {
        true => "required",
        false => "not_checked",
    };
    Ok((
        json!({ "dry_run": dry_run, "signatures": signatures, "environments": reports }),
        ok,
    ))
}

#[cfg(test)]
mod tests {
    use super::{Folder, Why};
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::Path;
    use std::time::{Duration, Instant};

    fn fifo(path: &Path) {
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    }

    #[test]
    fn nothing_in_a_config_folder_is_read_or_written_through_a_link_or_waited_on() {
        let config = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        fs::write(elsewhere.path().join("CLAUDE.md"), "theirs").unwrap();
        fs::create_dir_all(elsewhere.path().join("review")).unwrap();
        fs::write(elsewhere.path().join("review/SKILL.md"), "theirs").unwrap();
        let folder = Folder::open(config.path()).unwrap();

        // A file that is a link: not read, and replaced as an entry when
        // written, never written through.
        symlink(
            elsewhere.path().join("CLAUDE.md"),
            config.path().join("CLAUDE.md"),
        )
        .unwrap();
        assert_eq!(folder.read("CLAUDE.md", 64), None);
        assert_eq!(folder.stat("CLAUDE.md"), None);
        assert_eq!(folder.check("CLAUDE.md"), Err(Why::UnsafeDestination));
        folder.write("CLAUDE.md", b"ours", 0o644).unwrap();
        assert_eq!(
            fs::read_to_string(elsewhere.path().join("CLAUDE.md")).unwrap(),
            "theirs"
        );
        assert_eq!(folder.read("CLAUDE.md", 64).unwrap(), b"ours");

        // A folder on the way that is a link: refused to look, to write
        // and to remove.
        symlink(elsewhere.path(), config.path().join("skills")).unwrap();
        assert_eq!(folder.read("skills/review/SKILL.md", 64), None);
        assert_eq!(
            folder.check("skills/review/SKILL.md"),
            Err(Why::UnsafeDestination)
        );
        assert!(folder
            .write("skills/review/SKILL.md", b"ours", 0o644)
            .is_err());
        assert!(folder.remove("skills/review/SKILL.md", "skills").is_err());
        assert_eq!(
            fs::read_to_string(elsewhere.path().join("review/SKILL.md")).unwrap(),
            "theirs"
        );

        // A pipe is not opened, so nothing waits on a writer.
        fifo(&config.path().join("pipe.md"));
        let started = Instant::now();
        assert_eq!(folder.read("pipe.md", 64), None);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn a_file_is_written_with_its_mode_and_its_empty_folders_go_with_it() {
        let config = tempfile::tempdir().unwrap();
        let folder = Folder::open(config.path()).unwrap();
        folder
            .write("skills/review/scripts/run.sh", b"#!/bin/sh\n", 0o755)
            .unwrap();
        assert!(
            folder
                .stat("skills/review/scripts/run.sh")
                .unwrap()
                .executable
        );
        folder.write("skills/review/SKILL.md", b"x", 0o644).unwrap();
        folder
            .remove("skills/review/scripts/run.sh", "skills")
            .unwrap();
        assert!(!config.path().join("skills/review/scripts").exists());
        assert!(config.path().join("skills/review/SKILL.md").is_file());
        folder.remove("skills/review/SKILL.md", "skills").unwrap();
        assert!(!config.path().join("skills/review").exists());
        assert!(config.path().join("skills").is_dir());
    }
}
