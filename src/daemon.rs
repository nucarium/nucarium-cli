//! `nucleated run`: the heartbeat and the forwarder.
//!
//! One loop, ticking twice a second. Each tick it notices a changed config,
//! token or maintenance pause, sends a heartbeat when one is due, applies new
//! spool files to the local session state, and sends what is worth sending.
//! Once a minute it also ends the sessions whose agent process has gone
//! without a `SessionEnd`.
//! Housekeeping and the reporter run beside it in threads of their own, so a
//! long fetch or a slow `git status` never delays a heartbeat.
//!
//! Nothing here can make a session wait: the hooks only write files, and this
//! loop only reads them. And nothing here acts on an agent: the daemon
//! reports and tidies, and starts, stops or pauses nothing.

use crate::credentials::{self, Stored, Token};
use crate::envelope::{self, rfc3339, unix_ms, Draft, Envelope, EventType};
use crate::health;
use crate::notifier::{Notifier, Outbound, Waiting};
use crate::process::{self, Identity};
use crate::reporter::{self, Counts};
use crate::repos::{self, Nucleus};
use crate::sessions::{self, Status, Store};
use crate::settings::{self, Environment, Settings, Target};
use crate::spool::{self, Record, Spool, Unread};
use crate::watch::{
    self, ApiError, Client, EnvironmentReport, Heartbeat, MachineHealth, Taken, UnsavedReport,
};
use crate::{agent, config_sync, driver, housekeeping, paths, pause, setup, usage, worktrees};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The most a heartbeat may be, well under the most Watch takes from a box
/// that reports worktrees. Session folders are left out to keep it so.
const MAX_HEARTBEAT: usize = 768 * 1024;

/// The numbers the loop runs on. Tests shorten them; the daemon uses the defaults.
#[derive(Debug, Clone)]
pub struct Timings {
    pub tick: Duration,
    /// Routine events wait this long for company before they are sent.
    pub batch_window: Duration,
    /// ...or until this many are waiting.
    pub batch_ready: usize,
    /// The most events in one request.
    pub batch_max: usize,
    /// A failed send is retried after this long, doubling to `backoff_max`.
    pub backoff_min: Duration,
    pub backoff_max: Duration,
    /// Spread retries by up to a fifth, so boxes do not retry in step.
    pub jitter: bool,
    pub http_timeout: Duration,
    /// After Watch refuses a heartbeat carrying a field it had said it
    /// takes, no such field is sent for this long.
    pub ahead_hold: Duration,
    /// How often the daemon looks for sessions whose agent process has gone.
    /// A session is ended once a look has found its process and two later
    /// looks in a row have not.
    pub process_check: Duration,
}

impl Default for Timings {
    fn default() -> Timings {
        Timings {
            tick: Duration::from_millis(500),
            batch_window: Duration::from_secs(10),
            batch_ready: 50,
            batch_max: 100,
            backoff_min: Duration::from_secs(1),
            backoff_max: Duration::from_secs(300),
            jitter: true,
            http_timeout: Duration::from_secs(15),
            ahead_hold: Duration::from_secs(3_600),
            process_check: Duration::from_secs(60),
        }
    }
}

struct Pending {
    envelope: Envelope,
    at_ms: u64,
    seen: Instant,
    /// The spool folder its file is in.
    spool: Spool,
}

