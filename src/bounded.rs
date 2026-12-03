//! Running another program without ever waiting on it for long.
//!
//! The daemon asks other programs things: a driver's own command line for
//! its agents, git for a commit. Each such call gets a time limit and a limit
//! on how much it may print, takes nothing on standard input, and is stopped
//! when it runs over. The limit holds whatever the program started: its
//! output is read no longer than its time, even while something it left
//! behind still holds the pipe open. A call that fails, runs over or prints too much is no
//! answer, and the caller then says nothing. Why there was none is one of
//! the fixed words of [`Failure`], for a caller that tells its owner which.
//!
//! Nothing here chooses what is run. A caller runs only the fixed commands
//! its own design names.

use std::collections::BTreeMap;
use std::io::Read;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The most of a program's complaints that is kept for the box's own log.
const MAX_STDERR: u64 = 64 * 1024;

/// What a program printed, and whether it succeeded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Captured {
    pub ok: bool,
    pub stdout: Vec<u8>,
    /// For the box's own log only. It can name paths and quote content, so it
    /// is never stored in the state folder and never sent.
    pub stderr: String,
}

/// Why a call gave no answer. A fixed word and nothing of what the program
/// said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// There was no program to run: not installed, or not this user's to run.
    Absent,
    /// It was stopped for running over its time.
    Late,
    /// It printed more than it may.
    TooMuch,
    /// It ran and exited with a failure. Only [`try_stream`] says this:
    /// [`run`] hands such a program's output back with `ok` unset.
    Failed,
    /// It ran and succeeded, and what it printed was not an answer. Only
    /// [`try_stream`] says this.
    NoAnswer,
}

/// The children started here that have not been waited for yet, by id, each
/// with whether it leads a process group of its own. An id leaves this list
/// before its child is waited for, so an id in it always names this
/// program's child and never a process that came after it.
static LIVE: Mutex<BTreeMap<u32, bool>> = Mutex::new(BTreeMap::new());
/// Set by [`stop_all`]: from then on nothing more is started.
static STOPPED: AtomicBool = AtomicBool::new(false);

fn live() -> std::sync::MutexGuard<'static, BTreeMap<u32, bool>> {
    LIVE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Set by [`ask_at_the_terminal`].
static MAY_ASK: AtomicBool = AtomicBool::new(false);

/// Let a program started here ask at the terminal, when this one was
/// started at one, in its foreground, to be answered there: for a command
/// someone types, never for the daemon.
pub fn ask_at_the_terminal() {
    MAY_ASK.store(true, Ordering::SeqCst);
}

/// True when a program started here may ask at the terminal: this one
/// lets it, and reads its input from a terminal in whose foreground it
/// runs, where someone is to answer.
fn at_a_terminal() -> bool {
    if !MAY_ASK.load(Ordering::SeqCst) {
        return false;
    }
    #[cfg(unix)]
    // SAFETY: neither call takes a pointer.
    unsafe {
        libc::isatty(0) == 1 && libc::tcgetpgrp(0) == libc::getpgrp()
    }
    #[cfg(not(unix))]
    false
}

/// Start a program with nothing on standard input and its output on a pipe.
/// It gets a process group of its own, so that stopping it stops what it
/// started too; but not where it may ask at the terminal
/// ([`ask_at_the_terminal`]): a group of its own would be in the
/// background, and anything it started that asked there, as ssh asks about
/// a host it has not seen or for a key's passphrase, would be stopped,
/// unanswered.
fn spawn(command: &mut Command, stderr: Stdio) -> Result<Child, Failure> {
    let leads = !at_a_terminal();
    #[cfg(unix)]
    if leads {
        std::os::unix::process::CommandExt::process_group(command, 0);
    }
    let mut started = live();
    // A process whose time is up starts nothing more, even in the moment
    // before it leaves.
    if STOPPED.load(Ordering::SeqCst) {
        return Err(Failure::Absent);
    }
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(stderr)
        .spawn()
        .map_err(|_| Failure::Absent)?;
    started.insert(child.id(), leads);
    Ok(child)
}

