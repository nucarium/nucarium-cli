//! Every transfer between a nucleus's repositories and their remote: a
//! fetch, and a push. Each one goes through here, for a nucleus on the host
//! and inside a container alike, so that one way of moving objects could
//! take the place of another (a relay through the host, say) without any
//! caller changing.
//!
//! Why a transfer failed is said with one fixed [`Word`], read from git's
//! complaints and never passed on: they may name the remote's address, and
//! through it a token.

use super::answer::Word;
use crate::git::{Git, Output, Remote};
use anyhow::Result;
use std::cell::RefCell;
use std::path::Path;
use std::time::{Duration, Instant};

/// How long a fetch or a push the daemon makes on its own schedule may
/// take: a remote that never answers holds up no other repository's for
/// longer.
pub const LIMIT: Duration = Duration::from_secs(5 * 60);

/// How long the transfers of one housekeeping job over one environment may
/// take in all, however many repositories it has.
pub const JOB_LIMIT: Duration = Duration::from_secs(10 * 60);

/// The time the transfers made on this thread have left, and the hosts
/// that ran out of time in it, which are not tried again in it.
struct Budget {
    until: Instant,
    given_up: Vec<String>,
}

thread_local! {
    static BUDGET: RefCell<Option<Budget>> = const { RefCell::new(None) };
}

/// While this lives, the transfers made on its thread share one time
/// ([`budget`]).
pub struct Budgeted(());

impl Drop for Budgeted {
    fn drop(&mut self) {
        BUDGET.with(|budget| *budget.borrow_mut() = None);
    }
}

/// Give the transfers made on this thread from now until the value
/// returned is dropped `total` in all. One that would start after that does
/// not start, and comes back timed out; so does one to a host that has
/// already run out of time in it.
pub fn budget(total: Duration) -> Budgeted {
    BUDGET.with(|budget| {
        *budget.borrow_mut() = Some(Budget {
            until: Instant::now() + total,
            given_up: Vec::new(),
        })
    });
    Budgeted(())
}

/// How long a transfer to `remote` may take now: `within`, or less, what is
/// left of the budget. Nothing when it is not to be tried.
fn allowance(remote: &Remote, within: Duration) -> Option<Duration> {
    BUDGET.with(|budget| {
        let budget = budget.borrow();
        let Some(budget) = budget.as_ref() else {
            return Some(within);
        };
        if host(remote).is_some_and(|host| budget.given_up.contains(&host)) {
            return None;
        }
        let left = budget.until.saturating_duration_since(Instant::now());
        (!left.is_zero()).then(|| within.min(left))
    })
}

/// Note a transfer to `remote` that ran out of time.
fn note(remote: &Remote, out: &Output) {
    if out.ok || out.stderr != crate::git::TIMED_OUT {
        return;
    }
    let Some(host) = host(remote) else {
        return;
    };
    BUDGET.with(|budget| {
        if let Some(budget) = budget.borrow_mut().as_mut() {
            budget.given_up.push(host);
        }
    });
}

fn host(remote: &Remote) -> Option<String> {
    match remote {
        Remote::Origin => None,
        Remote::At(url) => crate::git::host_of_remote(url),
    }
}

fn timed_out() -> Output {
    Output {
        ok: false,
        stdout: String::new(),
        stderr: crate::git::TIMED_OUT.to_string(),
    }
}

/// Where every branch of the remote is kept.
pub const BRANCHES: &str = "+refs/heads/*:refs/remotes/origin/*";

/// Fetch the remote of the bare repo `bare`, dropping branches deleted on
/// it, and record its default branch.
pub fn fetch(git: &Git, bare: &Path) -> Result<Result<(), Word>> {
    let fetched = fetch_all(git, bare, LIMIT)?;
    Ok(match fetched.ok {
        true => Ok(()),
        false => Err(word(&fetched.stderr)),
    })
}

/// As [`fetch`], with what git said, and stopped after `within`. A repo
/// with no remote that can be used is a failed fetch.
pub fn fetch_all(git: &Git, bare: &Path, within: Duration) -> Result<Output> {
    let remote = match git.remote(bare) {
        Ok(remote) => remote,
        Err(error) if crate::git::refusal(&error).is_some() => return Err(error),
        Err(error) => {
            return Ok(Output {
                ok: false,
                stdout: String::new(),
                stderr: format!("{error:#}"),
            })
        }
    };
    let Some(within) = allowance(&remote, within) else {
        return Ok(timed_out());
    };
    let fetched = git.try_bare_within(
        bare,
        &[
            "fetch",
            "-q",
            "--prune",
            "--no-write-fetch-head",
            remote.arg(),
            BRANCHES,
        ],
        within,
    )?;
    note(&remote, &fetched);
    if fetched.ok {
        set_head(git, bare, &remote);
    }
    Ok(fetched)
}