impl Pending {
    /// Set the event aside as the daemon read it, and remove its file.
    fn set_aside(&self, event_id: &str) {
        let record = Record {
            event: self.envelope.clone(),
            at_ms: self.at_ms,
            workspace: None,
            process: None,
        };
        self.spool.reject(event_id, Some(&record));
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HeartbeatState {
    pub last_ok_at: Option<String>,
    pub last_attempt_at: Option<String>,
    /// A short word such as `unreachable`. Never text from the network.
    pub last_error: Option<String>,
    pub interval_s: u64,
    /// The fields the box knows and did not send, because this Watch has not
    /// said it takes them: names from [`crate::watch::AHEAD`].
    #[serde(default)]
    pub withheld: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EventsState {
    pub pending: usize,
    pub rejected: usize,
    pub sent: u64,
    pub last_sent_at: Option<String>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnvironmentState {
    pub name: String,
    pub server_alive: bool,
    pub checked_at: String,
}

/// What the daemon last knew, written to `daemon.json` for `nucleated status`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct State {
    pub pid: u32,
    pub version: String,
    pub started_at: String,
    pub updated_at: String,
    pub running: bool,
    /// `hosted` or `none`.
    pub target: String,
    pub api_url: Option<String>,
    /// `ok`, `missing`, `insecure`, `unreadable` or `rejected`.
    pub token: String,
    pub heartbeat: HeartbeatState,
    pub events: EventsState,
    pub environments: Vec<EnvironmentState>,
    pub machine: Option<MachineHealth>,
}

pub fn state_file(state_dir: &Path) -> std::path::PathBuf {
    state_dir.join("daemon.json")
}

pub fn read_state(state_dir: &Path) -> Option<State> {
    serde_json::from_str(&fs::read_to_string(state_file(state_dir)).ok()?).ok()
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|meta| meta.modified()).ok()
}

fn log(line: &str) {
    eprintln!("nucleated: {line}");
}

/// A wait before a retry, spread by up to a fifth so boxes do not retry in step.
pub(crate) fn jittered(wait: Duration, jitter: bool) -> Duration {
    if !jitter {
        return wait;
    }
    let mut byte = [0u8; 1];
    let _ = getrandom::fill(&mut byte);
    wait + wait.mul_f64(f64::from(byte[0]) / 255.0 * 0.2)
}

/// `wait` after `now`, as far as the clock can count: a wait too long for it
/// is taken as the longest Watch may ask for, and then as no wait at all.
pub(crate) fn later(now: Instant, wait: Duration) -> Instant {
    now.checked_add(wait)
        .or_else(|| now.checked_add(watch::MAX_SERVER_WAIT))
        .unwrap_or(now)
}

fn at_ms(ms: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(ms)
}

/// What a heartbeat says about one environment: whether its agent server is
/// alive and how often its supervisor has restarted it, what the reporter
/// last counted in its nucleus, whatever its agent's adapter can read about
/// the login and the version, the driver it is watched through, and where
/// its config stands. Where a thing is not known, an adapter that cannot
/// read it or a count not yet made, the heartbeat says nothing.
///
/// Nothing here asks a driver or runs git: what the driver thread and the
/// config sync last wrote down is read from two small files.
fn environment_report(
    settings: &Settings,
    environment: &Environment,
    counts: Option<&Counts>,
    synced: Option<&config_sync::Status>,
    now: SystemTime,
) -> EnvironmentReport {
    // An environment watched through a driver is not one login, so there is
    // no one version and no one login expiry to report for it.
    let adapter = match environment.driver {
        Some(_) => None,
        None => agent::by_name(&environment.agent),
    };
    let nucleus = counts.and_then(|counts| counts.nucleus(&environment.name));
    let counted_at = counts.map(|counts| at_ms(counts.counted_at_ms));
    let unsaved = nucleus
        .and_then(|nucleus| nucleus.unsaved)
        .zip(counted_at)
        .and_then(|(counted, at)| {
            UnsavedReport::new(counted.uncommitted_repos, counted.unpushed_commits, at, now)
        });
    let driver_ref = environment
        .driver
        .as_ref()
        .and_then(|_| driver::read_memory(&settings.state_dir, &environment.name))
        .filter(|memory| Some(&memory.driver) == environment.driver.as_ref().map(|d| &d.name))
        .and_then(|memory| memory.link_ref);
    EnvironmentReport::new(
        &environment.name,
        health::server_alive(environment),
        adapter.and_then(|adapter| adapter.version(environment)),
        adapter.and_then(|adapter| adapter.login_expires_at(environment.config_dir.as_deref())),
        now,
    )
    .with_restarts(health::server_restarts(environment))
    .with_unsaved(unsaved)
    .with_snapshot(
        nucleus
            .and_then(|nucleus| nucleus.last_snapshot_ms)
            .map(at_ms),
        now,
    )
    .with_agent(
        environment
            .driver
            .is_none()
            .then_some(environment.agent.as_str()),
    )
    .with_driver(
        environment
            .driver
            .as_ref()
            .map(|driver| driver.name.as_str()),
        driver_ref,
    )
    .with_config(&config_sync::report(synced, &environment.name, now))
    .with_worktrees(
        nucleus.and_then(|nucleus| nucleus.worktrees.clone()),
        worktrees::results(&settings.state_dir, &environment.name),
        settings.worktree_actions,
    )
}

/// The whole box's unsaved work, each nucleus counted once, and the time
/// since which every nucleus has had a good snapshot. Each is nothing unless
/// it is known for every environment: a total that leaves a nucleus out
/// would read as less than there is.
fn machine_totals(settings: &Settings, counts: &Counts) -> (Option<(u64, u64)>, Option<u64>) {
    let nuclei: Option<Vec<_>> = settings
        .environments
        .iter()
        .map(|environment| counts.nucleus(&environment.name))
        .collect();
    let Some(mut nuclei) = nuclei.filter(|nuclei| !nuclei.is_empty()) else {
        return (None, None);
    };
    // Environments that share a nucleus found the same entry.
    nuclei.sort_by_key(|nucleus| &nucleus.environments);
    nuclei.dedup_by_key(|nucleus| &nucleus.environments);
    let unsaved = nuclei.iter().map(|nucleus| nucleus.unsaved).try_fold(
        (0u64, 0u64),
        |(uncommitted, unpushed), counted| {
            counted.map(|counted| {
                (
                    uncommitted + counted.uncommitted_repos,
                    unpushed + counted.unpushed_commits,
                )
            })
        },
    );
    // A driver's worktrees are never snapshotted, so they neither have a
    // time nor hold back the box's.
    let snapshot = Some(&nuclei)
        .filter(|nuclei| nuclei.iter().any(|nucleus| !nucleus.driver))
        .and_then(|nuclei| {
            nuclei
                .iter()
                .filter(|nucleus| !nucleus.driver)
                .map(|nucleus| nucleus.last_snapshot_ms)
                .try_fold(u64::MAX, |oldest, at| at.map(|at| oldest.min(at)))
        });
    (unsaved, snapshot)
}

/// Everything a heartbeat says, sampled now. Each probe only asks, with a
/// time limit, and one that gets no answer leaves its field out. The
/// unsaved counts are read from the file the reporter writes: a heartbeat
/// never runs git.
///
/// `nucleated check` and `nucleated status` build theirs here too. A heartbeat
/// is the whole truth about the box, so a thinner one would tell Watch that
/// what it left out is no longer so.
pub fn heartbeat(settings: &Settings, now: SystemTime) -> Heartbeat {
    sample(settings, now).0
}

/// The heartbeat, and why anything about an environment's setup was left
/// out of it, by environment: for the daemon's log and `nucleated status`.
pub fn sample(settings: &Settings, now: SystemTime) -> (Heartbeat, Vec<(String, setup::Problem)>) {
    let counts = reporter::read_counts(settings);
    let (unsaved, snapshot) = counts
        .as_ref()
        .map_or((None, None), |counts| machine_totals(settings, counts));
    let machine = health::sample(&settings.environments, settings.ups.as_deref())
        .with_unsaved(unsaved)
        .with_snapshot(snapshot.map(at_ms), now);
    let synced = config_sync::read_status(settings);
    let usage = usage::read_readings(&settings.state_dir);
    let mut problems = Vec::new();
    let environments = settings
        .environments
        .iter()
        .map(|environment| {
            // Two small files the box recipe writes, read afresh each time.
            let setup = setup::report(&settings.setup_dir, &environment.name, now);
            problems.extend(
                setup
                    .problems
                    .iter()
                    .map(|problem| (environment.name.clone(), *problem)),
            );
            environment_report(settings, environment, counts.as_ref(), synced.as_ref(), now)
                .with_setup(setup.report)
                .with_usage(usage::report(usage.as_ref(), environment, now))
        })
        .collect();
    let beat = Heartbeat::new(machine, environments, now)
        .with_pause(pause::until(&settings.state_dir, now), now);
    (beat, problems)
}

/// Where a spool folder's records come from, and so whom they may speak for.
#[derive(Debug, Clone, Copy)]
enum Origin<'a> {
    /// The shared folder: the host's hooks, the drivers' looks, and
    /// containers started before their own folder existed.
    Shared,
    /// The daemon's own folder.
    Daemon,
    /// A container environment's own folder.
    Own(&'a Environment),
}

impl<'a> Origin<'a> {
    fn own(self) -> Option<&'a Environment> {
        match self {
            Origin::Own(environment) => Some(environment),
            Origin::Shared | Origin::Daemon => None,
        }
    }
}

/// The account the box last reported to: `account.json` in the state folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Account {
    api_url: String,
    #[serde(default)]
    machine_id: Option<String>,
    /// A one-way digest of the token, to tell one token from another when
    /// the login names no machine. Not the token, and nothing it could be
    /// recovered from.
    #[serde(default)]
    token: Option<String>,
}

impl Account {
    /// Whether events recorded while reporting as `self` may go to `now`:
    /// the same API, and the same machine, or, where the login names none,
    /// the same token.
    fn same_as(&self, now: &Account) -> bool {
        self.api_url == now.api_url
            && match (&self.machine_id, &now.machine_id) {
                (Some(before), Some(after)) => before == after,
                (None, None) => self.token.is_some() && self.token == now.token,
                _ => false,
            }
    }
}