/// Kill a child, and its process group when it leads one, by its id.
fn kill_group(id: u32, leads: bool) {
    #[cfg(unix)]
    // SAFETY: `kill` takes no pointers. Only called with the id of a child
    // that has not been reaped, so it names that child, or its own process
    // group, and no one else's.
    unsafe {
        let id = id as libc::pid_t;
        libc::kill(if leads { -id } else { id }, libc::SIGKILL);
    }
}

/// Stop a child and everything in its process group, if it is still on the
/// list of live ones. One that is not has been reaped, and its id may be
/// another process's by now: nothing is sent to it. The list is held from
/// the look to the signal, so the child is not reaped in between.
fn stop(child: &mut Child) {
    let started = live();
    let Some(leads) = started.get(&child.id()).copied() else {
        return;
    };
    kill_group(child.id(), leads);
    let _ = child.kill();
}

/// Wait for a child that has exited or been stopped, taking it off the list
/// of live ones first.
fn wait(child: &mut Child) -> std::io::Result<ExitStatus> {
    live().remove(&child.id());
    child.wait()
}

/// Stop every program started here that is still running, and everything in
/// its process group, at once, and start none from then on. For a process
/// that has to end within a time of its own whatever it is in the middle of:
/// `nucleated look` calls this when its time is up, before it leaves.
pub fn stop_all() {
    let started = live();
    STOPPED.store(true, Ordering::SeqCst);
    for (id, leads) in started.iter() {
        kill_group(*id, *leads);
    }
}

/// Whether [`stop_all`] has stopped everything. What a program said, or how
/// it ended, may from then on be only what stopping it did.
pub fn stopped() -> bool {
    // Held, so that a stop under way is over before this answers.
    let _started = live();
    STOPPED.load(Ordering::SeqCst)
}

/// A child's pipe, read with one eye on the clock. A read waits for bytes
/// only until the deadline, and from then on the pipe reads as ended.
///
/// The end of a pipe comes when every program that holds it has let go, and
/// that is not only the child: anything it started inherits the pipe, and
/// one that has left the child's process group is not stopped with it. So
/// the limit is kept here, by the reader, and not by waiting for an end
/// that stopping the child was supposed to bring.
struct Timed<R> {
    pipe: R,
    deadline: Instant,
    late: Arc<AtomicBool>,
}

impl<R> Timed<R> {
    fn new(pipe: R, deadline: Instant, late: &Arc<AtomicBool>) -> Timed<R> {
        Timed {
            pipe,
            deadline,
            late: late.clone(),
        }
    }
}

#[cfg(unix)]
impl<R: Read + std::os::fd::AsRawFd> Read for Timed<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        loop {
            let left = self.deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || self.late.load(Ordering::SeqCst) {
                self.late.store(true, Ordering::SeqCst);
                return Ok(0);
            }
            let mut waited = libc::pollfd {
                fd: self.pipe.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let wait = left.as_millis().clamp(1, 60_000) as libc::c_int;
            // SAFETY: `poll` is given one descriptor, which `self.pipe`
            // keeps open for as long as this call lasts.
            let ready = unsafe { libc::poll(&mut waited, 1, wait) };
            // Bytes, an end or an error: the read itself says which.
            if ready > 0 {
                return self.pipe.read(buffer);
            }
            let interrupted =
                std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted;
            if ready < 0 && !interrupted {
                return self.pipe.read(buffer);
            }
        }
    }
}

#[cfg(not(unix))]
impl<R: Read> Read for Timed<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let _ = (self.deadline, &self.late);
        self.pipe.read(buffer)
    }
}