/// Fetch one `refspec` from the remote of the bare repo `bare`.
pub fn fetch_one(git: &Git, bare: &Path, refspec: &str) -> Result<Output> {
    let remote = git.remote(bare)?;
    let args = [
        "fetch",
        "-q",
        "--no-write-fetch-head",
        remote.arg(),
        refspec,
    ];
    let fetched = match BUDGET.with(|budget| budget.borrow().is_some()) {
        false => git.try_bare(bare, &args)?,
        true => match allowance(&remote, LIMIT) {
            Some(within) => git.try_bare_within(bare, &args, within)?,
            None => return Ok(timed_out()),
        },
    };
    note(&remote, &fetched);
    Ok(fetched)
}

/// Record the remote's default branch as `origin/HEAD`, as `git remote
/// set-head origin --auto` does, from `remote`: the remote's own answer,
/// and only a branch already fetched. Nothing changes when it gives none.
pub fn set_head(git: &Git, bare: &Path, remote: &Remote) {
    let Some(within) = allowance(remote, LIMIT) else {
        return;
    };
    let Ok(listed) = git.try_bare_within(
        bare,
        &["ls-remote", "--symref", remote.arg(), "HEAD"],
        within,
    ) else {
        return;
    };
    note(remote, &listed);
    let branch = listed.stdout.lines().find_map(|line| {
        line.strip_prefix("ref: refs/heads/")?
            .strip_suffix("\tHEAD")
    });
    let Some(branch) = branch.filter(|branch| listed.ok && !branch.is_empty()) else {
        return;
    };
    let tracked = format!("refs/remotes/origin/{branch}");
    let fetched = git
        .try_bare(bare, &["show-ref", "--verify", "-q", "--", &tracked])
        .is_ok_and(|out| out.ok);
    if fetched {
        let _ = git.try_bare(
            bare,
            &["symbolic-ref", "refs/remotes/origin/HEAD", &tracked],
        );
    }
}

