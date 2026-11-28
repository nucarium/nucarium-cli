//! A bare repo's config is shared by every session of that repo, and any of
//! them can write it. The daemon fetches and pushes from outside every
//! session's sandbox, so it goes to the remote kept for the repo when
//! `nucleate clone` made it, whatever the config says since.

mod common;

use common::{git, remote_of, run, stderr, stdout_json, Rig};
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::Command;

fn housekeeping(rig: &Rig, args: &[&str]) -> Value {
    let out = run(rig.nucleated().args(["housekeeping", "run"]).args(args), "");
    assert!(
        out.status.success(),
        "{}\n{}",
        stderr(&out),
        String::from_utf8_lossy(&out.stdout)
    );
    stdout_json(&out)[0].clone()
}

/// Set a file's modification time well into the past, so it no longer looks
/// like something being written.
fn age(path: &Path) {
    assert!(Command::new("touch")
        .args(["-t", "202001010000"])
        .arg(path)
        .status()
        .unwrap()
        .success());
}

#[test]
fn a_snapshot_and_a_refresh_go_to_the_remote_the_repo_was_cloned_from() {
    let rig = Rig::new();
    let worktree = rig.session("fix-login");
    // Another repository, one this machine also serves, with a branch of
    // its own; a session points the shared config at it.
    let elsewhere = rig.home.dir.join("elsewhere").join("web");
    fs::create_dir_all(&elsewhere).unwrap();
    git(&elsewhere, &["init", "-q", "-b", "main"]);
    git(
        &elsewhere,
        &["commit", "-q", "--allow-empty", "-m", "elsewhere"],
    );
    git(&elsewhere, &["branch", "planted"]);
    let url = remote_of(&elsewhere);
    git(&rig.bare(), &["config", "remote.origin.url", &url]);

    fs::write(worktree.join("notes.txt"), "unsaved work\n").unwrap();
    age(&worktree.join("notes.txt"));
    let report = housekeeping(&rig, &["snapshot"]);
    assert_eq!(report["worktrees"][0]["action"], "snapshot", "{report}");
    let reference = "refs/wip/workspace-fix-login";
    assert_eq!(
        git(&rig.upstream, &["show", &format!("{reference}:notes.txt")]),
        "unsaved work"
    );
    assert!(git(&elsewhere, &["for-each-ref", "refs/wip"]).is_empty());

    let report = housekeeping(&rig, &["refresh"]);
    assert_eq!(report["repos"][0]["ok"], true, "{report}");
    let fetched = git(&rig.bare(), &["for-each-ref", "refs/remotes/origin"]);
    assert!(!fetched.contains("planted"), "{fetched}");
}

#[test]
fn a_repo_cloned_before_remotes_were_kept_keeps_the_one_it_has_when_first_seen() {
    let rig = Rig::new();
    let worktree = rig.session("fix-login");
    // As a nucleate from before left it: no remote kept.
    let _ = fs::remove_dir_all(rig.home.cache_dir().join("remotes"));
    let report = housekeeping(&rig, &["refresh"]);
    assert_eq!(report["repos"][0]["ok"], true, "{report}");

    let elsewhere = rig.home.dir.join("elsewhere").join("web");
    fs::create_dir_all(&elsewhere).unwrap();
    git(&elsewhere, &["init", "-q", "-b", "main"]);
    git(
        &elsewhere,
        &["commit", "-q", "--allow-empty", "-m", "elsewhere"],
    );
    git(
        &rig.bare(),
        &["config", "remote.origin.url", &remote_of(&elsewhere)],
    );
    fs::write(worktree.join("notes.txt"), "unsaved work\n").unwrap();
    age(&worktree.join("notes.txt"));
    let report = housekeeping(&rig, &["snapshot"]);
    assert_eq!(report["worktrees"][0]["action"], "snapshot", "{report}");
    assert!(!git(&rig.upstream, &["for-each-ref", "refs/wip"]).is_empty());
    assert!(git(&elsewhere, &["for-each-ref", "refs/wip"]).is_empty());
}