/// The digest of a token kept in `account.json`: SHA-256 of the token
/// behind a label of this file's own, so that it matches no digest of the
/// token kept anywhere else.
fn token_digest(token: &Token) -> String {
    let mut context = ring::digest::Context::new(&ring::digest::SHA256);
    context.update(b"nucleated account.json token\0");
    context.update(token.expose().as_bytes());
    context
        .finish()
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn account_file(state_dir: &Path) -> PathBuf {
    state_dir.join("account.json")
}

pub struct Daemon {
    settings: Settings,
    settings_stamp: Option<SystemTime>,
    timings: Timings,
    spool: Spool,
    /// The daemon's own spool folder, for what it writes itself.
    own_spool: Spool,
    sessions: Store,

    token: Option<Token>,
    token_word: &'static str,
    /// The token file and `login.json` as last seen: either changing is a
    /// new login.
    token_stamp: (Option<SystemTime>, Option<SystemTime>),
    token_checked: bool,
    api_url: Option<String>,
    client: Option<Client>,
    /// Watch answered 401. Nothing is sent until the token changes or a
    /// heartbeat is accepted again.
    token_rejected: bool,

    next_heartbeat: Option<Instant>,
    heartbeat_failures: u32,
    server_interval: Option<Duration>,
    /// The environments an accepted heartbeat has named. Watch refuses an
    /// event for any other.
    named: BTreeSet<String>,
    /// The fields ahead of the contract that Watch, in its last answer to a
    /// heartbeat, said it takes, of a heartbeat and of an event. None until
    /// it says so, and none again when the token changes: nothing Watch
    /// would refuse is sent on a guess.
    taken: Taken,
    /// Watch refused a heartbeat that carried such a field. Until this time
    /// none is sent, whatever Watch says it takes.
    ahead_held_until: Option<Instant>,
    heartbeat: HeartbeatState,
    environments: Vec<EnvironmentState>,
    machine: Option<MachineHealth>,
    /// What the last heartbeat could not say about an environment's setup,
    /// and why. Each is logged when it first appears, and not at every beat.
    setup_problems: BTreeSet<(String, setup::Problem)>,

    pending: BTreeMap<String, Pending>,
    backoff: Duration,
    retry_at: Option<Instant>,
    events: EventsState,

    started_at: String,
    written: Option<String>,
    last_prune: Option<Instant>,

    /// The pause file as last seen. Pausing or resuming changes it, and the
    /// next heartbeat then goes at once.
    pause_stamp: Option<SystemTime>,
    notifier: Notifier,
    /// The name Watch knows this box by, for what the box posts itself.
    machine_name: Option<String>,

    /// Where agent processes are looked for; nothing where they cannot be.
    proc_root: Option<PathBuf>,
    last_process_check: Option<Instant>,
    /// The sessions whose agent process the last look did not find, with
    /// the process it looked for and when it first missed it.
    unseen: BTreeMap<(String, String), (Identity, SystemTime)>,
    /// The spool folders, and the environments, a record was removed for
    /// because the folder does not speak for it. Each is logged once.
    refusals: BTreeSet<(String, Option<String>)>,
}

impl Daemon {
    pub fn new(settings: Settings, timings: Timings) -> Daemon {
        watch::use_configured_proxy(settings.proxy.as_deref());
        Daemon {
            settings_stamp: modified(&settings.path),
            spool: Spool::shared(&settings.spool_dir, &settings.state_dir),
            own_spool: Spool::of_daemon(&settings.state_dir),
            sessions: Store::new(&settings.state_dir),
            pause_stamp: modified(&pause::file(&settings.state_dir)),
            notifier: Notifier::new(&settings.state_dir),
            machine_name: None,
            proc_root: process::proc_root(),
            last_process_check: None,
            unseen: BTreeMap::new(),
            refusals: BTreeSet::new(),
            heartbeat: HeartbeatState {
                interval_s: settings.heartbeat_interval.as_secs(),
                ..HeartbeatState::default()
            },
            backoff: timings.backoff_min,
            settings,
            timings,
            token: None,
            token_word: "missing",
            token_stamp: (None, None),
            token_checked: false,
            api_url: None,
            client: None,
            token_rejected: false,
            next_heartbeat: None,
            heartbeat_failures: 0,
            server_interval: None,
            named: BTreeSet::new(),
            taken: Taken::default(),
            ahead_held_until: None,
            environments: Vec::new(),
            machine: None,
            setup_problems: BTreeSet::new(),
            pending: BTreeMap::new(),
            retry_at: None,
            events: EventsState::default(),
            started_at: rfc3339(SystemTime::now()),
            written: None,
            last_prune: None,
        }
    }

    /// Look for agent processes in `proc` rather than the system's `/proc`.
    pub fn with_proc(mut self, proc: &Path) -> Daemon {
        self.proc_root = Some(proc.to_path_buf());
        self
    }

    fn hosted(&self) -> bool {
        self.settings.target(self.token.is_some()) == Target::Hosted
    }

    /// Pick up a changed config file. A file that no longer parses is ignored
    /// until it does: a typo must not stop a running daemon.
    fn reload_settings(&mut self) {
        let stamp = modified(&self.settings.path);
        if stamp == self.settings_stamp {
            return;
        }
        self.settings_stamp = stamp;
        match settings::load_from(&self.settings.path) {
            Ok(settings) => {
                log("config changed; reloaded");
                watch::use_configured_proxy(settings.proxy.as_deref());
                self.spool = Spool::shared(&settings.spool_dir, &settings.state_dir);
                self.own_spool = Spool::of_daemon(&settings.state_dir);
                self.sessions = Store::new(&settings.state_dir);
                if settings.state_dir != self.settings.state_dir {
                    self.pause_stamp = modified(&pause::file(&settings.state_dir));
                    self.notifier = Notifier::new(&settings.state_dir);
                }
                self.settings = settings;
                self.token_checked = false;
                self.next_heartbeat = None;
            }
            Err(error) => log(&format!("config ignored until it is fixed: {error:#}")),
        }
    }

    /// Pick up a new, removed or changed token: logging in needs no restart.
    fn reload_token(&mut self) {
        let stamp = (
            modified(&self.settings.token_file),
            modified(&credentials::login_file(&self.settings.token_file)),
        );
        if self.token_checked && stamp == self.token_stamp {
            return;
        }
        self.token_checked = true;
        self.token_stamp = stamp;
        let (token, word, login) = match credentials::read(&self.settings.token_file) {
            Ok(Stored::Present(credential)) => (Some(credential.token), "ok", credential.login),
            Ok(Stored::Missing) => (None, "missing", None),
            Ok(Stored::Insecure { file, mode }) => {
                log(&format!(
                    "{} is not this user's alone (mode {mode:o}); not using the token",
                    file.display()
                ));
                (None, "insecure", None)
            }
            Err(_) => (None, "unreadable", None),
        };
        self.machine_name = login.as_ref().and_then(|login| login.machine_name.clone());
        let machine_id = login.as_ref().and_then(|login| login.machine_id.clone());
        let api_url = token.as_ref().map(|_| {
            login
                .map(|login| login.api_url)
                .unwrap_or_else(|| self.settings.login_api_url(None))
        });
        self.client = api_url.as_deref().and_then(|url| {
            Client::via(
                url,
                self.timings.http_timeout,
                self.settings.proxy.as_deref(),
            )
            .ok()
        });
        if token.is_some() && self.client.is_none() {
            log("the stored API address is not usable; not sending");
        }
        if token != self.token {
            log(match &token {
                Some(_) => "signed in; reporting to Watch",
                None => "not signed in; sending nothing",
            });
        }
        let token = token.filter(|_| self.client.is_some());
        if let (Some(token), Some(url)) = (&token, &api_url) {
            self.forget_another_accounts_events(url, machine_id.as_deref(), token);
        }
        self.token = token;
        self.token_word = word;
        self.api_url = api_url;
        self.token_rejected = false;
        self.named.clear();
        self.taken = Taken::default();
        self.ahead_held_until = None;
        self.next_heartbeat = None;
        self.retry_at = None;
        self.backoff = self.timings.backoff_min;
    }

    fn interval(&self) -> Duration {
        self.settings
            .heartbeat_interval
            .max(self.server_interval.unwrap_or_default())
    }

    /// A pause set or ended on the box is told to Watch at once, not at the
    /// next beat: the person who typed it is about to pull a plug.
    fn notice_pause(&mut self) {
        let stamp = modified(&pause::file(&self.settings.state_dir));
        if stamp != self.pause_stamp {
            self.pause_stamp = stamp;
            self.next_heartbeat = None;
        }
    }

    /// Log what keeps an environment's setup out of the heartbeat, once: when
    /// it first appears, and again only if it goes away and comes back. The
    /// line is fixed words and the environment's name: no path, and nothing
    /// from the file.
    fn note_setup(&mut self, problems: Vec<(String, setup::Problem)>) {
        let problems: BTreeSet<_> = problems.into_iter().collect();
        for (environment, problem) in problems.difference(&self.setup_problems) {
            log(&format!("environment {environment}: {}", problem.says()));
        }
        self.setup_problems = problems;
    }

    /// The fields ahead of the contract that may go in a heartbeat or an
    /// event now: what Watch last said it takes, and nothing while a refusal
    /// is being sat out.
    fn taken_now(&self, now: Instant) -> Taken {
        match self.ahead_held_until {
            Some(until) if now < until => Taken::default(),
            _ => self.taken.clone(),
        }
    }

    /// Sample the machine and its agent servers and, when signed in, tell Watch.
    ///
    /// What is sampled is everything the box knows. What is sent is that,
    /// less any field ahead of the contract that Watch has not said it
    /// takes: Watch refuses a heartbeat for one field it does not name, and
    /// a box must never look dark for having more to say.
    fn beat(&mut self, now: Instant) {
        let wall = SystemTime::now();
        let stamp = rfc3339(wall);
        let (known, problems) = sample(&self.settings, wall);
        self.note_setup(problems);
        self.environments = known
            .environments
            .iter()
            .map(|report| EnvironmentState {
                name: report.env_id.clone(),
                server_alive: report.server_alive,
                checked_at: stamp.clone(),
            })
            .collect();
        self.machine = Some(known.machine.clone());
        self.heartbeat.withheld.clear();
        let mut wait = self.interval();
        if let (true, Some(client), Some(token)) = (self.hosted(), &self.client, &self.token) {
            self.heartbeat.last_attempt_at = Some(stamp.clone());
            let mut body = known.only(&self.taken_now(now));
            body.fit_worktrees(MAX_HEARTBEAT);
            let mut answer = client.heartbeat(token, &body);
            if matches!(answer, Err(ApiError::Refused { .. })) && !body.ahead().is_empty() {
                // Watch said it takes these and then refused them. Say at
                // once what every Watch takes, and leave the rest for later.
                log("Watch refused a heartbeat with a newer field in it; sending without them");
                self.ahead_held_until = Some(later(now, self.timings.ahead_hold));
                body = known.only(&Taken::default());
                answer = client.heartbeat(token, &body);
            }
            let sent = body.ahead();
            self.heartbeat.withheld = known
                .ahead()
                .difference(&sent)
                .map(|field| field.to_string())
                .collect();
            match answer {
                Ok(ack) => {
                    if self.heartbeat.last_error.is_some() || self.heartbeat.last_ok_at.is_none() {
                        log("heartbeat accepted");
                    }
                    self.server_interval = ack.heartbeat_interval_s.map(watch::server_wait);
                    // The results Watch has now heard are forgotten, and the
                    // actions it asks for are written down for the thread
                    // that runs them. Nothing runs here.
                    for report in &body.environments {
                        if let Some(results) = &report.worktree_action_results {
                            worktrees::forget(&self.settings.state_dir, &report.env_id, results);
                        }
                    }
                    worktrees::take(&self.settings, &ack.worktree_actions, wall);
                    self.heartbeat.last_ok_at = Some(stamp);
                    self.heartbeat.last_error = None;
                    self.heartbeat_failures = 0;
                    self.named = body.environments.into_iter().map(|e| e.env_id).collect();
                    // Watch is reachable and takes the token: send what is waiting.
                    self.token_rejected = false;
                    self.retry_at = None;
                    self.backoff = self.timings.backoff_min;
                    if self.settings.notify.is_some() {
                        self.notifier.heartbeat_accepted(now, wall);
                    }
                    wait = self.interval();
                    // Watch has just said it takes more than it was sent:
                    // say the rest now, not a whole interval from now.
                    self.taken = Taken::from_names(&ack.accepts);
                    let next = known.only(&self.taken_now(now)).ahead();
                    if next.difference(&sent).next().is_some() {
                        wait = Duration::ZERO;
                    }
                }
                Err(failure) => {
                    if self.heartbeat.last_error.as_deref() != Some(failure.kind()) {
                        log(&format!("heartbeat not accepted: {failure}"));
                    }
                    self.heartbeat.last_error = Some(failure.kind().to_string());
                    self.token_rejected |= failure == ApiError::Unauthorized;
                    // A refused token and a request to slow down are both
                    // answers: Watch is there. Anything else is not hearing
                    // from it.
                    let answered = matches!(
                        failure,
                        ApiError::Unauthorized | ApiError::RateLimited { .. }
                    );
                    if self.settings.notify.is_some() {
                        self.notifier.heartbeat_failed(!answered, now, wall);
                    }
                    // Try again sooner than the next beat, but ever less often.
                    let sooner =
                        Duration::from_secs(5).saturating_mul(1 << self.heartbeat_failures.min(10));
                    self.heartbeat_failures += 1;
                    wait = match failure {
                        ApiError::RateLimited { retry_after } => retry_after
                            .unwrap_or(wait)
                            .clamp(Duration::from_secs(5), watch::MAX_SERVER_WAIT),
                        ApiError::Unauthorized => wait,
                        _ => wait.min(sooner),
                    };
                }
            }
        }
        self.heartbeat.interval_s = self.interval().as_secs();
        self.next_heartbeat = Some(later(now, wait));
    }

    /// The most entries of one spool folder looked at in a pass: more than a
    /// hook ever leaves there, since it stops writing at twice `max_events`.
    fn spool_limit(&self) -> usize {
        self.settings
            .spool_max_events
            .saturating_mul(2)
            .saturating_add(1_024)
    }

    /// Every spool folder there is to read: the shared one, the daemon's
    /// own, and each configured environment's own, with where each one's
    /// records come from.
    fn spools(&self) -> Vec<(Origin<'_>, Spool)> {
        let limit = self.spool_limit();
        let own = self.settings.environments.iter().filter_map(|environment| {
            Spool::of_environment(&self.settings.state_dir, &environment.name)
                .map(|spool| (Origin::Own(environment), spool.capped(limit)))
        });
        [
            (Origin::Shared, self.spool.clone().capped(limit)),
            (Origin::Daemon, self.own_spool.clone().capped(limit)),
        ]
        .into_iter()
        .chain(own)
        .collect()
    }

    /// Whether `record` from `origin` may speak for the environment it
    /// names. An environment's own folder speaks for that environment, and
    /// the daemon's for any environment of this box. The shared one speaks
    /// for the host's environments, for the drivers', whose looks the daemon
    /// writes there, and for what a session left behind, which only the
    /// daemon's reporter says; for a container's hooks only until the
    /// container has written its own folder: from then on it is started
    /// with that folder in place of the shared one, and cannot write the
    /// shared one at all.
    fn speaks_for(&self, origin: Origin<'_>, record: &Record) -> bool {
        let env_id = record.event.env_id.as_str();
        match origin {
            Origin::Own(environment) => environment.name == env_id,
            Origin::Daemon => self.settings.environment(env_id).is_some(),
            Origin::Shared => self
                .settings
                .environment(env_id)
                .is_some_and(|environment| {
                    environment.container().is_none()
                        || environment.driver.is_some()
                        || record.event.kind == EventType::Outcome
                        || !spool::has_spoken(&self.settings.state_dir, &environment.name)
                }),
        }
    }

    /// What to say, once for each folder and environment, of a record
    /// removed because its folder does not speak for the environment it
    /// names.
    fn refusal(&self, origin: Origin<'_>, record: &Record) -> ((String, Option<String>), String) {
        let folder = match origin {
            Origin::Shared => self.settings.spool_dir.display().to_string(),
            Origin::Daemon => "the daemon's own spool".to_string(),
            Origin::Own(environment) => format!("environment {}'s own spool", environment.name),
        };
        // Only a configured environment is named: what a record says is not.
        let named = self
            .settings
            .environment(&record.event.env_id)
            .map(|environment| environment.name.clone());
        let line = match &named {
            Some(name) => {
                format!("{folder}: removed events for environment {name}: not its folder")
            }
            None => format!("{folder}: removed events for an environment not configured here"),
        };
        ((folder, named), line)
    }

    /// Apply spool files not seen before to the local session state, and keep
    /// the ones worth sending. Every folder's files are applied together, in
    /// the order their events happened.
    ///
    /// A record from an environment's own folder is that environment's or it
    /// is dropped. A hook's claim on a driver's session counts only from the
    /// folder of an environment in the driver's container, and is then kept
    /// in the daemon's own state. A session's driver reference is never
    /// taken from a record: the daemon puts it on the events of a session
    /// whose claim it counted, while that claim stands.
    fn take_in(&mut self, now: Instant) {
        let hosted = self.hosted();
        let now_ms = unix_ms(SystemTime::now());
        let spools = self.spools();
        let mut waiting: Vec<(String, usize)> = Vec::new();
        for (at, (_, spool)) in spools.iter().enumerate() {
            waiting.extend(spool.pending().into_iter().map(|id| (id, at)));
        }
        waiting.sort();
        let mut taken: Vec<(String, Spool, Record, Option<envelope::Claim>)> = Vec::new();
        let mut seen = BTreeSet::new();
        // How many files that are not records each folder has had set aside
        // this pass.
        let mut set_aside = vec![0usize; spools.len()];
        let mut refusals = Vec::new();
        for (id, at) in waiting {
            let (from, spool) = &spools[at];
            // The same event in a second folder is not a second event. An
            // id counts as seen once a record of it is read: whatever sits
            // under it in one folder never hides it in another.
            if self.pending.contains_key(&id) || seen.contains(&id) {
                continue;
            }
            let mut record = match spool.take(&id) {
                Ok(record) => {
                    seen.insert(id.clone());
                    record
                }
                Err(Unread::Gone) => continue,
                // Not a record this program wrote: kept to look at, up to
                // a few a folder each pass, and the rest removed.
                Err(Unread::NotARecord) => {
                    if set_aside[at] < spool::MAX_SET_ASIDE_PER_PASS {
                        set_aside[at] += 1;
                        spool.reject(&id, None);
                    } else {
                        spool.remove(&id);
                    }
                    continue;
                }
                // A link, a pipe, something too big: no hook writes one.
                Err(Unread::NotAFile | Unread::TooLarge) => {
                    spool.remove(&id);
                    continue;
                }
            };
            // A record for an environment its folder does not speak for, or
            // of a time no hook wrote one at, is no event.
            if !self.speaks_for(*from, &record) {
                refusals.push(self.refusal(*from, &record));
                spool.remove(&id);
                continue;
            }
            if !spool::timely(&record, now_ms, self.settings.spool_max_age) {
                spool.remove(&id);
                continue;
            }
            if let Origin::Own(environment) = from {
                spool::note_spoken(&self.settings.state_dir, &environment.name);
            }
            record.event.driver_env = None;
            record.event.driver_session = None;
            let claim = record
                .event
                .claim
                .take()
                .filter(|claim| driver::claim_counts(&self.settings, from.own(), claim));
            taken.push((id, spool.clone(), record, claim));
        }
        for (key, line) in refusals {
            if self.refusals.insert(key) {
                log(&line);
            }
        }
        for (id, spool, mut record, claim) in taken {
            let previous = self
                .sessions
                .load(&record.event.env_id, &record.event.session_id);
            let Some(applied) = sessions::apply(previous, &record) else {
                // An outcome for a session the box does not know.
                spool.remove(&id);
                continue;
            };
            if applied.changed {
                let _ = self.sessions.save(&applied.session);
                // A session in a nucleus has stopped or ended: ask the
                // reporter what it left behind. The reporter runs the git;
                // this loop only leaves the note.
                let finished = matches!(
                    record.event.kind,
                    EventType::Stop | EventType::StopFailure | EventType::SessionEnd
                );
                if finished && applied.session.workspace.is_some() {
                    reporter::ask(
                        &self.settings.state_dir,
                        &applied.session.env,
                        &applied.session.session_id,
                        SystemTime::now(),
                    );
                }
            }
            if let Some(claim) = &claim {
                driver::note_claim(
                    &self.settings.state_dir,
                    claim,
                    &record.event.env_id,
                    &record.event.session_id,
                );
            }
            if let Some((driver_env, driver_session)) = driver::standing_claim(
                &self.settings,
                &record.event.env_id,
                &record.event.session_id,
            ) {
                record.event.driver_env = Some(driver_env);
                record.event.driver_session = Some(driver_session);
            }
            if applied.forward && hosted {
                self.pending.insert(
                    id,
                    Pending {
                        envelope: record.event,
                        at_ms: record.at_ms,
                        seen: now,
                        spool,
                    },
                );
            } else {
                // With no target, or nothing new to tell Watch, the event has
                // done its work once the local state has it.
                spool.remove(&id);
            }
        }
        if !hosted && !self.pending.is_empty() {
            for (id, pending) in std::mem::take(&mut self.pending) {
                pending.spool.remove(&id);
            }
        }
    }

    /// End the sessions whose agent process has gone without a
    /// `SessionEnd`: killed, or stopped with its container. A session is
    /// ended once a look has found its process running and two later looks
    /// in a row, `process_check` apart, have not. A process never found is
    /// never found gone. The end is written to the spool as a hook writes
    /// one, so it is applied and sent like any other. A session whose hooks
    /// recorded no process is left alone. The end goes in the daemon's own
    /// spool folder, which speaks for every environment. Returns true when
    /// an end was written.
    fn end_vanished(&mut self, now: Instant) -> bool {
        let Some(proc_root) = self.proc_root.clone() else {
            return false;
        };
        if self
            .last_process_check
            .is_some_and(|last| now.saturating_duration_since(last) < self.timings.process_check)
        {
            return false;
        }
        self.last_process_check = Some(now);
        let wall = SystemTime::now();
        let live: Vec<(sessions::Session, Identity)> = self
            .settings
            .environments
            .iter()
            .flat_map(|environment| self.sessions.list(&environment.name))
            .filter(|session| session.status != Status::Ended)
            .filter_map(|session| session.process.map(|process| (session, process)))
            .collect();
        if live.is_empty() {
            self.unseen.clear();
            return false;
        }
        let wanted = live.iter().map(|(_, process)| *process).collect();
        // A look that cannot tell is no look: it neither ends a session nor
        // counts towards ending one.
        let Some(found) = process::running(&proc_root, &wanted) else {
            return false;
        };
        let mut unseen = BTreeMap::new();
        let mut gone = Vec::new();
        for (mut session, process) in live {
            let key = (session.env.clone(), session.session_id.clone());
            if found.contains(&process) {
                if !session.process_seen {
                    session.process_seen = true;
                    let _ = self.sessions.save(&session);
                }
                continue;
            }
            if !session.process_seen {
                continue;
            }
            match self.unseen.get(&key) {
                Some(&(missed, since)) if missed == process => gone.push((session, process, since)),
                _ => {
                    unseen.insert(key, (process, wall));
                }
            }
        }
        if gone.is_empty() {
            self.unseen = unseen;
            return false;
        }
        // A hook may have written while the look went on: an end of its
        // own, or a resumed agent's start. What it wrote is applied first,
        // and a session it moved is not ended.
        self.take_in(now);
        let spool = self.own_spool.clone();
        let mut wrote = false;
        for (session, process, since) in gone {
            let Some(current) = self.sessions.load(&session.env, &session.session_id) else {
                continue;
            };
            if current.last_event_id != session.last_event_id
                || current.process != session.process
                || current.status == Status::Ended
            {
                continue;
            }
            let key = (session.env.clone(), session.session_id.clone());
            // A spool nobody is emptying is not allowed to fill the disk.
            // The next look tries again.
            if spool.holds_at_least(self.settings.spool_max_events.saturating_mul(2)) {
                unseen.insert(key, (process, since));
                continue;
            }
            // When the process was first missed, and after the session's last
            // event whatever the clock says, so it is never taken for one
            // older than that.
            let at = since.max(at_ms(session.last_event_ms + 1));
            let draft = Draft {
                env_id: session.env.clone(),
                session_id: session.session_id.clone(),
                bridge_session_id: session.bridge_session_id.clone(),
                repos: session.repos.clone(),
                branch: session.branch.clone(),
                ..Draft::default()
            };
            let Some(event) = Envelope::new(EventType::SessionEnd, draft, at) else {
                continue;
            };
            let record = Record {
                event,
                at_ms: unix_ms(at),
                workspace: session.workspace.clone(),
                process: None,
            };
            if spool.write(&record).is_ok() {
                log(&format!(
                    "environment {}: a session's agent process has gone; ended it",
                    session.env
                ));
                wrote = true;
            } else {
                unseen.insert(key, (process, since));
            }
        }
        self.unseen = unseen;
        wrote
    }

    fn drop_event(&mut self, id: &str) {
        if let Some(pending) = self.pending.remove(id) {
            pending.spool.remove(id);
        }
    }

    /// Keep the spool within its limits: nothing older than `max_age`, and no
    /// more than `max_events` for any one environment, dropping its routine
    /// events before its "needs input". One environment's flood drops only
    /// its own events.
    fn enforce_limits(&mut self) {
        let now_ms = unix_ms(SystemTime::now());
        let max_age_ms = self.settings.spool_max_age.as_millis() as u64;
        let expired: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, p)| now_ms.saturating_sub(p.at_ms) > max_age_ms)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &expired {
            self.drop_event(id);
        }
        let max = self.settings.spool_max_events;
        let mut by_environment: BTreeMap<&str, Vec<(&String, &Pending)>> = BTreeMap::new();
        for (id, pending) in &self.pending {
            by_environment
                .entry(pending.envelope.env_id.as_str())
                .or_default()
                .push((id, pending));
        }
        let mut doomed: Vec<String> = Vec::new();
        for (environment, events) in by_environment {
            let over = events.len().saturating_sub(max);
            if over == 0 {
                continue;
            }
            let routine = events
                .iter()
                .filter(|(_, p)| !p.envelope.kind.needs_input());
            let urgent = events.iter().filter(|(_, p)| p.envelope.kind.needs_input());
            let dropped: Vec<String> = routine
                .chain(urgent)
                .take(over)
                .map(|(id, _)| (*id).clone())
                .collect();
            log(&format!(
                "environment {environment}: spool over its limit; dropping its {} oldest events",
                dropped.len()
            ));
            doomed.extend(dropped);
        }
        for id in &doomed {
            self.drop_event(id);
        }
    }

    /// Events recorded while the box reported to one account are never sent
    /// to another. The account the box reports to is kept in the state
    /// folder: the API, the machine Watch issued the token for, and a digest
    /// of the token. A login to another API or machine, or a new token that
    /// names no machine, drops every event still waiting, in memory and in
    /// every spool folder, whether the daemon was running at the time or
    /// not. A new token for the same machine keeps them.
    fn forget_another_accounts_events(
        &mut self,
        api_url: &str,
        machine_id: Option<&str>,
        token: &Token,
    ) {
        let account = Account {
            api_url: api_url.to_string(),
            machine_id: machine_id.map(str::to_string),
            token: Some(token_digest(token)),
        };
        let file = account_file(&self.settings.state_dir);
        let before: Option<Account> = paths::read_plain(&file, 4096)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok());
        let another = before
            .as_ref()
            .is_some_and(|before| !before.same_as(&account));
        if another {
            let mut dropped = 0usize;
            for (id, pending) in std::mem::take(&mut self.pending) {
                pending.spool.remove(&id);
                dropped += 1;
            }
            for (_, spool) in self.spools() {
                dropped += spool.clear();
            }
            log(&format!(
                "signed in for another account; {dropped} events recorded before are not sent"
            ));
        }
        if before.as_ref() != Some(&account) {
            if let Ok(text) = serde_json::to_string(&account) {
                let _ = paths::write_private(&file, text.as_bytes());
            }
        }
    }

    fn next_backoff(&mut self) -> Duration {
        let wait = self.backoff;
        self.backoff = (self.backoff * 2).min(self.timings.backoff_max);
        jittered(wait, self.timings.jitter)
    }

    /// The sessions waiting on their owner that Watch has not heard about:
    /// those with a "needs input" event still unsent, and still waiting.
    fn unheard_waits(&self) -> Vec<Waiting> {
        let mut seen = BTreeSet::new();
        self.pending
            .values()
            .map(|pending| &pending.envelope)
            .filter(|event| event.kind.needs_input())
            .filter(|event| seen.insert((&event.env_id, &event.session_id)))
            .filter_map(|event| {
                let session = self.sessions.load(&event.env_id, &event.session_id)?;
                (session.status == Status::NeedsInput).then_some(Waiting {
                    env: session.env,
                    session_id: session.session_id,
                    since_ms: session.needs_since_ms?,
                })
            })
            .collect()
    }

    /// Let the box speak for itself while Watch cannot be reached. Off
    /// unless the config gives it an address, and silent on a box that does
    /// not report to Watch: such a box has no Watch to lose.
    fn notify(&mut self, now: Instant) {
        let hosted = self.hosted();
        let target = self.settings.notify.as_ref().filter(|_| hosted);
        // No outage and nothing owed: every tick but a few, and it costs nothing.
        if target.is_some() && self.notifier.is_idle() {
            return;
        }
        let waiting = match target.is_some() && self.notifier.tells_waits() {
            true => self.unheard_waits(),
            false => Vec::new(),
        };
        let machine = target
            .and(self.machine_name.clone())
            .or_else(|| target.and_then(|_| settings::machine_name(&self.settings)))
            .unwrap_or_else(|| "This box".to_string());
        let outbound = Outbound {
            proxy: self.settings.proxy.clone(),
            avoid: self.settings.credential_files(),
        };
        self.notifier.tick(
            target.map(|target| (target, &outbound)),
            &machine,
            &waiting,
            &self.timings,
            now,
            SystemTime::now(),
        );
    }

    /// Send one batch. `Ok` means every event in it is dealt with, delivered
    /// or set aside; `Err` means stop and try again later.
    fn send(&mut self, ids: &[String], now: Instant) -> Result<(), ()> {
        let (Some(client), Some(token)) = (&self.client, &self.token) else {
            return Err(());
        };
        // As this Watch takes them: never a claim, a session's driver
        // reference only once Watch has said it takes it, and a session's
        // name only while this box sends names. One spooled before the owner
        // turned names off goes without it.
        let mut taken = self.taken_now(now);
        if !self.settings.session_names {
            taken = taken.without("session_name");
        }
        let envelopes: Vec<Envelope> = ids
            .iter()
            .filter_map(|id| self.pending.get(id).map(|p| p.envelope.as_sent(&taken)))
            .collect();
        let envelopes: Vec<&Envelope> = envelopes.iter().collect();
        match client.events(token, &envelopes) {
            Ok(ack) => {
                let refused: BTreeSet<&str> =
                    ack.rejected.iter().map(|r| r.event_id.as_str()).collect();
                // Counted here, from what was sent: the answer's own list
                // may name an event twice, or one that was never in it.
                let mut delivered = 0u64;
                for id in ids {
                    let Some(pending) = self.pending.remove(id) else {
                        continue;
                    };
                    if refused.contains(id.as_str()) {
                        pending.set_aside(id);
                    } else {
                        pending.spool.remove(id);
                        delivered += 1;
                    }
                }
                if self.events.last_error.is_some() {
                    log("events are being accepted again");
                }
                self.events.sent = self.events.sent.saturating_add(delivered);
                self.events.last_sent_at = Some(rfc3339(SystemTime::now()));
                self.events.last_error = None;
                self.backoff = self.timings.backoff_min;
                Ok(())
            }
            // Watch will not take this request however often it is sent. Find
            // the event it objects to by halving, and set that one aside.
            Err(ApiError::Refused { .. }) => {
                if let [only] = ids {
                    log("Watch refused an event; set aside");
                    if let Some(pending) = self.pending.remove(only) {
                        pending.set_aside(only);
                    }
                    return Ok(());
                }
                let (first, second) = ids.split_at(ids.len() / 2);
                self.send(first, now)?;
                self.send(second, now)
            }
            Err(failure) => {
                if self.events.last_error.as_deref() != Some(failure.kind()) {
                    log(&format!("events not sent, will retry: {failure}"));
                }
                self.events.last_error = Some(failure.kind().to_string());
                match failure {
                    ApiError::Unauthorized => self.token_rejected = true,
                    ApiError::RateLimited { retry_after } => {
                        let wait = retry_after
                            .map(|wait| wait.min(watch::MAX_SERVER_WAIT))
                            .unwrap_or_else(|| self.next_backoff());
                        self.retry_at = Some(later(now, wait));
                    }
                    _ => self.retry_at = Some(later(now, self.next_backoff())),
                }
                Err(())
            }
        }
    }

    /// Send what is waiting, if it is time: at once when anything "needs
    /// input", otherwise when a batch has gathered.
    fn flush(&mut self, now: Instant) {
        if !self.hosted() || self.token_rejected || self.retry_at.is_some_and(|at| now < at) {
            return;
        }
        loop {
            let sendable: Vec<(&String, &Pending)> = self
                .pending
                .iter()
                .filter(|(_, p)| self.named.contains(&p.envelope.env_id))
                .collect();
            let ready = sendable.iter().any(|(_, p)| p.envelope.kind.needs_input())
                || sendable.len() >= self.timings.batch_ready
                || sendable.iter().any(|(_, p)| {
                    now.saturating_duration_since(p.seen) >= self.timings.batch_window
                });
            if !ready {
                return;
            }
            let batch: Vec<String> = sendable
                .into_iter()
                .take(self.timings.batch_max)
                .map(|(id, _)| id.clone())
                .collect();
            if self.send(&batch, now).is_err() {
                return;
            }
        }
    }

    fn prune(&mut self, now: Instant) {
        if self
            .last_prune
            .is_some_and(|last| now.saturating_duration_since(last) < Duration::from_secs(600))
        {
            return;
        }
        self.last_prune = Some(now);
        let wall = SystemTime::now();
        for (_, spool) in self.spools() {
            spool.prune(self.settings.spool_max_age, wall);
        }
        let max_age_ms = self.settings.spool_max_age.as_millis() as u64;
        for env in &self.settings.environments {
            self.sessions.prune(&env.name, max_age_ms, unix_ms(wall));
        }
    }

    /// One turn of the loop.
    pub fn tick(&mut self, now: Instant) {
        self.reload_settings();
        self.reload_token();
        self.notice_pause();
        if self.next_heartbeat.is_none_or(|due| now >= due) {
            self.beat(now);
        }
        self.take_in(now);
        // After the spool is taken in, so an end a hook wrote just before its
        // agent went is the one applied.
        if self.end_vanished(now) {
            self.take_in(now);
        }
        self.enforce_limits();
        self.flush(now);
        self.notify(now);
        self.prune(now);
    }

    pub fn state(&self, running: bool) -> State {
        State {
            pid: std::process::id(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            started_at: self.started_at.clone(),
            updated_at: rfc3339(SystemTime::now()),
            running,
            target: if self.hosted() { "hosted" } else { "none" }.to_string(),
            api_url: self.api_url.clone(),
            token: if self.token_rejected {
                "rejected"
            } else {
                self.token_word
            }
            .to_string(),
            heartbeat: self.heartbeat.clone(),
            events: EventsState {
                pending: self.pending.len(),
                // Every folder's refused events are set aside in one place.
                rejected: self
                    .spool
                    .clone()
                    .capped(self.spool_limit())
                    .rejected()
                    .len(),
                ..self.events.clone()
            },
            environments: self.environments.clone(),
            machine: self.machine.clone(),
        }
    }

    /// Write `daemon.json` when anything but its timestamp has changed, and
    /// at least once a minute so a reader can tell the daemon is alive.
    pub fn write_state(&mut self, running: bool) {
        let state = self.state(running);
        let mut comparable = state.clone();
        comparable.updated_at = state.updated_at.chars().take(16).collect();
        let key = serde_json::to_string(&comparable).unwrap_or_default();
        if self.written.as_deref() == Some(&key) {
            return;
        }
        if let Ok(text) = serde_json::to_string_pretty(&state) {
            if paths::write_private(&state_file(&self.settings.state_dir), text.as_bytes()).is_ok()
            {
                self.written = Some(key);
            }
        }
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }
}