/// Run `git push` with `args` in the worktree `worktree`, stopped after
/// `within` when it is given. What git said, for a caller that turns it into
/// a [`Word`] or a sentence of its own. `args` name the remote `origin`;
/// guarded on the host, the push goes to the remote kept for the repo,
/// whatever its config says.
///
/// It goes there as a remote named for this push alone, with a name no
/// one could guess: a session can add settings to the repo's config, for
/// `origin` or any name it could know, between the check and git reading
/// it, and an added push address would be pushed to as well. The push
/// still moves `origin`'s remote-tracking branches, and `-u` still makes
/// the branch track `origin`.
pub fn push(git: &Git, worktree: &Path, args: &[&str], within: Option<Duration>) -> Result<Output> {
    let remote = git.remote_of_tree(worktree)?;
    let budgeted = BUDGET.with(|budget| budget.borrow().is_some());
    let within = match (within, budgeted) {
        (within, false) => within,
        (within, true) => match allowance(&remote, within.unwrap_or(LIMIT)) {
            Some(left) => Some(left),
            None => return Ok(timed_out()),
        },
    };
    let run = |all: &[&str]| {
        let out = match within {
            Some(within) => git.try_tree_within(worktree, all, within),
            None => git.try_tree(worktree, all),
        }?;
        note(&remote, &out);
        Ok::<Output, anyhow::Error>(out)
    };
    let url = match &remote {
        Remote::Origin => None,
        Remote::At(url) => Some(url.clone()),
    };
    let Some(url) = url else {
        let all: Vec<&str> = std::iter::once("push")
            .chain(args.iter().copied())
            .collect();
        return run(&all);
    };
    let mut random = [0u8; 16];
    getrandom::fill(&mut random)?;
    let name = format!(
        "nucleated-{}",
        random
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    // Given as its push address too, which `pushInsteadOf` does not
    // rewrite: where it leads is then where a fetch of it leads, which
    // [`Git::remote_of_tree`] has checked.
    let url_setting = format!("remote.{name}.url={url}");
    let push_setting = format!("remote.{name}.pushurl={url}");
    let fetch_setting = format!("remote.{name}.fetch={BRANCHES}");
    let mut all = vec![
        "-c",
        &url_setting,
        "-c",
        &push_setting,
        "-c",
        &fetch_setting,
        "push",
    ];
    let mut upstream = false;
    let mut named = false;
    let mut refspecs = Vec::new();
    for arg in args {
        match *arg {
            "-u" | "--set-upstream" => upstream = true,
            "origin" if !named => {
                named = true;
                all.push(&name);
            }
            "--" => all.push(arg),
            _ if named => {
                refspecs.push(*arg);
                all.push(arg);
            }
            _ => all.push(arg),
        }
    }
    let pushed = run(&all)?;
    if pushed.ok && upstream {
        track(git, worktree, &refspecs)?;
    }
    Ok(pushed)
}

/// Make each branch a push of `refspecs` sent to a branch track that branch
/// of `origin`, as `git push -u origin` does.
fn track(git: &Git, worktree: &Path, refspecs: &[&str]) -> Result<()> {
    for refspec in refspecs {
        let refspec = refspec.trim_start_matches('+');
        let Some((from, to)) = refspec.split_once(':') else {
            continue;
        };
        let (Some(branch), true) = (
            from.strip_prefix("refs/heads/"),
            to.starts_with("refs/heads/"),
        ) else {
            continue;
        };
        git.tree(
            worktree,
            &["config", &format!("branch.{branch}.remote"), "origin"],
        )?;
        git.tree(worktree, &["config", &format!("branch.{branch}.merge"), to])?;
    }
    Ok(())
}

/// Why a transfer failed, from git's own words, as one fixed word.
pub fn word(stderr: &str) -> Word {
    let said = stderr.to_lowercase();
    let any = |words: &[&str]| words.iter().any(|word| said.contains(word));
    if said == "timed out" {
        Word::TimedOut
    } else if any(&[
        "connect tunnel failed, response 403",
        "received http code 403 from proxy after connect",
    ]) {
        // The environment's proxy refused to take it to GitHub: its network
        // does not reach there. A proxy that failed any other way is GitHub
        // not being reached.
        Word::NoNetwork
    } else if any(&[
        "from proxy after connect",
        "connect tunnel failed",
        "proxy connect aborted",
    ]) {
        Word::Unreachable
    } else if any(&["non-fast-forward", "[rejected]", "fetch first"]) {
        Word::Rejected
    } else if any(&[
        "authentication failed",
        "could not read username",
        "permission",
        "denied",
        "403",
    ]) {
        Word::SignIn
    } else if any(&[
        "could not resolve host",
        "unable to access",
        "connection",
        "timed out",
    ]) {
        Word::Unreachable
    } else if any(&["protected branch", "declined"]) {
        Word::Refused
    } else {
        Word::Git
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_that_ran_out_of_time_is_not_tried_again_and_nothing_starts_once_time_is_up() {
        let dead = Remote::At("https://stuck.example/octo/web.git".into());
        let same_host = Remote::At("git@STUCK.example:octo/api.git".into());
        let other = Remote::At("https://github.com/octo/web.git".into());
        // With no budget, every transfer has its own time.
        assert_eq!(allowance(&dead, LIMIT), Some(LIMIT));
        {
            let _budget = budget(JOB_LIMIT);
            assert!(allowance(&dead, LIMIT).is_some_and(|left| left <= LIMIT));
            note(&dead, &timed_out());
            assert_eq!(allowance(&dead, LIMIT), None);
            assert_eq!(allowance(&same_host, LIMIT), None);
            assert!(allowance(&other, LIMIT).is_some());
            // A failure that is not running out of time gives up nothing.
            note(
                &other,
                &Output {
                    ok: false,
                    stdout: String::new(),
                    stderr: "fatal: repository not found".into(),
                },
            );
            assert!(allowance(&other, LIMIT).is_some());
        }
        assert_eq!(allowance(&dead, LIMIT), Some(LIMIT));

        let dir = tempfile::tempdir().unwrap();
        let _budget = budget(Duration::ZERO);
        let fetched = fetch_all(&Git::Plain, &dir.path().join("web.git"), LIMIT).unwrap();
        assert!(!fetched.ok);
        assert_eq!(fetched.stderr, crate::git::TIMED_OUT);
    }

    #[test]
    fn a_proxy_that_will_not_go_to_github_is_told_apart_from_github_being_away() {
        for said in [
            "fatal: unable to access 'https://github.com/a/b.git/': CONNECT tunnel failed, response 403",
            "fatal: unable to access 'https://github.com/a/b.git/': Received HTTP code 403 from proxy after CONNECT",
        ] {
            assert_eq!(word(said), Word::NoNetwork, "{said}");
        }
        assert_eq!(
            word("fatal: unable to access 'https://github.com/a/b.git/': Could not resolve host: github.com"),
            Word::Unreachable
        );
        // A proxy that fails some other way does not say the network is
        // closed.
        for said in [
            "fatal: unable to access 'https://github.com/a/b.git/': CONNECT tunnel failed, response 502",
            "fatal: unable to access 'https://github.com/a/b.git/': Received HTTP code 503 from proxy after CONNECT",
            "fatal: unable to access 'https://github.com/a/b.git/': Proxy CONNECT aborted",
        ] {
            assert_eq!(word(said), Word::Unreachable, "{said}");
        }
        assert_eq!(word("timed out"), Word::TimedOut);
        assert_eq!(
            word(" ! [rejected] main -> main (fetch first)"),
            Word::Rejected
        );
        assert_eq!(word("remote: Permission to a/b.git denied"), Word::SignIn);
        assert_eq!(
            word("remote: error: GH006: Protected branch update failed"),
            Word::Refused
        );
        assert_eq!(word("something else"), Word::Git);
    }
}
