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
use std::path::Path;
use std::time::Duration;

/// How long a fetch or a push the daemon makes on its own schedule may
/// take: a remote that never answers holds up no other repository's for
/// longer.
pub const LIMIT: Duration = Duration::from_secs(5 * 60);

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
    if fetched.ok {
        set_head(git, bare, &remote);
    }
    Ok(fetched)
}

/// Fetch one `refspec` from the remote of the bare repo `bare`.
pub fn fetch_one(git: &Git, bare: &Path, refspec: &str) -> Result<Output> {
    let remote = git.remote(bare)?;
    git.try_bare(
        bare,
        &[
            "fetch",
            "-q",
            "--no-write-fetch-head",
            remote.arg(),
            refspec,
        ],
    )
}

/// Record the remote's default branch as `origin/HEAD`, as `git remote
/// set-head origin --auto` does, from `remote`: the remote's own answer,
/// and only a branch already fetched. Nothing changes when it gives none.
pub fn set_head(git: &Git, bare: &Path, remote: &Remote) {
    let Ok(listed) = git.try_bare_within(
        bare,
        &["ls-remote", "--symref", remote.arg(), "HEAD"],
        LIMIT,
    ) else {
        return;
    };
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
pub fn push(git: &Git, worktree: &Path, args: &[&str], within: Option<Duration>) -> Result<Output> {
    let pushurl = match git.remote_of_tree(worktree)? {
        Remote::Origin => None,
        Remote::At(url) => Some(format!("remote.origin.pushurl={url}")),
    };
    let mut all = Vec::new();
    if let Some(pushurl) = &pushurl {
        all.extend(["-c", pushurl.as_str()]);
    }
    all.push("push");
    all.extend_from_slice(args);
    match within {
        Some(within) => git.try_tree_within(worktree, &all, within),
        None => git.try_tree(worktree, &all),
    }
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
