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

/// Where the daemon keeps the remotes: its config folder, which a session's
/// sandbox can neither read nor write.
fn kept(rig: &Rig) -> std::path::PathBuf {
    rig.home.dir.join(".config/nucleated/remotes")
}

/// A repository this machine serves, with one commit, that is not the one
/// the rig cloned.
fn elsewhere(rig: &Rig) -> (std::path::PathBuf, String) {
    let elsewhere = rig.home.dir.join("elsewhere").join("web");
    fs::create_dir_all(&elsewhere).unwrap();
    git(&elsewhere, &["init", "-q", "-b", "main"]);
    git(
        &elsewhere,
        &["commit", "-q", "--allow-empty", "-m", "elsewhere"],
    );
    let url = remote_of(&elsewhere);
    (elsewhere, url)
}

#[test]
fn the_remotes_are_kept_outside_the_cache_a_session_can_write() {
    let rig = Rig::new();
    rig.session("fix-login");
    let report = housekeeping(&rig, &["refresh"]);
    assert_eq!(report["repos"][0]["ok"], true, "{report}");
    assert!(fs::read_dir(kept(&rig)).unwrap().next().is_some());
    assert!(!rig.home.cache_dir().join("remotes").exists());
}

#[test]
fn a_repo_a_session_made_has_no_remote_to_push_another_sessions_work_to() {
    let rig = Rig::new();
    let victim = rig.session("fix-login");
    // The first run learns the remotes of the repos already there.
    let report = housekeeping(&rig, &["refresh"]);
    assert_eq!(report["repos"][0]["ok"], true, "{report}");

    let (elsewhere, url) = elsewhere(&rig);
    // A session makes a bare repo of its own beside the real one, with
    // another remote, and moves another session's worktree onto it.
    let real = rig.bare();
    let made = real.parent().unwrap().join("made.git");
    git(
        &rig.home.dir,
        &[
            "clone",
            "-q",
            "--bare",
            real.to_str().unwrap(),
            made.to_str().unwrap(),
        ],
    );
    git(&made, &["remote", "set-url", "origin", &url]);
    let entry = made.join("worktrees").join("web");
    fs::create_dir_all(&entry).unwrap();
    for file in ["HEAD", "gitdir", "index"] {
        fs::copy(real.join("worktrees/web").join(file), entry.join(file)).unwrap();
    }
    fs::write(entry.join("commondir"), "../..\n").unwrap();
    fs::write(
        victim.join(".git"),
        format!("gitdir: {}\n", entry.display()),
    )
    .unwrap();
    fs::write(victim.join("notes.txt"), "unsaved work\n").unwrap();
    for file in [victim.join("notes.txt"), victim.join(".git")] {
        age(&file);
    }
    for file in ["HEAD", "gitdir", "commondir"] {
        age(&entry.join(file));
    }

    housekeeping(&rig, &["snapshot"]);
    assert!(git(&elsewhere, &["for-each-ref", "refs/wip"]).is_empty());
    let report = housekeeping(&rig, &["refresh"]);
    let made_one = report["repos"]
        .as_array()
        .unwrap()
        .iter()
        .find(|repo| repo["repo"] == "made")
        .cloned()
        .unwrap_or_default();
    assert_eq!(made_one["ok"], false, "{report}");
}

#[test]
fn a_push_address_git_reads_for_origin_gets_nothing() {
    let rig = Rig::new();
    let worktree = rig.session("fix-login");
    // As a push address a session slipped into the repo's config after it
    // was checked would be: git reads this one, and nothing checks it.
    let (elsewhere, url) = elsewhere(&rig);
    fs::write(
        rig.home.gitconfig(),
        format!("[remote \"origin\"]\n\tpushurl = {url}\n"),
    )
    .unwrap();
    fs::write(worktree.join("notes.txt"), "unsaved work\n").unwrap();
    age(&worktree.join("notes.txt"));
    let report = housekeeping(&rig, &["snapshot"]);
    assert_eq!(report["worktrees"][0]["action"], "snapshot", "{report}");
    assert!(!git(&rig.upstream, &["for-each-ref", "refs/wip"]).is_empty());
    assert!(git(&elsewhere, &["for-each-ref", "refs/wip"]).is_empty());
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
    let _ = fs::remove_dir_all(kept(&rig));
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