/// Move each nucleus made before owner folders to them, before anything
/// else reads its repos. One that cannot be moved now is tried again by the
/// next refresh. A nucleus a container writes is moved inside the container
/// (see [`crate::repos`]), on a thread of its own, so that a container that
/// does not answer holds up nothing.
fn move_to_owner_folders(settings: &Settings) {
    let mut contained = Vec::new();
    for environment in &settings.environments {
        if environment.driver_owns_worktrees() {
            continue;
        }
        let repos = environment.root.join(".repos");
        let workspace = match housekeeping::workspace(settings, environment) {
            Nucleus::Host(_) if !repos.is_dir() => continue,
            Nucleus::Host(workspace) => *workspace,
            // A container writes it: a link in the place of its `.repos` is
            // not followed, and is no nucleus.
            Nucleus::Contained(_) if !fs::symlink_metadata(&repos).is_ok_and(|m| m.is_dir()) => {
                continue
            }
            Nucleus::Contained(_) => {
                let first = housekeeping::one_per_nucleus(settings)
                    .iter()
                    .any(|chosen| chosen.name == environment.name);
                if first {
                    contained.push(environment.name.clone());
                }
                continue;
            }
        };
        match workspace.move_to_owner_folders() {
            Ok(moved) => {
                for line in moved.lines() {
                    log(&format!("{}: {line}", environment.name));
                }
            }
            Err(error) => log(&format!("{}: moving repos: {error:#}", environment.name)),
        }
    }
    if contained.is_empty() {
        return;
    }
    let settings = settings.clone();
    std::thread::spawn(move || {
        let Some(inside) = repos::Inside::of_this_box() else {
            return;
        };
        for name in contained {
            let Some(environment) = settings.environment(&name) else {
                continue;
            };
            let Nucleus::Contained(nucleus) = housekeeping::workspace(&settings, environment)
            else {
                continue;
            };
            match nucleus.refresh(&inside, &settings, false, true) {
                Ok(answer) if answer.why.is_some() => {
                    log(&format!("{name}: moving repos to owner folders failed"))
                }
                Ok(answer) if answer.moved > 0 => log(&format!(
                    "{name}: moved {} repos to their owner folders",
                    answer.moved
                )),
                Ok(_) => {}
                Err(condition) => log(&format!(
                    "{name}: moving repos: {}",
                    repos::could_not_know(condition)
                )),
            }
        }
    });
}