/// Once a child's output has been read to its end, or for as long as its
/// time allowed: wait for it to exit, at most until `deadline`. A child that
/// ran over is stopped, and is late.
fn reap(child: &mut Child, late: &AtomicBool, deadline: Instant) -> Result<ExitStatus, Failure> {
    let late = late.load(Ordering::SeqCst);
    loop {
        match exited(child) {
            Ok(Some(status)) if !late => return Ok(status),
            // Gone already, and reaped: its id is no longer this program's.
            Ok(Some(_)) => return Err(Failure::Late),
            Ok(None) if !late && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => {
                stop(child);
                let _ = wait(child);
                return Err(Failure::Late);
            }
        }
    }
}

/// Whether a child has exited, reaping it if it has. The list of live
/// children is held meanwhile, so a reaped id is off it before anyone else
/// can read it.
fn exited(child: &mut Child) -> std::io::Result<Option<ExitStatus>> {
    let mut started = live();
    let status = child.try_wait();
    if !matches!(status, Ok(None)) {
        started.remove(&child.id());
    }
    status
}

/// Read a pipe up to `max` bytes into `keep`. True when there was more than
/// `max`: the rest is then left unread, and the caller stops the program, so
/// an answer that never ends costs no more than `max` bytes and no time.
fn take_up_to(pipe: impl Read, max: u64, keep: impl FnOnce(&mut dyn Read)) -> bool {
    let mut limited = pipe.take(max);
    keep(&mut limited);
    // What `keep` did not take of the first `max` bytes is read past, unkept.
    let _ = std::io::copy(&mut limited, &mut std::io::sink());
    let mut rest = limited.into_inner();
    let mut one = [0u8; 1];
    loop {
        match rest.read(&mut one) {
            Ok(0) => return false,
            Ok(_) => return true,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
}

/// Read a pipe up to `max` bytes into `keep`, then past whatever is left.
/// True when there was more than `max`.
fn drain(pipe: impl Read, max: u64, keep: impl FnOnce(&mut dyn Read)) -> bool {
    let mut limited = pipe.take(max);
    keep(&mut limited);
    // Whatever was not taken is read past, unkept, so the program is never
    // left blocked on a full pipe.
    let _ = std::io::copy(&mut limited, &mut std::io::sink());
    std::io::copy(&mut limited.into_inner(), &mut std::io::sink()).is_ok_and(|more| more > 0)
}

/// Run a program and hand what it prints to `parse` as a stream, so a large
/// answer is read as it is parsed and never held whole. `parse` sees at most
/// `max` bytes. The program's complaints go nowhere.
///
/// Nothing comes back unless the program was there, finished in time, exited
/// 0, printed no more than `max` and `parse` made something of it.
pub fn stream<T>(
    command: &mut Command,
    timeout: Duration,
    max: u64,
    parse: impl FnOnce(&mut dyn Read) -> Option<T>,
) -> Option<T> {
    try_stream(command, timeout, max, parse).ok()
}

/// As [`stream`], saying why when nothing comes back. The first of these
/// that holds is the word: not there, too much, late, failed, no answer.
pub fn try_stream<T>(
    command: &mut Command,
    timeout: Duration,
    max: u64,
    parse: impl FnOnce(&mut dyn Read) -> Option<T>,
) -> Result<T, Failure> {
    streamed(command, timeout, max, parse, None)
}

/// What to do about a program given up on that runs something stopping it
/// cannot reach: end that first, then give the program this long to leave by
/// itself.
pub struct Ending {
    pub end: Box<dyn FnOnce() + Send>,
    pub grace: Duration,
}

/// As [`try_stream`], for a program that runs something outside its own
/// process group, such as `podman exec`, whose command runs under the
/// container engine and not under it. When the program is given up on, late
/// or for printing too much, the caller is told at once, and then, on a
/// thread of its own, `ending.end` ends what stopping the program cannot,
/// and the program is given `ending.grace` to leave by itself, as `podman
/// exec` does once its command has ended, before it is stopped.
pub fn try_stream_ending<T>(
    command: &mut Command,
    timeout: Duration,
    max: u64,
    parse: impl FnOnce(&mut dyn Read) -> Option<T>,
    ending: Ending,
) -> Result<T, Failure> {
    streamed(command, timeout, max, parse, Some(ending))
}

fn streamed<T>(
    command: &mut Command,
    timeout: Duration,
    max: u64,
    parse: impl FnOnce(&mut dyn Read) -> Option<T>,
    ending: Option<Ending>,
) -> Result<T, Failure> {
    let deadline = Instant::now() + timeout;
    let mut child = spawn(command, Stdio::null())?;
    let late = Arc::new(AtomicBool::new(false));
    let mut parsed = None;
    let over = child.stdout.take().is_none_or(|out| {
        take_up_to(Timed::new(out, deadline, &late), max, |limited| {
            parsed = parse(limited)
        })
    });
    if over {
        give_up(child, ending);
        return Err(Failure::TooMuch);
    }
    let status = match ending {
        None => reap(&mut child, &late, deadline)?,
        Some(ending) => match finished(&mut child, &late, deadline) {
            Some(status) => status,
            None => {
                give_up(child, Some(ending));
                return Err(Failure::Late);
            }
        },
    };
    if !status.success() {
        return Err(Failure::Failed);
    }
    parsed.ok_or(Failure::NoAnswer)
}

/// Wait for a child until the deadline. Nothing when it ran over, or its
/// output did: the child is then still to be stopped.
fn finished(child: &mut Child, late: &AtomicBool, deadline: Instant) -> Option<ExitStatus> {
    let late = late.load(Ordering::SeqCst);
    loop {
        match exited(child) {
            Ok(Some(status)) if !late => return Some(status),
            Ok(None) if !late && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => return None,
        }
    }
}

/// Stop a child given up on. With an ending, that comes first, and the
/// child has its grace to leave by itself, on a thread of its own.
fn give_up(mut child: Child, ending: Option<Ending>) {
    let Some(ending) = ending else {
        stop(&mut child);
        let _ = wait(&mut child);
        return;
    };
    std::thread::spawn(move || {
        (ending.end)();
        let until = Instant::now() + ending.grace;
        let running = |child: &mut Child| matches!(exited(child), Ok(None));
        while running(&mut child) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        // A child that has been reaped is not stopped: its id may be
        // another's by now.
        if running(&mut child) {
            stop(&mut child);
        }
        let _ = wait(&mut child);
    });
}

/// Run a program and keep what it printed, at most `max` bytes of it.
/// Nothing comes back when the program was not there, ran over its time or
/// printed more than `max`. A program that ran and failed does come back,
/// with `ok` unset, so the caller can tell "refused" from "not there".
pub fn output(command: &mut Command, timeout: Duration, max: u64) -> Option<Captured> {
    run(command, timeout, max).ok()
}

/// As [`output`], saying why when nothing comes back: the program was not
/// there, ran over its time, or printed too much.
pub fn run(command: &mut Command, timeout: Duration, max: u64) -> Result<Captured, Failure> {
    let deadline = Instant::now() + timeout;
    let mut child = spawn(command, Stdio::piped())?;
    let late = Arc::new(AtomicBool::new(false));
    // The two pipes are read side by side: a program that fills one while
    // this side waits on the other would never finish.
    let complaints = child.stderr.take().map(|err| {
        let err = Timed::new(err, deadline, &late);
        std::thread::spawn(move || {
            let mut text = Vec::new();
            drain(err, MAX_STDERR, |limited| {
                let _ = limited.read_to_end(&mut text);
            });
            String::from_utf8_lossy(&text).trim().to_string()
        })
    });
    let mut stdout = Vec::new();
    let over = child.stdout.take().is_none_or(|out| {
        take_up_to(Timed::new(out, deadline, &late), max, |limited| {
            let _ = limited.read_to_end(&mut stdout);
        })
    });
    if over {
        stop(&mut child);
    }
    let stderr = complaints
        .and_then(|thread| thread.join().ok())
        .unwrap_or_default();
    if over {
        let _ = wait(&mut child);
        return Err(Failure::TooMuch);
    }
    let status = reap(&mut child, &late, deadline)?;
    Ok(Captured {
        ok: status.success(),
        stdout,
        stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    fn text(stream: &mut dyn Read) -> Option<String> {
        let mut text = String::new();
        stream.read_to_string(&mut text).ok()?;
        Some(text)
    }

    #[test]
    fn a_program_that_answers_in_time_is_heard() {
        let limit = Duration::from_secs(5);
        assert_eq!(
            stream(&mut sh("echo state"), limit, 4096, text).as_deref(),
            Some("state\n")
        );
        let captured = output(&mut sh("echo out; echo why >&2"), limit, 4096).unwrap();
        assert!(captured.ok);
        assert_eq!(captured.stdout, b"out\n");
        assert_eq!(captured.stderr, "why");
    }

    #[test]
    fn a_program_that_fails_or_is_not_there_is_no_answer() {
        let limit = Duration::from_secs(5);
        assert_eq!(
            stream(&mut sh("echo state; exit 3"), limit, 4096, text),
            None
        );
        assert_eq!(
            stream(
                &mut Command::new("no-such-driver-command"),
                limit,
                4096,
                text
            ),
            None
        );
        assert_eq!(
            output(&mut Command::new("no-such-driver-command"), limit, 4096),
            None
        );
        // One that ran and refused is told apart from one that was not there.
        let refused = output(&mut sh("echo no >&2; exit 1"), limit, 4096).unwrap();
        assert!(!refused.ok);
        assert_eq!(refused.stderr, "no");
    }

    #[test]
    fn a_program_that_hangs_is_stopped_and_is_no_answer() {
        let started = Instant::now();
        let limit = Duration::from_millis(200);
        assert_eq!(
            stream(&mut sh("echo state; sleep 30"), limit, 4096, text),
            None
        );
        assert_eq!(output(&mut sh("sleep 30"), limit, 4096), None);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    /// Not a test of anything: the program the test below leaves behind.
    /// Started with a file named, it moves to a session of its own, out of
    /// the group it was started in, says so in the file, and keeps the pipes
    /// it was given open.
    #[test]
    fn stand_in_for_something_a_program_left_behind() {
        let Some(ready) = std::env::var_os("NUCLEATE_TEST_LEFT_BEHIND") else {
            return;
        };
        let ready = std::path::PathBuf::from(ready);
        // SAFETY: `setsid` takes no pointers.
        let moved = unsafe { libc::setsid() };
        assert!(moved > 0, "could not leave the group");
        let fresh = ready.with_extension("new");
        std::fs::write(&fresh, std::process::id().to_string()).unwrap();
        std::fs::rename(&fresh, &ready).unwrap();
        std::thread::sleep(Duration::from_secs(30));
    }

    /// A program that answers, leaves something behind outside its own
    /// process group with its pipes still open, and exits 0.
    fn leaving_something_behind(ready: &std::path::Path) -> Command {
        let mut command = sh("NUCLEATE_TEST_LEFT_BEHIND=\"$READY\" \"$SELF\" --exact \
             bounded::tests::stand_in_for_something_a_program_left_behind &\n\
             while [ ! -s \"$READY\" ]; do :; done\necho state");
        command
            .env("READY", ready)
            .env("SELF", std::env::current_exe().unwrap());
        command
    }

    #[test]
    fn the_time_limit_holds_while_something_outside_the_programs_group_keeps_its_pipe_open() {
        let dir = tempfile::tempdir().unwrap();
        let limit = Duration::from_millis(1500);
        let mut left_behind = Vec::new();
        let started = Instant::now();
        for (name, streamed) in [("streamed", true), ("captured", false)] {
            let ready = dir.path().join(name);
            let mut command = leaving_something_behind(&ready);
            if streamed {
                assert_eq!(
                    try_stream(&mut command, limit, 4096, text),
                    Err(Failure::Late)
                );
            } else {
                assert_eq!(run(&mut command, limit, 4096), Err(Failure::Late));
            }
            // It was there, outside the group, for the whole of the wait.
            let pid: libc::pid_t = std::fs::read_to_string(&ready)
                .expect("the program left nothing behind")
                .parse()
                .unwrap();
            left_behind.push(pid);
        }
        let took = started.elapsed();
        for pid in left_behind {
            // SAFETY: `kill` takes no pointers; the id is the stand-in's.
            assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0, "it had gone");
        }
        assert!(took < Duration::from_secs(15), "waited {took:?}");
    }

    #[test]
    fn a_program_that_prints_more_than_its_limit_is_no_answer() {
        let limit = Duration::from_secs(10);
        let flood = "head -c 300000 /dev/zero";
        assert_eq!(stream(&mut sh(flood), limit, 1024, text), None);
        assert_eq!(output(&mut sh(flood), limit, 1024), None);
        // Up to the limit is an answer.
        let whole = output(&mut sh("head -c 1024 /dev/zero"), limit, 1024).unwrap();
        assert_eq!(whole.stdout.len(), 1024);
    }

    #[test]
    fn why_there_was_no_answer_is_one_fixed_word() {
        let limit = Duration::from_secs(5);
        let nothing = |_: &mut dyn Read| None::<String>;
        let mut missing = Command::new("no-such-driver-command");
        assert_eq!(run(&mut missing, limit, 4096), Err(Failure::Absent));
        assert_eq!(
            try_stream(&mut missing, limit, 4096, text),
            Err(Failure::Absent)
        );
        // A program that ran and failed is heard by `run`, and is a failure
        // to `try_stream`, whatever it printed.
        assert!(!run(&mut sh("echo no >&2; exit 1"), limit, 4096).unwrap().ok);
        assert_eq!(
            try_stream(&mut sh("echo state; exit 3"), limit, 4096, text),
            Err(Failure::Failed)
        );
        let short = Duration::from_millis(200);
        assert_eq!(run(&mut sh("sleep 30"), short, 4096), Err(Failure::Late));
        assert_eq!(
            try_stream(&mut sh("echo state; sleep 30"), short, 4096, text),
            Err(Failure::Late)
        );
        let flood = "head -c 300000 /dev/zero";
        assert_eq!(run(&mut sh(flood), limit, 1024), Err(Failure::TooMuch));
        assert_eq!(
            try_stream(&mut sh(flood), limit, 1024, text),
            Err(Failure::TooMuch)
        );
        assert_eq!(
            try_stream(&mut sh("echo words"), limit, 4096, nothing),
            Err(Failure::NoAnswer)
        );
        assert_eq!(
            try_stream(&mut sh("echo state"), limit, 4096, text).as_deref(),
            Ok("state\n")
        );
    }

    #[test]
    fn an_answer_that_never_ends_is_cut_at_its_limit_at_once() {
        let started = Instant::now();
        let limit = Duration::from_secs(20);
        assert_eq!(
            try_stream(&mut sh("yes state"), limit, 4096, text),
            Err(Failure::TooMuch)
        );
        assert_eq!(
            run(&mut sh("yes state"), limit, 4096),
            Err(Failure::TooMuch)
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    /// The test below, in a process of its own: stopping everything stops
    /// every child of the process, and other tests run their own beside it.
    #[test]
    fn stand_in_for_a_process_whose_time_is_up() {
        let Some(dir) = std::env::var_os("NUCLEATE_TEST_STOP_ALL") else {
            return;
        };
        let pid_file = std::path::PathBuf::from(dir).join("pid");
        let mut command = sh("echo $$ > \"$PID_FILE\"; exec sleep 30");
        command.env("PID_FILE", &pid_file);
        let started = Instant::now();
        let waiting = std::thread::spawn(move || run(&mut command, Duration::from_secs(20), 4096));
        while std::fs::read_to_string(&pid_file).map_or(true, |pid| pid.trim().is_empty()) {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "it never started"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        stop_all();
        let heard = waiting.join().unwrap().unwrap();
        assert!(!heard.ok);
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(live().is_empty());
        // And nothing more is started afterwards.
        assert_eq!(
            run(&mut sh("echo late"), Duration::from_secs(5), 4096),
            Err(Failure::Absent)
        );
    }

    #[test]
    fn everything_still_running_is_stopped_at_once_when_asked() {
        let dir = tempfile::tempdir().unwrap();
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "bounded::tests::stand_in_for_a_process_whose_time_is_up",
            ])
            .env("NUCLEATE_TEST_STOP_ALL", dir.path())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        let pid: libc::pid_t = std::fs::read_to_string(dir.path().join("pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // SAFETY: `kill` takes no pointers; signal 0 only asks.
        assert_ne!(unsafe { libc::kill(pid, 0) }, 0, "it is still running");
    }

    #[test]
    fn a_child_off_the_live_list_is_never_signalled() {
        // A child whose id has left the list, as it does once it is reaped:
        // its id may be another process's by now, so stopping it sends
        // nothing.
        let mut child = spawn(&mut sh("exec sleep 30"), Stdio::null()).unwrap();
        live().remove(&child.id());
        stop(&mut child);
        std::thread::sleep(Duration::from_millis(200));
        assert!(matches!(child.try_wait(), Ok(None)), "it was signalled");
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn nothing_is_given_on_standard_input() {
        let limit = Duration::from_secs(5);
        assert_eq!(
            stream(&mut sh("cat; echo done"), limit, 4096, text).as_deref(),
            Some("done\n")
        );
    }

    /// Wait a little for `file` to be there.
    fn appears(file: &std::path::Path) -> bool {
        let started = Instant::now();
        while !file.exists() {
            if started.elapsed() > Duration::from_secs(5) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }

    #[test]
    fn a_program_given_up_on_has_what_it_runs_ended_first_and_may_then_leave_by_itself() {
        let dir = tempfile::tempdir().unwrap();
        let (ended, left) = (dir.path().join("ended"), dir.path().join("left"));
        // A client that waits on something outside its own group, and leaves
        // once that has ended, as `podman exec` does.
        let mut client = sh(&format!(
            "while [ ! -f '{ended}' ]; do sleep 0.05; done; touch '{left}'",
            ended = ended.display(),
            left = left.display()
        ));
        let mark = ended.clone();
        let ending = Ending {
            end: Box::new(move || std::fs::write(mark, "").unwrap()),
            grace: Duration::from_secs(3),
        };
        let started = Instant::now();
        let heard = try_stream_ending(&mut client, Duration::from_millis(200), 64, text, ending);
        assert_eq!(heard, Err(Failure::Late));
        // The caller is told at once; the ending comes after.
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(
            appears(&left),
            "the client was stopped before it could leave"
        );
    }

    #[test]
    fn a_program_that_does_not_leave_once_its_ending_is_done_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let pid = dir.path().join("pid");
        let mut client = sh(&format!(
            "trap '' TERM; echo $$ > '{}'; exec sleep 60",
            pid.display()
        ));
        let ending = Ending {
            end: Box::new(|| {}),
            grace: Duration::from_millis(300),
        };
        let heard = try_stream_ending(&mut client, Duration::from_millis(200), 64, text, ending);
        assert_eq!(heard, Err(Failure::Late));
        assert!(appears(&pid));
        let pid = std::fs::read_to_string(&pid).unwrap();
        let started = Instant::now();
        let alive = || {
            Command::new("sh")
                .args(["-c", &format!("kill -0 {} 2>/dev/null", pid.trim())])
                .status()
                .unwrap()
                .success()
        };
        while alive() {
            assert!(started.elapsed() < Duration::from_secs(5), "still running");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