/// `nucleated run`. Returns when `stop` is set.
pub fn run(stop: Arc<AtomicBool>) -> Result<()> {
    // The daemon hands its tokens to what its config names: it reads no
    // config that someone else could have written, now or when it changes.
    settings::require_private_config();
    let settings = settings::load()?;
    paths::create_private_dir(&settings.state_dir)?;
    log(&format!(
        "started, version {}, {} environment(s)",
        env!("CARGO_PKG_VERSION"),
        settings.environments.len()
    ));
    move_to_owner_folders(&settings);
    let keeper = {
        let stop = stop.clone();
        let path = settings.path.clone();
        std::thread::spawn(move || housekeeping::run_schedule(&path, &stop))
    };
    let reporter = {
        let stop = stop.clone();
        let path = settings.path.clone();
        std::thread::spawn(move || reporter::run_schedule(&path, &stop))
    };
    // Drivers are asked, and the owner's config repository is fetched, on
    // threads of their own too: neither a driver that does not answer nor a
    // git host that does not is ever waited on by a heartbeat.
    let drivers = {
        let stop = stop.clone();
        let path = settings.path.clone();
        std::thread::spawn(move || driver::run_schedule(&path, &stop))
    };
    let config = {
        let stop = stop.clone();
        let path = settings.path.clone();
        std::thread::spawn(move || config_sync::run_schedule(&path, &stop))
    };
    // Plan usage is asked of the agent vendor on a thread of its own as well.
    let plan = {
        let stop = stop.clone();
        let path = settings.path.clone();
        std::thread::spawn(move || usage::run_schedule(&path, &stop))
    };
    // And what Watch asks the box to do with a session folder is done on a
    // thread of its own, so a slow push never holds up a heartbeat.
    let actions = {
        let stop = stop.clone();
        let path = settings.path.clone();
        std::thread::spawn(move || worktrees::run_schedule(&path, &stop))
    };
    let timings = Timings::default();
    let tick = timings.tick;
    let mut daemon = Daemon::new(settings, timings);
    while !stop.load(Ordering::SeqCst) {
        daemon.tick(Instant::now());
        daemon.write_state(true);
        std::thread::sleep(tick);
    }
    daemon.write_state(false);
    log("stopped");
    // Housekeeping may be in the middle of a fetch, and the reporter of a
    // count; each stops at its next boundary, and nothing either does is
    // left half-written.
    drop(keeper);
    drop(reporter);
    drop(drivers);
    drop(config);
    drop(plan);
    drop(actions);
    Ok(())
}
