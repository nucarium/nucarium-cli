//! Thin wrappers around the `git` command line, and the guarded way
//! `nucleate` and the daemon run it.

mod prune;
mod remotes;

use crate::paths;
use anyhow::{bail, Context, Result};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Output {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Git may never ask for anything: nothing answers it. A fetch that needs
/// credentials git cannot find fails at once, rather than waiting at a
/// prompt on whatever terminal the session that ran it holds.
const NO_PROMPT: (&str, &str) = ("GIT_TERMINAL_PROMPT", "0");

/// Run git and return its result whether or not it succeeded.
pub fn try_git<I, S>(args: I) -> Result<Output>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let out = Command::new("git")
        .env(NO_PROMPT.0, NO_PROMPT.1)
        .args(args)
        .output()
        .context("running git (is it installed?)")?;
    Ok(Output {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).trim().to_string(),
        stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
    })
}

/// Run git and fail with its error output if it did not succeed.
pub fn git<I, S>(args: I) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args: Vec<_> = args
        .into_iter()
        .map(|a| a.as_ref().to_os_string())
        .collect();
    let out = try_git(&args)?;
    if !out.ok {
        let shown: Vec<_> = args.iter().map(|a| a.to_string_lossy()).collect();
        bail!("git {} failed: {}", shown.join(" "), out.stderr);
    }
    Ok(out.stdout)
}

fn with_prefix(flag: &str, dir: &Path, args: &[&str]) -> Vec<std::ffi::OsString> {
    let mut all = vec![flag.into(), dir.as_os_str().to_os_string()];
    all.extend(args.iter().map(|a| a.into()));
    all
}

/// `git --git-dir <bare> ...`
pub fn bare(dir: &Path, args: &[&str]) -> Result<String> {
    git(with_prefix("--git-dir", dir, args))
}

pub fn try_bare(dir: &Path, args: &[&str]) -> Result<Output> {
    try_git(with_prefix("--git-dir", dir, args))
}

/// `git -C <worktree> ...`
pub fn tree(dir: &Path, args: &[&str]) -> Result<String> {
    git(with_prefix("-C", dir, args))
}

pub fn try_tree(dir: &Path, args: &[&str]) -> Result<Output> {
    try_git(with_prefix("-C", dir, args))
}

/// Run git in a worktree with extra environment variables and return its
/// output untrimmed, for output where leading spaces and NULs matter.
pub fn tree_raw(
    dir: &Path,
    args: &[&str],
    envs: &[(&str, &OsStr)],
) -> Result<(bool, Vec<u8>, String)> {
    let out = Command::new("git")
        .env(NO_PROMPT.0, NO_PROMPT.1)
        .arg("-C")
        .arg(dir)
        .args(args)
        .envs(envs.iter().copied())
        .output()
        .context("running git (is it installed?)")?;
    Ok((
        out.status.success(),
        out.stdout,
        String::from_utf8_lossy(&out.stderr).trim().to_string(),
    ))
}

// ---- the guarded git -------------------------------------------------------
//
// `nucleate` and the daemon run git on the host, as the agent user, in bare
// repos and worktrees that agent sessions can write: `nucleate` from Claude
// Code's worktree hooks and from the commands a person runs, the daemon on
// its own schedule. Both run it the same way. A repository's own config can
// name programs for git to run (`core.fsmonitor`, `core.sshCommand`, a
// filter's `clean`, an `include.path` that brings in more), and a worktree's
// `.git` file or a `commondir` can point git at another repository whose
// config does. So before either runs git in a repository it reads that
// repository's config with git's own parser, following no includes, and
// refuses it unless every key is one it knows to name no program. It checks
// that every pointer leads into the nucleus's `.repos`. And it runs git with
// nothing from the system's config or attributes, its own global config, and
// hooks, the file-system monitor and an attributes file switched off. A
// remote's address must be one git reaches over a network, and git is told
// never to use the two transports that run a program on this machine. Where
// the nucleus's config names a GitHub token file, git signs in to GitHub with
// it, in place of whatever helper the global config names for GitHub.

/// Keys of a repository's config that name no program and change nothing
/// either relies on. Section and key are compared without case, as git
/// compares them; `*` is a subsection, which must be there. A remote's `url`
/// is allowed only with a value [`remote_address`] takes.
const ALLOWED: [(&str, bool, &str); 12] = [
    ("core", false, "repositoryformatversion"),
    ("core", false, "bare"),
    ("core", false, "filemode"),
    ("core", false, "logallrefupdates"),
    ("core", false, "ignorecase"),
    ("core", false, "precomposeunicode"),
    // Overridden on every call, so it does no harm.
    ("core", false, "hookspath"),
    ("remote", true, "url"),
    ("remote", true, "fetch"),
    ("branch", true, "remote"),
    ("branch", true, "merge"),
    ("branch", true, "vscode-merge-base"),
];

/// Settings given to every call, ahead of anything in a repository.
/// `diff.ignoreSubmodules` keeps `git status` out of a submodule, whose own
/// config is not checked; `git add` goes into one whatever is set, which is
/// why a worktree whose index names one is refused before either runs.
///
/// The `protocol` settings are for a remote that is a folder on this
/// machine, or a program: git serves a push to a folder by starting
/// `receive-pack` in it, which runs that repository's own hooks, and the
/// `hooksPath` above is not passed on to it. Nothing a session can write
/// names such a remote and passes the check, and git refuses one here even
/// if something else does, a rewrite in the user's own config say. Git
/// takes https and ssh, and http, which the check holds to this machine;
/// every other transport is refused, and those that run a program here are
/// named, so that a user's own config allowing one does not.
///
/// Nothing is started on its own after a call: no `gc --auto`, and no
/// `maintenance run --auto`, whose worktree prune empties the folder a link
/// in `worktrees` names (see [`prune`]).
const OVERRIDES: [&str; 34] = [
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.attributesFile=/dev/null",
    "-c",
    "diff.ignoreSubmodules=all",
    "-c",
    "protocol.allow=never",
    "-c",
    "protocol.https.allow=always",
    "-c",
    "protocol.ssh.allow=always",
    "-c",
    "protocol.http.allow=always",
    "-c",
    "protocol.file.allow=never",
    "-c",
    "protocol.ext.allow=never",
    "-c",
    "protocol.fd.allow=never",
    "-c",
    "protocol.git.allow=never",
    "-c",
    "protocol.ftp.allow=never",
    "-c",
    "protocol.ftps.allow=never",
    "-c",
    "credential.helper=",
    "-c",
    "maintenance.auto=false",
    "-c",
    "gc.auto=0",
];

/// Keys that name a program, or change what a push carries along, which a
/// repository's config could set after it was checked and before git read
/// it: given on every call with the value the user's own global config
/// gives them, or git's own default, so that a repository's never counts.
/// Each is `(key, the keys that set it, default)`: git reads `gpg.program`
/// as an older name of `gpg.openpgp.program`.
const PINNED: [(&str, &[&str], &str); 7] = [
    ("core.sshCommand", &["core.sshcommand"], "ssh"),
    // Empty, git asks no program.
    ("core.askPass", &["core.askpass"], ""),
    (
        "gpg.openpgp.program",
        &["gpg.program", "gpg.openpgp.program"],
        "gpg",
    ),
    ("gpg.x509.program", &["gpg.x509.program"], "gpgsm"),
    ("gpg.ssh.program", &["gpg.ssh.program"], "ssh-keygen"),
    ("push.recurseSubmodules", &["push.recursesubmodules"], "no"),
    ("submodule.recurse", &["submodule.recurse"], "false"),
];

/// The variables of the caller's own environment git is given; it is given
/// no others. Where things are, the language, the way to the network and
/// to the ssh agent, the name commits are made under, and the GitHub tokens
/// a credential helper may read. None names a program for git to run,
/// points it at other config or another repository, or lets it use another
/// transport: `GIT_ALLOW_PROTOCOL`, say, would undo the settings above.
const KEPT: [&str; 30] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "LANGUAGE",
    "TZ",
    "TMPDIR",
    "XDG_CONFIG_HOME",
    "SSH_AUTH_SOCK",
    "GNUPGHOME",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_AUTHOR_DATE",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
    "GIT_COMMITTER_DATE",
    "EMAIL",
    "GH_TOKEN",
    "GITHUB_TOKEN",
];

/// Refuse a git folder that holds a link anywhere in it: git writes, reads
/// or removes what a link names as if it were its own (`FETCH_HEAD`,
/// `gc.pid`, a reflog, a folder of refs or of packs, a worktree's record).
/// The loose objects and the packs are not looked through one by one: git
/// writes each of those under a name of its own and renames it into place,
/// and only reads them, so a link among them is no way out.
fn holds_no_link(git_dir: &Path) -> Result<(), Reason> {
    let objects = git_dir.join("objects");
    let lfs_objects = git_dir.join("lfs").join("objects");
    let fan_out = |name: &OsStr| {
        let name = name.as_encoded_bytes();
        name.len() == 2 && name.iter().all(u8::is_ascii_hexdigit)
    };
    let mut folders = vec![git_dir.to_path_buf()];
    let mut seen = 0;
    while let Some(folder) = folders.pop() {
        let entries = match std::fs::read_dir(&folder) {
            Ok(entries) => entries,
            // Removed since it was listed: git removes a folder of refs
            // once it is empty.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && folder != git_dir => {
                continue
            }
            Err(_) => return Err(Reason::Unreadable),
        };
        for entry in entries {
            seen += 1;
            if seen > MAX_ENTRIES {
                return Err(Reason::Unreadable);
            }
            let entry = entry.map_err(|_| Reason::Unreadable)?;
            let kind = entry.file_type().map_err(|_| Reason::Unreadable)?;
            if kind.is_symlink() {
                return Err(Reason::Pointer);
            }
            let name = entry.file_name();
            let loose = (folder == objects && (fan_out(&name) || name == "pack"))
                || (folder.starts_with(&lfs_objects) && fan_out(&name));
            if kind.is_dir() && !loose {
                folders.push(entry.path());
            }
        }
    }
    Ok(())
}

/// The entries of a git folder git writes or reads as its own by name,
/// rather than under a name of its own renamed into place.
const WRITTEN_BY_NAME: [&str; 5] = ["FETCH_HEAD", "packed-refs", "logs", "refs", "objects"];

/// Refuse a git folder that holds a link at any of [`WRITTEN_BY_NAME`]: for
/// a repository whose folder is the user's own, as [`holds_no_link`] is for
/// one in a nucleus.
fn no_link_where_git_writes(git_dir: &Path) -> Result<(), Reason> {
    for name in WRITTEN_BY_NAME {
        match std::fs::symlink_metadata(git_dir.join(name)) {
            Ok(meta) if meta.file_type().is_symlink() => return Err(Reason::Pointer),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(Reason::Unreadable),
        }
    }
    Ok(())
}

/// What a call that ran over its time says, in place of git's complaints.
pub const TIMED_OUT: &str = "timed out";

/// The settings [`Guarded::pins`] gives, from a global config as
/// `git config --null --list` prints it: each [`PINNED`] key with the last
/// value the config gives it, or its default, then every credential helper
/// the config names, in its order.
fn pinned_settings(listed: &str) -> Pins {
    let entries: Vec<(String, Option<&str>)> = listed
        .split('\0')
        .filter(|entry| !entry.is_empty())
        .map(|entry| match entry.split_once('\n') {
            Some((key, value)) => (key.to_string(), Some(value)),
            None => (entry.to_string(), None),
        })
        .collect();
    let mut settings = Vec::new();
    for (key, names, default) in PINNED {
        let value = entries
            .iter()
            .rev()
            .find(|(found, _)| names.contains(&found.to_ascii_lowercase().as_str()))
            .and_then(|(_, value)| *value)
            .unwrap_or(default);
        settings.push("-c".into());
        settings.push(format!("{key}={value}").into());
    }
    for (key, value) in &entries {
        let lower = key.to_ascii_lowercase();
        let helper = lower.starts_with("credential.") && lower.ends_with(".helper");
        if let (true, Some(value)) = (helper, value) {
            settings.push("-c".into());
            settings.push(format!("{key}={value}").into());
        }
    }
    let mut rewrites: Vec<(String, Vec<String>)> = Vec::new();
    for (key, value) in &entries {
        let lower = key.to_ascii_lowercase();
        let (Some(value), true, true) = (
            value,
            lower.starts_with("url."),
            lower.ends_with(".insteadof"),
        ) else {
            continue;
        };
        let Some(base) = key.get("url.".len()..key.len() - ".insteadof".len()) else {
            continue;
        };
        match rewrites.iter_mut().find(|(known, _)| known == base) {
            Some((_, prefixes)) => prefixes.push(value.to_string()),
            None => rewrites.push((base.to_string(), vec![value.to_string()])),
        }
    }
    Pins { settings, rewrites }
}

/// True for a variable of the environment that names a proxy, or the
/// places to reach without one.
fn names_a_proxy(name: &OsStr) -> bool {
    let name = name.to_string_lossy().to_ascii_lowercase();
    matches!(
        name.as_str(),
        "http_proxy" | "https_proxy" | "all_proxy" | "no_proxy"
    )
}

/// True for a variable of the caller's environment git is given.
fn kept(name: &OsStr) -> bool {
    let name = name.to_string_lossy();
    KEPT.contains(&name.as_ref()) || name.starts_with("LC_")
}

/// The git commands that start git again inside each checked-out
/// submodule, where the submodule's own config would be read.
const ENTER_SUBMODULES: [&str; 2] = ["status", "add"];
/// The most of a worktree's index listing that is read, and how long for.
const MAX_LISTING: u64 = 256 * 1024 * 1024;
const LISTING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// The most entries of a git folder looked at for a link, its loose
/// objects and packs aside. A repository with more is refused as
/// unreadable.
const MAX_ENTRIES: usize = 100_000;

/// The most files of the user's global config, includes and all, that are
/// looked through, and the most includes deep, as git goes.
const MAX_INCLUDED: usize = 64;
const MAX_INCLUDE_DEPTH: usize = 10;

/// The most of a config file that is read. A real one is a few hundred bytes.
const MAX_CONFIG: u64 = 1024 * 1024;
/// The most a call given a time limit may print.
const MAX_TIMED_OUTPUT: u64 = 1024 * 1024;
const CONFIG_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// The most of a worktree's `.git` file or a `commondir` that is read.
const MAX_POINTER: u64 = 4096;

/// The settings `git lfs install` writes for its filter, each with the one
/// value it writes. A filter is a program git runs on every file it checks
/// out or adds, so `filter.*` is taken with these values and no others.
const GIT_LFS: [(&str, &str); 4] = [
    ("clean", "git-lfs clean -- %f"),
    ("smudge", "git-lfs smudge -- %f"),
    ("process", "git-lfs filter-process"),
    ("required", "true"),
];

/// True when one entry of a repository's config, as `git config --list`
/// prints it, is on the allowlist.
pub fn allowed(key: &str, value: Option<&str>) -> bool {
    // Its subsection as written: git tells filters apart by case.
    if let Some(name) = key
        .split_once('.')
        .filter(|(section, _)| section.eq_ignore_ascii_case("filter"))
        .and_then(|(_, rest)| rest.strip_prefix("lfs."))
    {
        return GIT_LFS
            .iter()
            .any(|&(setting, wanted)| name.eq_ignore_ascii_case(setting) && value == Some(wanted));
    }
    let key = key.to_ascii_lowercase();
    let Some((section, rest)) = key.split_once('.') else {
        return false;
    };
    let (subsection, name) = match rest.rsplit_once('.') {
        Some((subsection, name)) => (!subsection.is_empty(), name),
        None => (false, rest),
    };
    if section == "extensions" && !subsection && name == "worktreeconfig" {
        return true;
    }
    if section == "gc" && !subsection {
        return value.is_some_and(numeric);
    }
    if section == "remote" && subsection && name == "url" {
        return value.is_some_and(remote_address);
    }
    ALLOWED
        .iter()
        .any(|&(s, sub, n)| s == section && sub == subsection && n == name)
}

/// True for an address a remote may have: one git reaches over a network,
/// by https or by ssh, written `https://…`, `ssh://…` or `git@host:path`.
/// Those are the ones `nucleate clone` takes. A session can write a
/// repository's config, and any other address has git run something on this
/// machine: a path or `file://` starts `receive-pack` in that folder on a
/// push, hooks and all, and lets a fetch read any repository the caller
/// can; `ext::` and every other `<name>::` form name a program outright.
/// Plain `http://` is taken for this machine alone, where a stand-in for
/// GitHub is in tests; `git://` is not taken at all. Nor is ssh to this
/// machine, which starts `receive-pack` here as a push to a folder does.
pub fn remote_address(value: &str) -> bool {
    if value.starts_with('-') || value.chars().any(char::is_control) {
        return false;
    }
    if let Some(rest) = value.strip_prefix("https://") {
        return host_of(rest).is_some();
    }
    if let Some(rest) = value.strip_prefix("ssh://") {
        return host_of(rest).is_some_and(|host| !this_machine(host));
    }
    if let Some(rest) = value.strip_prefix("http://") {
        return host_of(rest)
            .is_some_and(|host| matches!(host, "localhost" | "127.0.0.1" | "[::1]"));
    }
    // Any other scheme, `file://` among them.
    !value.contains("://") && scp_host(value).is_some_and(|host| !this_machine(host))
}

/// True for a host that is this machine: a loopback or unspecified
/// address, written any way the system's resolver reads one, a name for
/// the loopback, or this machine's own name.
fn this_machine(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if let Some(inside) = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
    {
        return inside
            .parse::<std::net::Ipv6Addr>()
            .is_ok_and(|address| is_here(address.into(), &own_addresses()));
    }
    if let Some(address) = ipv4_as_resolved(&host) {
        return is_here(address.into(), &own_addresses());
    }
    if matches!(
        host.as_str(),
        "localhost" | "localhost.localdomain" | "ip6-localhost" | "ip6-loopback"
    ) || host.ends_with(".localhost")
    {
        return true;
    }
    own_names().contains(&host)
}

/// True for an address that is this machine, or may be: a loopback,
/// unspecified, link-local or `0.x.x.x` address, or one of `own`, an IPv4
/// one written as IPv6 alike.
fn is_here(address: std::net::IpAddr, own: &[std::net::IpAddr]) -> bool {
    use std::net::IpAddr;
    let as_v4 = |address: IpAddr| match address {
        IpAddr::V6(v6) => v6.to_ipv4().map_or(address, IpAddr::V4),
        v4 => v4,
    };
    let address = as_v4(address);
    let link_local = match address {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => v6.segments()[0] & 0xffc0 == 0xfe80,
    };
    address.is_loopback()
        || address.is_unspecified()
        || link_local
        || matches!(address, IpAddr::V4(v4) if v4.octets()[0] == 0)
        || own.iter().any(|own| as_v4(*own) == address)
}

/// The addresses of this machine's own network interfaces.
fn own_addresses() -> Vec<std::net::IpAddr> {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    let mut found = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `getifaddrs` fills `list`, freed below, on success.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return found;
    }
    let mut at = list;
    while !at.is_null() {
        // SAFETY: `at` is an entry of the list `getifaddrs` gave, until it is
        // freed; each address is the size its family says.
        unsafe {
            let address = (*at).ifa_addr;
            if !address.is_null() {
                match i32::from((*address).sa_family) {
                    libc::AF_INET => {
                        let v4 = &*(address as *const libc::sockaddr_in);
                        found.push(IpAddr::V4(Ipv4Addr::from(u32::from_be(v4.sin_addr.s_addr))));
                    }
                    libc::AF_INET6 => {
                        let v6 = &*(address as *const libc::sockaddr_in6);
                        found.push(IpAddr::V6(Ipv6Addr::from(v6.sin6_addr.s6_addr)));
                    }
                    _ => {}
                }
            }
            at = (*at).ifa_next;
        }
    }
    // SAFETY: the list `getifaddrs` gave, freed once.
    unsafe { libc::freeifaddrs(list) };
    found
}

/// The host a remote address names, in lower case, when it names one.
pub fn host_of_remote(value: &str) -> Option<String> {
    let host = match ["https://", "ssh://", "http://"]
        .iter()
        .find_map(|scheme| value.strip_prefix(scheme))
    {
        Some(rest) => host_of(rest),
        None if value.contains("://") => None,
        None => scp_host(value),
    }?;
    Some(host.trim_end_matches('.').to_ascii_lowercase())
}

/// True for an address a fetch or a push may go to now: one [`remote_address`]
/// takes, and, by ssh, one whose host, looked up now, is none of this
/// machine's addresses. A host that cannot be looked up is refused: what it
/// is when ssh looks it up is not known. What ssh finds when it looks it up
/// again may still differ.
pub fn usable_remote(url: &str) -> bool {
    use std::net::ToSocketAddrs;
    if !remote_address(url) {
        return false;
    }
    let ssh = url.starts_with("ssh://") || !url.contains("://");
    let Some(host) = host_of_remote(url).filter(|_| ssh) else {
        return true;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let own = own_addresses();
    match (host, 22).to_socket_addrs() {
        Ok(found) => {
            let found: Vec<_> = found.collect();
            !found.is_empty() && !found.iter().any(|address| is_here(address.ip(), &own))
        }
        Err(_) => false,
    }
}

/// An IPv4 address as the resolver reads one: one to four parts, each in
/// decimal, octal with a leading `0`, or hex with `0x`, the last filling
/// what is left, so that `127.1` and `2130706433` are both 127.0.0.1.
fn ipv4_as_resolved(host: &str) -> Option<std::net::Ipv4Addr> {
    let parts: Vec<&str> = host.split('.').collect();
    if parts.len() > 4 {
        return None;
    }
    let mut values = Vec::with_capacity(parts.len());
    for part in &parts {
        let (digits, radix) = if let Some(hex) = part.strip_prefix("0x") {
            (hex, 16)
        } else if part.len() > 1 && part.starts_with('0') {
            (&part[1..], 8)
        } else {
            (*part, 10)
        };
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        values.push(u64::from_str_radix(digits, radix).ok()?);
    }
    let (last, leading) = values.split_last()?;
    if leading.iter().any(|value| *value > 255) {
        return None;
    }
    if *last >= 1u64 << (8 * (4 - leading.len() as u32)) {
        return None;
    }
    let mut address = *last;
    for (index, value) in leading.iter().enumerate() {
        address |= value << (24 - 8 * index as u32);
    }
    u32::try_from(address).ok().map(std::net::Ipv4Addr::from)
}

/// This machine's own name, and its first part, in lower case.
fn own_names() -> Vec<String> {
    let mut buffer = [0u8; 256];
    // SAFETY: the buffer is valid for its whole length, which is passed.
    let named = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) };
    if named != 0 {
        return Vec::new();
    }
    let end = buffer.iter().position(|b| *b == 0).unwrap_or(buffer.len());
    let name = String::from_utf8_lossy(&buffer[..end])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if name.is_empty() {
        return Vec::new();
    }
    let first = name.split('.').next().unwrap_or_default().to_string();
    let mut names = vec![name];
    if !first.is_empty() && first != names[0] {
        names.push(first);
    }
    names
}

/// The host of an address after its scheme, `[user@]host[:port][/path]`, if
/// it is a plain one: a name, or an IPv6 address in brackets. Neither it nor
/// the user starts with `-`, which ssh would read as an option.
fn host_of(rest: &str) -> Option<&str> {
    // Up to the first `/`, where git ends it for ssh, with nothing in it
    // that another reader ends it at instead: curl ends it at `?` or `#`,
    // some readers at `\\`, and git decodes `%xx` in an ssh address before
    // it looks for the host, so that `%2f` ends it too.
    let authority = rest.split('/').next()?;
    if authority.contains(['?', '#', '\\', ' ', '%']) {
        return None;
    }
    let host = match authority.rsplit_once('@') {
        Some((user, _)) if user.is_empty() || user.starts_with('-') => return None,
        Some((_, host)) => host,
        None => authority,
    };
    let bracketed = host.strip_prefix('[').and_then(|rest| rest.split_once(']'));
    let (host, port) = match bracketed {
        Some((inside, port)) => {
            let address = !inside.is_empty()
                && inside
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() || matches!(b, b':' | b'.'));
            if !address {
                return None;
            }
            (&host[..inside.len() + 2], port)
        }
        None => host.split_at(host.find(':').unwrap_or(host.len())),
    };
    let port_ok = port.is_empty()
        || port
            .strip_prefix(':')
            .is_some_and(|port| port.bytes().all(|b| b.is_ascii_digit()));
    (port_ok && (bracketed.is_some() || plain_name(host))).then_some(host)
}

/// A host's or a user's name: letters, digits, `.`, `_` and `-`, not first.
fn plain_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// `[user@]host:path`, as git reads an ssh address with no scheme: nothing
/// before the colon but a user and a host, so it is no path on this machine,
/// and a path that starts with neither `:`, which would make it git's
/// `<name>::` way of naming a program, nor `-`. Its host, when it is one.
fn scp_host(value: &str) -> Option<&str> {
    let (host, path) = value.split_once(':')?;
    let host = match host.split_once('@') {
        Some((user, host)) if plain_name(user) => host,
        Some(_) => return None,
        None => host,
    };
    (plain_name(host) && !path.is_empty() && !path.starts_with([':', '-'])).then_some(host)
}

/// A whole number as git reads one: an optional sign and a `k`, `m` or `g`.
fn numeric(value: &str) -> bool {
    let digits = value.strip_prefix('-').unwrap_or(value);
    let digits = digits
        .strip_suffix(['k', 'K', 'm', 'M', 'g', 'G'])
        .unwrap_or(digits);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// Why a repository was refused: a fixed word, and nothing the repository
/// itself says.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Reason {
    /// Its config sets a key that is not on the allowlist, or one that is
    /// with a value it does not take.
    Config,
    /// A worktree's `.git`, or a `commondir`, leads outside the nucleus's
    /// repos, or nowhere.
    Pointer,
    /// Its config, or its index's listing, could not be read.
    Unreadable,
    /// A worktree's index names a submodule. Git starts again inside one
    /// that is checked out, where that repository's own config is read.
    Submodule,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::Config => "config",
            Reason::Pointer => "pointer",
            Reason::Unreadable => "unreadable",
            Reason::Submodule => "submodule",
        }
    }

    fn sentence(self) -> &'static str {
        match self {
            Reason::Config => "its git config sets a key Nucarium does not allow",
            Reason::Pointer => "a git pointer in it leads outside the nucleus's repos",
            // Its config, or the listing of its index, which a worktree
            // whose git data is out of shape fails.
            Reason::Unreadable => "its git data could not be read",
            Reason::Submodule => "it holds a submodule, whose own git config is not checked",
        }
    }
}

/// A repository git is not run in. The error a guarded call
/// fails with; find it with [`refusal`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    /// The repository's folder name, without `.git`, or the worktree's.
    pub repo: String,
    pub reason: Reason,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "refused repo {}: {}", self.repo, self.reason.sentence())
    }
}

impl std::error::Error for Refused {}

/// The refusal an error is, if it is one.
pub fn refusal(error: &anyhow::Error) -> Option<&Refused> {
    error.downcast_ref::<Refused>()
}

/// What happens to a repository that fails the check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Vetting {
    /// It is refused: git is not run in it.
    #[default]
    Enforce,
    /// It is logged and shown, and git is run in it anyway, with the same
    /// overrides. For finding out what a box's repos hold before enforcing.
    Report,
}

/// The repository a vetted call runs in, with every pointer resolved.
struct Pinned {
    git_dir: PathBuf,
    common: PathBuf,
}

/// GitHub's git host, where its repositories are fetched from and pushed to.
pub const GITHUB_ORIGIN: &str = "https://github.com";

/// The token file git signs in to GitHub with.
#[derive(Debug, Clone)]
struct SignIn {
    /// [`GITHUB_ORIGIN`], or a stand-in on this machine, for tests.
    origin: String,
    /// An absolute path: git runs the helper from the folder it is run in.
    token_file: PathBuf,
}

/// A path quoted for `sh`, byte for byte.
fn sh_quoted(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    let mut quoted = vec![b'\''];
    for &byte in path.as_os_str().as_bytes() {
        match byte {
            b'\'' => quoted.extend_from_slice(b"'\\''"),
            byte => quoted.push(byte),
        }
    }
    quoted.push(b'\'');
    quoted
}

impl SignIn {
    /// The settings that put this helper in place of every credential helper
    /// the user's config names for the origin: an empty one first, which
    /// empties git's list, then this one. Git runs it with `get` when a
    /// server asks who it is; it reads the file then, and hands the token to
    /// git on its output, so the token is in no command line and no
    /// environment. A file that is not there gives git nothing, and the call
    /// fails as one with no credentials does.
    fn args(&self) -> [OsString; 4] {
        use std::os::unix::ffi::OsStringExt;
        let key = format!("credential.{}.helper=", self.origin);
        let file = sh_quoted(&self.token_file);
        let mut helper = key.clone().into_bytes();
        helper.extend_from_slice(b"!f() { test \"$1\" = get || return 0; test -s ");
        helper.extend_from_slice(&file);
        helper.extend_from_slice(
            b" || return 0; printf 'username=x-access-token\\npassword='; tr -d '[:space:]' < ",
        );
        helper.extend_from_slice(&file);
        helper.extend_from_slice(b"; printf '\\n'; }; f");
        [
            "-c".into(),
            key.into(),
            "-c".into(),
            OsString::from_vec(helper),
        ]
    }
}

/// The guarded way of running git.
#[derive(Debug, Clone)]
pub struct Guarded {
    global: PathBuf,
    /// How git signs in to GitHub, when a token file is named. Without one,
    /// the user's own config says.
    github: Option<SignIn>,
    /// Whether a refusal is logged. The daemon logs it; `nucleate` fails
    /// with it instead, and the error says the same.
    logs: bool,
    /// Where every repository's git data must be: the nucleus's `.repos`.
    /// Nothing for the worktrees of a driver that owns them, which belong to
    /// repositories of the owner's choosing; their config is still vetted.
    repos: Option<PathBuf>,
    /// Without `repos`, the folders every repository's git data must still
    /// be in, when they are named: those of a driver in a container, which
    /// is all of the box such a driver's worktrees can be of.
    within: Option<Vec<PathBuf>>,
    vetting: Vetting,
    /// Whether each call is started as [`crate::bounded`] starts a program,
    /// so that it ends when its caller's time is up: inside a container,
    /// where `nucleated repos` must leave nothing running.
    stopped_with_caller: bool,
    /// The caller's own environment, as it was when this was made. Git is
    /// given only the variables of it [`KEPT`] names.
    environment: Vec<(OsString, OsString)>,
    /// What the user's global config gives the [`PINNED`] keys and the
    /// credential helpers, for each repository's git folder, read the first
    /// time a call there needs it.
    pins: std::sync::Arc<std::sync::Mutex<PinsKnown>>,
    /// What the user's global config and the files it brings in hold
    /// ([`Guarded::user_config`]), found the first time it is needed.
    user_config: std::sync::Arc<std::sync::OnceLock<UserConfig>>,
    /// Where each repository's remote is kept, out of the reach of the
    /// sessions that write the repository: fetches and pushes go there,
    /// whatever its config says. Nothing inside a container, whose
    /// repositories git runs in there.
    remotes: Option<remotes::Remotes>,
    /// For the daemon, the proxy its config names, if any: git then goes
    /// through that one, and never through one the environment or the
    /// user's own config names.
    /// Nothing for `nucleate`, where git takes the environment's. Boxed,
    /// as most callers have none.
    proxy: Option<Box<Option<String>>>,
    /// Whether a repository with no remote kept learns the one its config
    /// names while its nucleus has not been swept: for `nucleate`, run by
    /// the person. The daemon learns one only in its sweep.
    learns: bool,
}

/// The pins read so far, by the git folder they were read for.
type PinsKnown = std::collections::BTreeMap<Option<PathBuf>, std::sync::Arc<Pins>>;

/// What the user's own global config gives the calls in one repository
/// ([`Guarded::pins`]).
#[derive(Debug, Default)]
struct Pins {
    /// The settings given on the command line.
    settings: Vec<OsString>,
    /// Its address rewrites, `url.<base>.insteadOf`, as git takes them: each
    /// base, in the order it first comes, with what it takes the place of.
    rewrites: Vec<(String, Vec<String>)>,
}

impl Pins {
    /// `url` as git rewrites it by [`Pins::rewrites`]: the longest prefix
    /// any of them takes the place of, the first of those as long, gives
    /// way to its base.
    fn rewrite(&self, url: &str) -> String {
        let mut longest: Option<(&str, &str)> = None;
        for (base, prefixes) in &self.rewrites {
            for prefix in prefixes {
                if url.starts_with(prefix.as_str())
                    && longest.is_none_or(|(_, best)| best.len() < prefix.len())
                {
                    longest = Some((base, prefix));
                }
            }
        }
        match longest {
            Some((base, prefix)) => format!("{base}{}", &url[prefix.len()..]),
            None => url.to_string(),
        }
    }
}

/// The most git folders whose pins are remembered at once.
const MAX_PINS_KNOWN: usize = 1024;

/// Settings given to a call stopped with its caller: nothing it starts by
/// itself goes on after it.
const IN_THE_CALL: [&str; 4] = [
    "-c",
    "gc.autoDetach=false",
    "-c",
    "maintenance.autoDetach=false",
];

/// The longest one call stopped with its caller may run, and the most it
/// may print. Its caller's own time is shorter.
const STOPPED_LIMIT: std::time::Duration = std::time::Duration::from_secs(600);
const STOPPED_MAX: u64 = 256 * 1024 * 1024;
/// The longest any other call may run: long enough for the first fetch of
/// a large repository, and no call waits on a remote that never answers
/// for longer. A fetch or push the daemon makes on its own schedule has a
/// shorter time of its own.
const HOST_LIMIT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// Refusals already logged, so that each is logged once while it lasts.
static LOGGED: std::sync::Mutex<std::collections::BTreeSet<(PathBuf, Reason)>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// The global config of the user git is run as: the one its own
/// environment names, else `~/.gitconfig`, else git's XDG file, else none.
fn own_global_config() -> PathBuf {
    if let Some(named) = std::env::var_os("GIT_CONFIG_GLOBAL").filter(|v| !v.is_empty()) {
        return PathBuf::from(named);
    }
    let home = crate::paths::home();
    let xdg = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|home| home.join(".config")))
        .map(|dir| dir.join("git").join("config"));
    home.map(|home| home.join(".gitconfig"))
        .into_iter()
        .chain(xdg)
        .find(|file| file.is_file())
        .unwrap_or_else(|| PathBuf::from("/dev/null"))
}

fn short_name(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    name.strip_suffix(".git").unwrap_or(&name).to_string()
}

/// Where the remotes of this machine's repositories are kept: on the host,
/// `remotes` in the folder of the daemon's config file, which no session's
/// sandbox can read or write. In a container, nowhere: its agent is root
/// there, so nothing in it is out of the agent's reach, and the folder of
/// its config file is mounted read-only. There, a repository's remote is
/// `origin`, as its config says ([`Remote::Origin`]).
pub fn remotes_dir(config_file: &Path) -> Option<PathBuf> {
    if in_container() {
        return None;
    }
    config_file.parent().map(|dir| dir.join("remotes"))
}

/// Whether this program runs in a container: Podman marks one with
/// `/run/.containerenv`, Docker with `/.dockerenv`. No session on the host
/// can make either.
fn in_container() -> bool {
    #[cfg(test)]
    if let Some(contained) = tests::CONTAINED.with(std::cell::Cell::get) {
        return contained;
    }
    Path::new("/run/.containerenv").exists() || Path::new("/.dockerenv").exists()
}

fn kept_remotes() -> Option<remotes::Remotes> {
    let config_file = crate::settings::config_path().ok()?;
    kept_remotes_beside(&config_file)
}

fn kept_remotes_beside(config_file: &Path) -> Option<remotes::Remotes> {
    remotes_dir(config_file).map(remotes::Remotes::at)
}

impl Guarded {
    /// `repos` is the nucleus's `.repos`, or nothing for a driver's worktrees.
    pub fn new(repos: Option<PathBuf>, vetting: Vetting) -> Guarded {
        Guarded {
            global: own_global_config(),
            github: None,
            logs: true,
            repos,
            within: None,
            vetting,
            stopped_with_caller: false,
            environment: std::env::vars_os().collect(),
            pins: Default::default(),
            user_config: Default::default(),
            remotes: kept_remotes(),
            proxy: None,
            learns: true,
        }
    }

    /// Learn a repository's remote from its config only in the sweep of its
    /// nucleus ([`Git::adopt_remotes`]): the daemon's way. Elsewhere, one
    /// with no remote kept has none.
    pub fn sweeping_remotes(mut self) -> Guarded {
        self.learns = false;
        self
    }

    /// Keep the remotes of the repositories in `dir` ([`remotes_dir`]), in
    /// place of where the config file this program was started with is.
    pub fn keeping_remotes_in(mut self, dir: PathBuf) -> Guarded {
        self.remotes = Some(remotes::Remotes::at(dir));
        self
    }

    /// Go through `proxy`, the one the daemon's config names, and through
    /// none when it names none, as the daemon's own requests do: never
    /// through a proxy the environment names. For git on the host.
    pub fn through_proxy(mut self, proxy: Option<&str>) -> Guarded {
        self.proxy = Some(Box::new(proxy.map(str::to_string)));
        self
    }

    /// Start each call so that it is stopped with everything else this
    /// program started when its time is up ([`crate::bounded::stop_all`]),
    /// and none is started after.
    pub fn stopped_with_caller(mut self) -> Guarded {
        self.stopped_with_caller = true;
        self.remotes = None;
        self
    }

    /// Run a prepared call: what it printed, untrimmed, whether it
    /// succeeded, and its complaints. One that runs over its time is
    /// stopped, and comes back failed, with `timed out` for its complaints.
    fn run(&self, command: &mut Command) -> Result<(bool, Vec<u8>, String)> {
        let limit = match self.stopped_with_caller {
            true => STOPPED_LIMIT,
            false => HOST_LIMIT,
        };
        match crate::bounded::run(command, limit, STOPPED_MAX) {
            Ok(out) => Ok((out.ok, out.stdout, out.stderr)),
            Err(crate::bounded::Failure::Late) => Ok((false, Vec::new(), TIMED_OUT.to_string())),
            Err(failure) => bail!("running git: {failure:?}"),
        }
    }

    /// As [`Guarded::run`], trimmed, as [`Output`].
    fn collect(&self, command: &mut Command) -> Result<Output> {
        let (ok, stdout, stderr) = self.run(command)?;
        Ok(Output {
            ok,
            stdout: String::from_utf8_lossy(&stdout).trim().to_string(),
            stderr,
        })
    }

    /// Hold the git data of repositories with no `.repos` to these folders.
    /// A folder that is not there holds nothing.
    pub fn held_to(mut self, folders: &[PathBuf]) -> Guarded {
        self.within = Some(
            folders
                .iter()
                .filter_map(|folder| folder.canonicalize().ok())
                .collect(),
        );
        self
    }

    /// Log no refusal: the caller fails with it instead.
    pub fn quiet(mut self) -> Guarded {
        self.logs = false;
        self
    }

    /// Sign in to GitHub at `origin` as `x-access-token`, with the token in
    /// `token_file`, read again each time git asks. Nothing changes without
    /// a file.
    pub fn signing_in_to(mut self, origin: &str, token_file: Option<&Path>) -> Guarded {
        self.github = token_file.map(|file| SignIn {
            origin: origin.to_string(),
            token_file: std::path::absolute(file).unwrap_or_else(|_| file.to_path_buf()),
        });
        self
    }

    fn command(&self) -> Command {
        let mut command = self.unproxied();
        // Given in the environment, which only this user can read, and not
        // on the command line, which every process can: a proxy's address
        // can hold a password. Empty, git uses no proxy, whatever the user's
        // own config names. Given too for each address the user's config
        // names a proxy for, which git would otherwise take over a plain
        // `http.proxy`.
        if let Some(proxy) = self.proxy.as_deref() {
            let value = proxy.as_deref().unwrap_or_default();
            let keys = std::iter::once("http.proxy".to_string()).chain(
                self.user_config()
                    .proxied
                    .iter()
                    .map(|address| format!("http.{address}.proxy")),
            );
            let mut count = 0;
            for (at, key) in keys.enumerate() {
                command
                    .env(format!("GIT_CONFIG_KEY_{at}"), key)
                    .env(format!("GIT_CONFIG_VALUE_{at}"), value);
                count = at + 1;
            }
            command.env("GIT_CONFIG_COUNT", count.to_string());
        }
        command
    }

    /// Git as [`Guarded::command`] starts it, but for the proxy: for reading
    /// the user's config, which reaches no network.
    fn unproxied(&self) -> Command {
        let mut command = Command::new("git");
        command
            .env_clear()
            .envs(
                self.environment
                    .iter()
                    .filter(|(name, _)| kept(name))
                    .filter(|(name, _)| self.proxy.is_none() || !names_a_proxy(name))
                    .map(|(name, value)| (name, value)),
            )
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &self.global)
            // Neither is ever wanted, and each takes the place of the
            // config's own.
            .env("GIT_PAGER", "cat")
            .env("GIT_EDITOR", ":")
            .env(NO_PROMPT.0, NO_PROMPT.1);
        command
    }

    /// The settings that give the [`PINNED`] keys their values from the
    /// user's own global config, and put its credential helpers back after
    /// [`OVERRIDES`] empties git's list of them, which a repository's would
    /// otherwise have joined. Read from `/`, includes and all, once for each
    /// repository: an `includeIf "gitdir:…"` in the global config holds for
    /// the one the call runs in. Only the global config is read; the
    /// repository's own is not, and what an include its state decides
    /// brings in is left out ([`UserConfig::pinned_from`]).
    fn pins(&self, pinned: Option<&Pinned>) -> std::sync::Arc<Pins> {
        let key = pinned.map(|pinned| pinned.git_dir.clone());
        let mut known = self
            .pins
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(pins) = known.get(&key) {
            return pins.clone();
        }
        let mut command = self.command();
        command.current_dir("/");
        if let Some(pinned) = pinned {
            if pinned.common != pinned.git_dir {
                command.env("GIT_COMMON_DIR", &pinned.common);
            }
            command.arg("--git-dir").arg(&pinned.git_dir);
        }
        command
            .args(["config", "--includes", "--show-origin", "--null", "--list"])
            .arg("--file")
            .arg(&self.global);
        let listed = crate::bounded::run(&mut command, CONFIG_TIMEOUT, MAX_CONFIG)
            .ok()
            .filter(|out| out.ok)
            .map(|out| out.stdout)
            .unwrap_or_default();
        // Each entry follows the file it is from. Only those from the files
        // a repository's state cannot bring in are kept.
        let from = &self.user_config().pinned_from;
        let listed = String::from_utf8_lossy(&listed);
        let mut parts = listed.split('\0');
        let mut kept = Vec::new();
        while let (Some(origin), Some(entry)) = (parts.next(), parts.next()) {
            let file = origin
                .strip_prefix("file:")
                .map(|file| Path::new("/").join(file));
            if file
                .and_then(|file| file.canonicalize().ok())
                .is_some_and(|file| from.contains(&file))
            {
                kept.push(entry);
            }
        }
        let pins = std::sync::Arc::new(pinned_settings(&kept.join("\0")));
        if known.len() >= MAX_PINS_KNOWN {
            known.clear();
        }
        known.insert(key, pins.clone());
        pins
    }

    /// What the user's global config holds, found once by walking it and
    /// every file it brings in, at any depth ([`UserConfig`]).
    fn user_config(&self) -> &UserConfig {
        self.user_config.get_or_init(|| {
            // Each file is followed by its path as git reaches it, which is
            // where git finds a relative include from; resolved, it is only
            // compared.
            let reached = Path::new("/").join(&self.global);
            let Ok(global) = reached.canonicalize() else {
                return UserConfig::default();
            };
            let home = self
                .environment
                .iter()
                .find(|(name, _)| name == "HOME")
                .map(|(_, value)| PathBuf::from(value));
            let mut by_place = std::collections::BTreeSet::from([global.clone()]);
            let mut by_state = std::collections::BTreeSet::new();
            let mut proxied = std::collections::BTreeSet::new();
            let mut doubt = false;
            // Each file as reached, and whether it is reached by way of a
            // condition a repository's state decides.
            let mut next = vec![(reached, false, 0)];
            let mut seen = std::collections::BTreeSet::new();
            while let Some((file, stated, depth)) = next.pop() {
                if !seen.insert((file.clone(), stated)) || seen.len() > MAX_INCLUDED {
                    doubt |= seen.len() > MAX_INCLUDED;
                    continue;
                }
                let Ok(resolved) = file.canonicalize() else {
                    doubt |= stated;
                    continue;
                };
                if stated {
                    by_state.insert(resolved);
                } else {
                    by_place.insert(resolved);
                }
                let read = self.read_user_file(&file, home.as_deref());
                proxied.extend(read.proxied);
                if depth >= MAX_INCLUDE_DEPTH {
                    continue;
                }
                for (condition, target) in read.includes {
                    let by_where = condition.as_deref().is_none_or(|condition| {
                        let condition = condition.to_ascii_lowercase();
                        condition.starts_with("gitdir:") || condition.starts_with("gitdir/i:")
                    });
                    match target {
                        Some(target) => next.push((target, stated || !by_where, depth + 1)),
                        None => doubt |= !by_where || stated,
                    }
                }
            }
            let pinned_from = match doubt {
                true => std::collections::BTreeSet::from([global]),
                false => by_place.difference(&by_state).cloned().collect(),
            };
            UserConfig {
                pinned_from,
                proxied,
            }
        })
    }

    /// What one file of the user's config holds, read alone.
    fn read_user_file(&self, file: &Path, home: Option<&Path>) -> UserFile {
        let mut command = self.unproxied();
        command
            .current_dir("/")
            .args(["config", "--no-includes", "--null", "--list", "--file"])
            .arg(file);
        let Some(out) = crate::bounded::run(&mut command, CONFIG_TIMEOUT, MAX_CONFIG)
            .ok()
            .filter(|out| out.ok)
        else {
            return UserFile {
                includes: vec![(Some(String::new()), None)],
                proxied: Vec::new(),
            };
        };
        let text = String::from_utf8_lossy(&out.stdout);
        let mut found = UserFile::default();
        for entry in text.split('\0') {
            let Some((key, value)) = entry.split_once('\n') else {
                continue;
            };
            // `http.<address>.proxy`: git lower-cases the section and the
            // name, and gives the address as it is written.
            if let Some(address) = key
                .strip_prefix("http.")
                .and_then(|rest| rest.strip_suffix(".proxy"))
            {
                found.proxied.push(address.to_string());
                continue;
            }
            let Some(rest) = key.strip_suffix(".path") else {
                continue;
            };
            let condition = match rest.split_once('.') {
                None if rest.eq_ignore_ascii_case("include") => None,
                Some((section, condition)) if section.eq_ignore_ascii_case("includeif") => {
                    Some(condition.to_string())
                }
                _ => continue,
            };
            // A relative path is from the folder `file` is in as reached,
            // not as resolved, as git takes it.
            let named = match value.strip_prefix("~/") {
                Some(rest) => home.map(|home| home.join(rest)),
                None if value.starts_with('~') || value.starts_with("%(") => None,
                None => Some(file.parent().unwrap_or(Path::new("/")).join(value)),
            };
            // One that is not there brings in nothing now. Where a condition
            // a repository's state decides names it, it is taken for one
            // whose destination is not known: what is there by the time git
            // reads it is not.
            let target = named.filter(|named| named.canonicalize().is_ok());
            found.includes.push((condition, target));
        }
        found
    }

    /// The folder a resolved path is held inside, when there is one to
    /// hold it to: the nucleus's repos, or the one of `within` it is in.
    fn root_of(&self, path: &Path) -> Option<PathBuf> {
        match &self.repos {
            Some(repos) => repos.canonicalize().ok(),
            None => self
                .within
                .as_ref()?
                .iter()
                .find(|folder| path.starts_with(folder))
                .cloned(),
        }
    }

    fn inside(&self, path: &Path) -> bool {
        let Some(repos) = &self.repos else {
            return self
                .within
                .as_ref()
                .is_none_or(|within| within.iter().any(|folder| path.starts_with(folder)));
        };
        repos
            .canonicalize()
            .is_ok_and(|repos| path != repos && path.starts_with(repos))
    }

    /// Read one config file and hold it to the allowlist. A file that is not
    /// there holds nothing.
    fn vet_file(&self, file: &Path) -> Result<(), Reason> {
        if !file.exists() {
            return Ok(());
        }
        let mut command = self.command();
        command
            .current_dir("/")
            .args(["config", "--no-includes", "--null", "--list", "--file"])
            .arg(file);
        let out = crate::bounded::run(&mut command, CONFIG_TIMEOUT, MAX_CONFIG)
            .map_err(|_| Reason::Unreadable)?;
        if !out.ok {
            return Err(Reason::Unreadable);
        }
        let text = String::from_utf8_lossy(&out.stdout);
        for entry in text.split('\0').filter(|entry| !entry.is_empty()) {
            let (key, value) = match entry.split_once('\n') {
                Some((key, value)) => (key, Some(value)),
                None => (entry, None),
            };
            if !allowed(key, value) {
                return Err(Reason::Config);
            }
        }
        Ok(())
    }

    /// Resolve a git folder and the common folder it names, check both are
    /// inside the nucleus's repos, and vet the config of each.
    fn pin_git_dir(&self, git_dir: &Path) -> Result<Pinned, Reason> {
        let git_dir = git_dir.canonicalize().map_err(|_| Reason::Pointer)?;
        if !self.inside(&git_dir) {
            return Err(Reason::Pointer);
        }
        // Read from the git folder held open, reached from the folder it is
        // held to without following a link: one swapped in on the way since
        // it was resolved is refused, never read through.
        let held = match self.root_of(&git_dir) {
            Some(root) => paths::Dir::beneath(&root, &git_dir),
            None => paths::Dir::open(&git_dir, false),
        }
        .map_err(|_| Reason::Pointer)?;
        let common = match held.read_plain("commondir", MAX_POINTER) {
            Ok(text) => git_dir
                .join(text.trim_end_matches(['\n', '\r']))
                .canonicalize()
                .map_err(|_| Reason::Pointer)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => git_dir.clone(),
            Err(_) => return Err(Reason::Pointer),
        };
        if !self.inside(&common) {
            return Err(Reason::Pointer);
        }
        // A driver's worktrees are of the user's own repositories, which the
        // daemon never fetches into, pushes from or prunes: only the links
        // git would write through for what it runs there are refused. A
        // linked hook, say, is left alone, as git runs no hook here.
        let no_link = match self.repos {
            Some(_) => holds_no_link,
            None => no_link_where_git_writes,
        };
        no_link(&git_dir)?;
        if common != git_dir {
            no_link(&common)?;
        }
        // Another repository's objects, read as this one's and so pushed
        // with its work.
        let alternates = common.join("objects/info/alternates");
        if self.repos.is_some() && std::fs::symlink_metadata(alternates).is_ok() {
            return Err(Reason::Pointer);
        }
        self.vet_file(&common.join("config"))?;
        self.vet_file(&git_dir.join("config.worktree"))?;
        Ok(Pinned { git_dir, common })
    }

    /// A worktree's git folder, from its `.git` file. A worktree with no
    /// `.git` of its own is refused: git would look for one in the folders
    /// above it.
    fn pin_worktree(&self, dir: &Path) -> Result<Pinned, Reason> {
        let dot = dir.join(".git");
        // The worktree held open, so that the `.git` looked at is the one
        // read: never through a link, and never a pipe or a device.
        let held = paths::Dir::open(dir, false).map_err(|_| Reason::Pointer)?;
        let entry = held.look(".git").map_err(|_| Reason::Pointer)?;
        if !entry.regular {
            return self.pin_git_dir(&dot);
        }
        let text = held
            .read_plain(".git", MAX_POINTER)
            .map_err(|_| Reason::Pointer)?;
        let target = text
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("gitdir:"))
            .map(str::trim)
            .filter(|target| !target.is_empty())
            .ok_or(Reason::Pointer)?;
        self.pin_git_dir(&dir.join(target))
    }

    /// True when a worktree's index, or the one a call is given, names a
    /// submodule at all, checked out or not: one that is not checked out now
    /// can be by the time git looks. The listing itself goes into none.
    fn holds_submodule(
        &self,
        dir: &Path,
        pinned: &Pinned,
        index: Option<&OsStr>,
    ) -> Result<bool, Reason> {
        let mut command = self.command();
        command.args(OVERRIDES);
        if pinned.common != pinned.git_dir {
            command.env("GIT_COMMON_DIR", &pinned.common);
        }
        if let Some(index) = index {
            command.env("GIT_INDEX_FILE", index);
        }
        command
            .arg("-C")
            .arg(dir)
            .arg("--git-dir")
            .arg(&pinned.git_dir)
            .arg("--work-tree")
            .arg(dir)
            .args(["ls-files", "--stage", "-z"]);
        let out = crate::bounded::run(&mut command, LISTING_TIMEOUT, MAX_LISTING)
            .map_err(|_| Reason::Unreadable)?;
        if !out.ok {
            return Err(Reason::Unreadable);
        }
        // Each entry starts with its mode; a submodule's is 160000.
        Ok(out
            .stdout
            .split(|byte| *byte == 0)
            .any(|entry| entry.starts_with(b"160000 ")))
    }

    /// Log a refusal the first time it is found, and forget it once the
    /// repository passes a full check, so that a later one is logged again.
    fn note(&self, key: &Path, outcome: &Result<Pinned, Refused>, full: bool) {
        let Ok(mut logged) = LOGGED.lock() else {
            return;
        };
        match outcome {
            Ok(_) if !full => {}
            Ok(_) => logged.retain(|(path, _)| path != key),
            Err(_) if !self.logs => {}
            Err(refused) => {
                if logged.insert((key.to_path_buf(), refused.reason)) {
                    match self.vetting {
                        Vetting::Enforce => eprintln!("nucleated: {refused}"),
                        Vetting::Report => eprintln!(
                            "nucleated: would have {refused}; report-only, so git runs in it"
                        ),
                    }
                }
            }
        }
    }

    /// Check a repository. For a worktree, `submodules` also looks for a
    /// submodule in its index, or in `index` when the call is given one,
    /// which only the commands that go into one need.
    fn vet(
        &self,
        dir: &Path,
        bare: bool,
        submodules: bool,
        index: Option<&OsStr>,
    ) -> Result<Pinned, Refused> {
        let pinned = if bare {
            self.pin_git_dir(dir)
        } else {
            self.pin_worktree(dir).and_then(|pinned| {
                match submodules && self.holds_submodule(dir, &pinned, index)? {
                    true => Err(Reason::Submodule),
                    false => Ok(pinned),
                }
            })
        };
        let outcome = pinned.map_err(|reason| Refused {
            repo: short_name(dir),
            reason,
        });
        self.note(dir, &outcome, bare || submodules);
        outcome
    }

    /// The command for one call in `dir`, vetted first. Refused, it is an
    /// error when enforcing, and the plain location when only reporting.
    fn prepare(
        &self,
        dir: &Path,
        bare: bool,
        args: &[&str],
        index: Option<&OsStr>,
    ) -> Result<Command> {
        // The first word that is neither an option nor the value of a `-c`.
        let named = args
            .iter()
            .enumerate()
            .find(|(at, arg)| !arg.starts_with('-') && (*at == 0 || args[at - 1] != "-c"));
        let command_name = named.map(|(_, arg)| arg);
        let submodules = command_name.is_some_and(|name| ENTER_SUBMODULES.contains(name));
        let vetted = self.vet(dir, bare, submodules, index);
        let mut command = self.based(vetted.as_ref().ok());
        match vetted {
            Ok(pinned) => Self::locate(&mut command, dir, bare, &pinned),
            Err(refused) if self.vetting == Vetting::Enforce => return Err(refused.into()),
            Err(_) => {
                command.arg(if bare { "--git-dir" } else { "-C" }).arg(dir);
            }
        }
        match named {
            // A fetch writes no `FETCH_HEAD`: git writes it through a link a
            // session put in its place, with lines whose branch names the
            // remote chooses. Only the option stops it; the setting
            // `fetch.writeFetchHead` given on the command line does not.
            Some((at, &"fetch")) => command
                .args(&args[..=at])
                .arg("--no-write-fetch-head")
                .args(&args[at + 1..]),
            _ => command.args(args),
        };
        Ok(command)
    }
}

impl Guarded {
    /// Git with the settings every call is given, those of the user's own
    /// config pinned for the repository a call runs in, if it passed.
    fn based(&self, pinned: Option<&Pinned>) -> Command {
        let mut command = self.command();
        command.args(OVERRIDES);
        if self.stopped_with_caller {
            // A gc or maintenance git starts on its own after a fetch runs
            // detached, outside what is stopped with the caller: here it
            // runs in the call, and is stopped with it.
            command.args(IN_THE_CALL);
        }
        command.args(self.pins(pinned).settings.iter());
        if let Some(github) = &self.github {
            command.args(github.args());
        }
        command
    }

    /// Run `command` in the repository at `dir` as it was checked.
    fn locate(command: &mut Command, dir: &Path, bare: bool, pinned: &Pinned) {
        // Pinned, so that a pointer changed after the check is not
        // followed: git takes both folders from here. A repository that is
        // its own common folder is given none, which git would read as a
        // linked worktree's.
        if pinned.common != pinned.git_dir {
            command.env("GIT_COMMON_DIR", &pinned.common);
        }
        if !bare {
            command.arg("-C").arg(dir);
        }
        command.arg("--git-dir").arg(&pinned.git_dir);
        if !bare {
            command.arg("--work-tree").arg(dir);
        }
    }

    /// Fail unless git takes `url`, from the repository at `dir`, where the
    /// user's own global config takes it for that repository: a
    /// `url.*.insteadOf` rewrites an address, and only the user's are
    /// followed, those an include its state decides brings in left out
    /// ([`Guarded::pins`]). It is asked as every transfer gives it, as a
    /// remote named for the call alone ([`Remote::named`]). A push is given
    /// the address as its push address as well, which `pushInsteadOf` does
    /// not rewrite.
    fn leads_to(&self, dir: &Path, bare: bool, pinned: &Pinned, url: &str) -> Result<()> {
        let named = Remote::At(url.to_string()).named()?;
        let args = named.args(&["ls-remote", "--get-url", REMOTE]);
        let mut here = self.based(Some(pinned));
        Self::locate(&mut here, dir, bare, pinned);
        here.args(&args);
        let here = self.collect(&mut here)?;
        if !(here.ok && here.stdout == self.pins(Some(pinned)).rewrite(url)) {
            bail!(
                "{}'s git config changes where its remote is",
                short_name(dir)
            );
        }
        Ok(())
    }
}

impl Guarded {
    /// `git worktree prune` in the bare repository `dir`, done by [`prune`]:
    /// checked as any call is, then pruned never through a link.
    fn prune(&self, dir: &Path) -> Result<Output> {
        let common = match self.vet(dir, true, false, None) {
            Ok(pinned) => pinned.common,
            Err(refused) if self.vetting == Vetting::Enforce => return Err(refused.into()),
            Err(_) => dir.canonicalize()?,
        };
        Ok(match prune::prune(&common) {
            Ok(()) => Output {
                ok: true,
                stdout: String::new(),
                stderr: String::new(),
            },
            Err(error) => Output {
                ok: false,
                stdout: String::new(),
                stderr: format!("pruning worktrees: {error}"),
            },
        })
    }
}

/// Where a repository's fetches and pushes go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Remote {
    /// `origin`, as the repository's config says: where git runs as the
    /// user would, or inside a container.
    Origin,
    /// This address, kept for the repository where no session can change
    /// it ([`remotes`]).
    At(String),
}

impl Remote {
    /// How a fetch, a push or a listing names where it goes: the settings
    /// to give git before its command, and the name to give the command.
    ///
    /// A kept address is given as the address of a remote named for this
    /// call alone, with a name no one could guess. Given as it is, git reads
    /// a remote of the repository's own config named as the address in its
    /// place, its address and the branches it fetches into alike, and a
    /// session can add one between any check and git reading the config.
    pub fn named(&self) -> Result<Named> {
        let url = match self {
            Remote::Origin => {
                return Ok(Named {
                    settings: Vec::new(),
                    name: "origin".to_string(),
                })
            }
            Remote::At(url) => url,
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
        Ok(Named {
            settings: vec!["-c".to_string(), format!("remote.{name}.url={url}")],
            name,
        })
    }
}

/// What the user's global config, and every file it brings in, holds.
#[derive(Debug, Default)]
struct UserConfig {
    /// The files, resolved, whose settings may be pinned: the global
    /// config, and each file it brings in, at any depth, by `include` or by
    /// `includeIf "gitdir:…"`, which holds by where the repository is. Not
    /// one that an `includeIf` of any other kind brings in, even by way of
    /// others: `onbranch:` and `hasconfig:` hold by the branch a repository
    /// is on and the remotes its config names, which a session can set.
    /// Nor, when where one such would lead is not known or is not there,
    /// any but the global config itself.
    pinned_from: std::collections::BTreeSet<PathBuf>,
    /// Each address any of them names a proxy for, `http.<address>.proxy`,
    /// whatever brings the file in.
    proxied: std::collections::BTreeSet<String>,
}

/// What one file of the user's config holds.
#[derive(Debug, Default)]
struct UserFile {
    /// Each include's condition, if it has one, and the file it names, as
    /// git reaches it, if that is there. Nothing for one where it would
    /// lead is not known, or that is not there.
    includes: Vec<(Option<String>, Option<PathBuf>)>,
    /// Each address it names a proxy for.
    proxied: Vec<String>,
}

/// Where one call of git goes, as [`Remote::named`] gives it.
pub struct Named {
    /// `-c` settings, given before git's command.
    pub settings: Vec<String>,
    /// The remote's name, given to the command.
    pub name: String,
}

impl Named {
    /// git's arguments: the settings, then `args`, with `{remote}` in them
    /// the remote's name.
    pub fn args<'a>(&'a self, args: &[&'a str]) -> Vec<&'a str> {
        self.settings
            .iter()
            .map(String::as_str)
            .chain(args.iter().map(|arg| {
                if *arg == REMOTE {
                    self.name.as_str()
                } else {
                    arg
                }
            }))
            .collect()
    }
}

/// Where [`Named::args`] puts the remote's name.
pub const REMOTE: &str = "{remote}";

impl Guarded {
    /// The nucleus's repos folder, resolved, as its remotes are kept by:
    /// the folder itself where it is there, else the one it would be.
    /// Nothing for a driver's worktrees.
    fn nucleus(&self) -> Option<PathBuf> {
        let repos = self.repos.as_ref()?;
        if let Ok(resolved) = repos.canonicalize() {
            return Some(resolved);
        }
        let parent = repos.parent()?.canonicalize().ok()?;
        Some(parent.join(repos.file_name()?))
    }

    /// The remote kept for the repository at `dir`. One with none has none,
    /// but for `nucleate` in a nucleus the daemon has not swept
    /// ([`Git::adopt_remotes`]): there, one gets the one its config names, if
    /// the check takes it and it is the only one, as it would from the sweep.
    /// A driver's worktrees learn none.
    fn remote_of(&self, dir: &Path, bare: bool) -> Result<Remote> {
        let Some(remotes) = &self.remotes else {
            return Ok(Remote::Origin);
        };
        let pinned = match self.vet(dir, bare, false, None) {
            Ok(pinned) => pinned,
            // Reporting only, a refused repository is run in as it is.
            Err(_) if self.vetting == Vetting::Report => return Ok(Remote::Origin),
            Err(refused) => return Err(refused.into()),
        };
        let may_learn = match self.nucleus() {
            Some(nucleus) if self.learns => !remotes.adopted(&nucleus)?,
            _ => false,
        };
        let url = remotes.get_or_learn(&pinned.common, may_learn, || {
            self.configured_remote(&pinned.common)?
                .with_context(|| format!("{} has no remote that can be used", short_name(dir)))
        })?;
        // Kept before the check refused loopback ssh, say: held to it still.
        // And ssh to a name that is this machine now starts `receive-pack`
        // here, as ssh to its address would.
        if !usable_remote(&url) {
            bail!("{} has no remote that can be used", short_name(dir));
        }
        self.leads_to(dir, bare, &pinned, &url)?;
        Ok(Remote::At(url))
    }

    /// The one remote the config of the repository whose common folder is
    /// `common` names, if it names one and the check takes it.
    fn configured_remote(&self, common: &Path) -> Result<Option<String>> {
        let mut command = self.command();
        command
            .current_dir("/")
            .args(["config", "--no-includes", "--get-all", "--file"])
            .arg(common.join("config"))
            .arg("remote.origin.url");
        let out = crate::bounded::run(&mut command, CONFIG_TIMEOUT, MAX_CONFIG)
            .map_err(|failure| anyhow::anyhow!("reading the repo's remote: {failure:?}"))?;
        let listed = String::from_utf8_lossy(&out.stdout);
        let urls: Vec<&str> = listed.lines().collect();
        Ok(match urls.as_slice() {
            [url] if out.ok && remote_address(url) => Some(url.to_string()),
            _ => None,
        })
    }

    /// Learn, in the sweep, the remote of the bare repository `bare` from
    /// its config, if it has none kept and the check takes both. Reporting
    /// only, a repository refused for its config is learned all the same.
    /// One whose config cannot be read is looked at again, [`SWEEP_TRIES`]
    /// times in all: a moment's load is no reason to leave it with no
    /// remote. Still unread, it is the repository's own doing, unless git
    /// cannot be run at all, which is an error. So is one the repository
    /// itself did not cause.
    fn sweep_one(&self, remotes: &remotes::Remotes, nucleus: &Path, bare: &Path) -> Result<()> {
        // Only a folder of its own, never a link, in the nucleus.
        let real = std::fs::symlink_metadata(bare).is_ok_and(|meta| meta.is_dir());
        let Ok(resolved) = bare.canonicalize() else {
            return Ok(());
        };
        if !real || !resolved.starts_with(nucleus) || resolved == nucleus {
            return Ok(());
        }
        for attempt in 1..=SWEEP_TRIES {
            match self.sweep_look(bare, &resolved) {
                Looked::Remote(common, url) => {
                    return remotes.keep_if_none(&common, &url).map(drop)
                }
                Looked::Nothing => return Ok(()),
                Looked::Unread if attempt < SWEEP_TRIES => std::thread::sleep(SWEEP_PAUSE),
                Looked::Unread => {}
            }
        }
        if !self.runs() {
            bail!("git could not be run");
        }
        Ok(())
    }

    /// What the sweep finds in the bare repository `bare`, at `resolved`.
    fn sweep_look(&self, bare: &Path, resolved: &Path) -> Looked {
        let common = match self.vet(bare, true, false, None) {
            Ok(pinned) => pinned.common,
            Err(refused)
                if self.vetting == Vetting::Report
                    && refused.reason == Reason::Config
                    && !resolved.join("commondir").exists() =>
            {
                resolved.to_path_buf()
            }
            Err(refused) if refused.reason == Reason::Unreadable => return Looked::Unread,
            Err(_) => return Looked::Nothing,
        };
        match self.configured_remote(&common) {
            Ok(Some(url)) => Looked::Remote(common, url),
            Ok(None) => Looked::Nothing,
            Err(_) => Looked::Unread,
        }
    }

    /// Whether git can be run here at all.
    fn runs(&self) -> bool {
        let mut command = self.unproxied();
        command.current_dir("/").arg("--version");
        crate::bounded::run(&mut command, CONFIG_TIMEOUT, MAX_CONFIG).is_ok_and(|out| out.ok)
    }
}

/// How many times the sweep looks at a repository whose config it cannot
/// read, and how long it waits between.
const SWEEP_TRIES: u32 = 3;
const SWEEP_PAUSE: std::time::Duration = std::time::Duration::from_secs(1);

/// What the sweep finds in one repository.
enum Looked {
    /// The remote its config names, which the check takes, and its common
    /// folder.
    Remote(PathBuf, String),
    /// None it can keep.
    Nothing,
    /// Its config could not be read.
    Unread,
}

/// How a caller runs git: as the user would, guarded, as `nucleate` and
/// the daemon do, or not at all, for repositories a container writes.
#[derive(Debug, Clone)]
pub enum Git {
    Plain,
    Guarded(Guarded),
    /// The repositories are a container's: git for them runs inside it,
    /// never here. Every call fails at once, before anything is started,
    /// so a path that should have asked the container fails rather than
    /// run git on the host.
    Elsewhere,
}

/// What a call to [`Git::Elsewhere`] fails with.
fn elsewhere<T>() -> Result<T> {
    bail!("git for these repositories runs inside their container, not on the host")
}

/// The output of a call that must succeed, or an error that names the
/// repository it was run in, as [`git`] does.
fn checked(out: Output, place: Option<(&str, &Path)>, args: &[&str]) -> Result<String> {
    if !out.ok {
        let place = place
            .map(|(flag, dir)| format!("{flag} {} ", dir.display()))
            .unwrap_or_default();
        bail!("git {place}{} failed: {}", args.join(" "), out.stderr);
    }
    Ok(out.stdout)
}

/// Run a call, stopped once it has run for `timeout`.
fn timed(command: &mut Command, timeout: std::time::Duration) -> Result<Output> {
    match crate::bounded::run(command, timeout, MAX_TIMED_OUTPUT) {
        Ok(out) => Ok(Output {
            ok: out.ok,
            stdout: String::from_utf8_lossy(&out.stdout).trim().to_string(),
            stderr: out.stderr,
        }),
        Err(crate::bounded::Failure::Late) => Ok(Output {
            ok: false,
            stdout: String::new(),
            stderr: TIMED_OUT.to_string(),
        }),
        Err(failure) => bail!("running git: {failure:?}"),
    }
}

impl Git {
    /// Learn no repository's remote from its config outside the daemon's
    /// sweep ([`Guarded::sweeping_remotes`]): for what a session's agent
    /// starts, such as the MCP server and the hooks.
    pub fn learning_no_remotes(self) -> Git {
        match self {
            Git::Guarded(guarded) => Git::Guarded(guarded.sweeping_remotes()),
            other => other,
        }
    }

    /// True when a refused repository is not run in.
    pub fn enforcing(&self) -> bool {
        matches!(self, Git::Guarded(guarded) if guarded.vetting == Vetting::Enforce)
    }

    /// Why a bare repo would be refused, if it would, in either mode.
    pub fn vet_bare(&self, dir: &Path) -> Option<Refused> {
        match self {
            Git::Plain | Git::Elsewhere => None,
            Git::Guarded(guarded) => guarded.vet(dir, true, true, None).err(),
        }
    }

    /// Why a worktree would be refused, if it would, in either mode.
    pub fn vet_tree(&self, dir: &Path) -> Option<Refused> {
        match self {
            Git::Plain | Git::Elsewhere => None,
            Git::Guarded(guarded) => guarded.vet(dir, false, true, None).err(),
        }
    }

    /// Where fetches of the bare repository `dir` go. Guarded on the host,
    /// that is the remote kept for it, whatever its config says now.
    pub fn remote(&self, dir: &Path) -> Result<Remote> {
        match self {
            Git::Plain => Ok(Remote::Origin),
            Git::Elsewhere => elsewhere(),
            Git::Guarded(guarded) => guarded.remote_of(dir, true),
        }
    }

    /// Where pushes from the worktree `dir` go, as [`Git::remote`].
    pub fn remote_of_tree(&self, dir: &Path) -> Result<Remote> {
        match self {
            Git::Plain => Ok(Remote::Origin),
            Git::Elsewhere => elsewhere(),
            Git::Guarded(guarded) => guarded.remote_of(dir, false),
        }
    }

    /// The address kept for the bare repository `dir`: `Ok(None)` where none
    /// is, and an error where none is kept at all, as in a container.
    pub fn kept_remote(&self, dir: &Path) -> Result<Option<String>> {
        let Git::Guarded(guarded) = self else {
            bail!("no remotes are kept here");
        };
        let Some(remotes) = &guarded.remotes else {
            bail!("no remotes are kept here");
        };
        let pinned = guarded.vet(dir, true, false, None)?;
        remotes.get(&pinned.common)
    }

    /// Keep `url` as the remote of the bare repository `dir`, in place of
    /// any kept for it: for one `nucleate clone` made from `url`, or was
    /// given `url` for.
    pub fn keep_remote(&self, dir: &Path, url: &str) -> Result<()> {
        let Git::Guarded(guarded) = self else {
            return Ok(());
        };
        let Some(remotes) = &guarded.remotes else {
            return Ok(());
        };
        if !usable_remote(url) {
            bail!("cannot clone {url:?}: a repo is cloned from an https:// or ssh address");
        }
        let pinned = guarded.vet(dir, true, false, None)?;
        remotes.keep(&pinned.common, url)
    }

    /// Keep `url` as the remote of the bare repository `dir`, already
    /// there, if it has none kept: fetched again from `url`. True if it was
    /// kept; false where it had one, which it keeps, or where none is kept
    /// at all.
    pub fn keep_remote_if_none(&self, dir: &Path, url: &str) -> Result<bool> {
        let Git::Guarded(guarded) = self else {
            return Ok(false);
        };
        let Some(remotes) = &guarded.remotes else {
            return Ok(false);
        };
        if !usable_remote(url) {
            bail!("cannot clone {url:?}: a repo is cloned from an https:// or ssh address");
        }
        let pinned = guarded.vet(dir, true, false, None)?;
        remotes.keep_if_none(&pinned.common, url)
    }

    /// Sweep a nucleus once: learn the remote of each of its bare
    /// repositories, as `list` finds them, that the check takes and that
    /// has one the check takes in its config, then learn no more there.
    /// From then on a repository in it has a remote only if `nucleate
    /// clone` keeps one for it. Nothing for a nucleus already swept, or
    /// where no remotes are kept. One that cannot be listed, whose
    /// remotes cannot be written, or where git cannot be run, is not marked
    /// swept, and is swept again next time.
    pub fn adopt_remotes(&self, list: impl FnOnce() -> Result<Vec<PathBuf>>) -> Result<()> {
        let Git::Guarded(guarded) = self else {
            return Ok(());
        };
        let (Some(remotes), Some(nucleus)) = (&guarded.remotes, guarded.nucleus()) else {
            return Ok(());
        };
        if remotes.adopted(&nucleus)? {
            return Ok(());
        }
        for bare in &list()? {
            guarded.sweep_one(remotes, &nucleus, bare)?;
        }
        remotes.adopt(&nucleus)
    }

    /// `git init --bare` a new repository at `dir`. Guarded, git is run from
    /// `/`, so that no repository around the caller's folder is read, with
    /// the caller's own global config and nothing else.
    pub fn init_bare(&self, dir: &Path) -> Result<()> {
        let shown = dir.to_string_lossy();
        let args = ["init", "-q", "--bare", &shown];
        match self {
            Git::Plain => git(args).map(drop),
            Git::Elsewhere => elsewhere(),
            Git::Guarded(guarded) => {
                let mut command = guarded.command();
                command
                    .current_dir("/")
                    .args(OVERRIDES)
                    .args(&args[..3])
                    .arg(dir);
                checked(guarded.collect(&mut command)?, None, &args).map(drop)
            }
        }
    }

    /// Guarded, `worktree prune` is done by [`prune`] rather than by git,
    /// which empties the folder a link in `worktrees` names.
    pub fn try_bare(&self, dir: &Path, args: &[&str]) -> Result<Output> {
        match self {
            Git::Plain => try_bare(dir, args),
            Git::Elsewhere => elsewhere(),
            Git::Guarded(guarded) if args == ["worktree", "prune"] => guarded.prune(dir),
            Git::Guarded(guarded) => guarded.collect(&mut guarded.prepare(dir, true, args, None)?),
        }
    }

    pub fn bare(&self, dir: &Path, args: &[&str]) -> Result<String> {
        match self {
            Git::Plain => bare(dir, args),
            Git::Elsewhere => elsewhere(),
            Git::Guarded(_) => checked(self.try_bare(dir, args)?, Some(("--git-dir", dir)), args),
        }
    }

    pub fn try_tree(&self, dir: &Path, args: &[&str]) -> Result<Output> {
        match self {
            Git::Plain => try_tree(dir, args),
            Git::Elsewhere => elsewhere(),
            Git::Guarded(guarded) => guarded.collect(&mut guarded.prepare(dir, false, args, None)?),
        }
    }

    pub fn tree(&self, dir: &Path, args: &[&str]) -> Result<String> {
        match self {
            Git::Plain => tree(dir, args),
            Git::Elsewhere => elsewhere(),
            Git::Guarded(_) => checked(self.try_tree(dir, args)?, Some(("-C", dir)), args),
        }
    }

    /// As [`Git::try_tree`], stopped once it has run for `timeout`: a call
    /// that runs over comes back failed, with `timed out` for its error
    /// output. For a call that waits on a network, such as a push.
    pub fn try_tree_within(
        &self,
        dir: &Path,
        args: &[&str],
        timeout: std::time::Duration,
    ) -> Result<Output> {
        let mut command = match self {
            Git::Plain => {
                let mut command = Command::new("git");
                command
                    .env(NO_PROMPT.0, NO_PROMPT.1)
                    .args(with_prefix("-C", dir, args));
                command
            }
            Git::Guarded(guarded) => guarded.prepare(dir, false, args, None)?,
            Git::Elsewhere => return elsewhere(),
        };
        timed(&mut command, timeout)
    }

    /// As [`Git::try_tree_within`], in a bare repository.
    pub fn try_bare_within(
        &self,
        dir: &Path,
        args: &[&str],
        timeout: std::time::Duration,
    ) -> Result<Output> {
        let mut command = match self {
            Git::Plain => {
                let mut command = Command::new("git");
                command
                    .env(NO_PROMPT.0, NO_PROMPT.1)
                    .args(with_prefix("--git-dir", dir, args));
                command
            }
            Git::Guarded(guarded) => guarded.prepare(dir, true, args, None)?,
            Git::Elsewhere => return elsewhere(),
        };
        timed(&mut command, timeout)
    }

    /// As [`tree_raw`].
    pub fn tree_raw(
        &self,
        dir: &Path,
        args: &[&str],
        envs: &[(&str, &OsStr)],
    ) -> Result<(bool, Vec<u8>, String)> {
        let guarded = match self {
            Git::Plain => return tree_raw(dir, args, envs),
            Git::Elsewhere => return elsewhere(),
            Git::Guarded(guarded) => guarded,
        };
        // A call given an index of its own is checked against that index.
        let index = envs
            .iter()
            .find(|(name, _)| *name == "GIT_INDEX_FILE")
            .map(|(_, value)| *value);
        let mut command = guarded.prepare(dir, false, args, index)?;
        command.envs(envs.iter().copied());
        guarded.run(&mut command)
    }
}

#[cfg(test)]
mod tests {
    use super::{allowed, refusal, remote_address, Git, Guarded, Reason, Vetting};

    thread_local! {
        /// Whether [`super::in_container`] says this test runs in a
        /// container, when it is set.
        pub(super) static CONTAINED: std::cell::Cell<Option<bool>> =
            const { std::cell::Cell::new(None) };
    }
    use std::ffi::OsStr;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    /// The tokens a test signs in with, and the Basic credentials each makes
    /// as `x-access-token`.
    const TOKEN: &str = "ghs_test1token2value3";
    const TOKEN_BASIC: &str = "Basic eC1hY2Nlc3MtdG9rZW46Z2hzX3Rlc3QxdG9rZW4ydmFsdWUz";
    const NEW_TOKEN: &str = "ghs_new4token5value6";
    const NEW_TOKEN_BASIC: &str = "Basic eC1hY2Nlc3MtdG9rZW46Z2hzX25ldzR0b2tlbjV2YWx1ZTY=";

    /// Run git as a person would, with nothing from their own config.
    fn plain_git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A repository with one commit, ready to be served over git's dumb HTTP.
    fn upstream(dir: &Path) -> PathBuf {
        let repo = dir.join("upstream");
        std::fs::create_dir_all(&repo).unwrap();
        plain_git(&repo, &["init", "-q", "-b", "main"]);
        plain_git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
        plain_git(&repo, &["update-server-info"]);
        repo
    }

    /// A server that serves `repo` as `/octo/web.git` to a client whose
    /// `Authorization` is the one `accepted` holds at the time, and asks
    /// every other who it is. Returns the server's origin.
    fn serves_with_auth(repo: &Path, accepted: Arc<Mutex<String>>) -> String {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", server.server_addr());
        let git_dir = repo.join(".git");
        std::thread::spawn(move || {
            for request in server.incoming_requests() {
                let signed_in = request.headers().iter().any(|header| {
                    header.field.equiv("Authorization")
                        && header.value.as_str() == accepted.lock().unwrap().as_str()
                });
                if !signed_in {
                    let header =
                        tiny_http::Header::from_bytes("WWW-Authenticate", "Basic realm=\"web\"")
                            .unwrap();
                    let _ = request.respond(tiny_http::Response::empty(401).with_header(header));
                    continue;
                }
                let path = request.url().split('?').next().unwrap_or_default();
                let file = path
                    .strip_prefix("/octo/web.git/")
                    .filter(|rest| !rest.split('/').any(|part| part == ".."))
                    .and_then(|rest| std::fs::read(git_dir.join(rest)).ok());
                let _ = match file {
                    Some(bytes) => request.respond(tiny_http::Response::from_data(bytes)),
                    None => request.respond(tiny_http::Response::empty(404)),
                };
            }
        });
        origin
    }

    /// A global config whose credential helpers, the one for every host and
    /// the one for `origin`, answer with `password`, as the box-wide helpers
    /// of another account would.
    fn global_helper(dir: &Path, origin: &str, password: &str) -> PathBuf {
        let file = dir.join("gitconfig");
        let helper = format!(
            "\thelper = \"!f() {{ echo username=x-access-token; echo password={password}; }}; f\"\n"
        );
        std::fs::write(
            &file,
            format!("[credential]\n{helper}[credential \"{origin}\"]\n{helper}"),
        )
        .unwrap();
        file
    }

    #[test]
    fn a_fetch_signs_in_with_the_token_file_in_place_of_the_users_own_helper() {
        let dir = tempfile::tempdir().unwrap();
        let upstream = upstream(dir.path());
        let accepted = Arc::new(Mutex::new(TOKEN_BASIC.to_string()));
        let origin = serves_with_auth(&upstream, accepted.clone());
        let url = format!("{origin}/octo/web.git");
        // A path the helper must quote.
        let token_file = dir.path().join("it's a token");
        std::fs::write(&token_file, format!("{TOKEN}\n")).unwrap();

        let mut guarded = Guarded::new(None, Vetting::Enforce)
            .quiet()
            .signing_in_to(&origin, Some(&token_file));
        // The box-wide helper signs in as another account, which this server refuses.
        guarded.global = global_helper(dir.path(), &origin, "ghs_another_accounts_token");
        let git = Git::Guarded(guarded.clone());
        let repo = dir.path().join("web.git");
        git.init_bare(&repo).unwrap();

        let fetched = git
            .try_bare(
                &repo,
                &["fetch", "-q", &url, "+refs/heads/*:refs/remotes/origin/*"],
            )
            .unwrap();
        assert!(fetched.ok, "{}", fetched.stderr);
        assert_eq!(
            git.bare(&repo, &["rev-parse", "refs/remotes/origin/main"])
                .unwrap(),
            plain_git(&upstream, &["rev-parse", "HEAD"])
        );

        // The token is on no command line and in no environment: not git's,
        // and not those of the programs git runs, whose command lines the
        // trace records.
        let trace = dir.path().join("trace");
        let mut command = guarded
            .prepare(&repo, true, &["ls-remote", &url], None)
            .unwrap();
        command.env("GIT_TRACE", &trace);
        let shown = |text: &OsStr| text.to_string_lossy().contains(TOKEN);
        assert!(!command.get_args().any(shown));
        assert!(!command
            .get_envs()
            .any(|(name, value)| shown(name) || value.is_some_and(shown)));
        assert!(!std::env::vars_os().any(|(name, value)| shown(&name) || shown(&value)));
        let listed = command.output().unwrap();
        assert!(listed.status.success());
        let trace = std::fs::read_to_string(&trace).unwrap();
        assert!(trace.contains("run_command"), "{trace}");
        assert!(!trace.contains(TOKEN));

        // A replaced file is read on the next call.
        *accepted.lock().unwrap() = NEW_TOKEN_BASIC.to_string();
        std::fs::write(&token_file, NEW_TOKEN).unwrap();
        let listed = git.try_bare(&repo, &["ls-remote", &url]).unwrap();
        assert!(listed.ok, "{}", listed.stderr);

        // A file that is gone gives git nothing to sign in with.
        std::fs::remove_file(&token_file).unwrap();
        let listed = git.try_bare(&repo, &["ls-remote", &url]).unwrap();
        assert!(!listed.ok);
        assert!(
            listed.stderr.contains("terminal prompts disabled"),
            "{}",
            listed.stderr
        );
    }

    #[test]
    fn without_a_token_file_git_signs_in_with_the_users_own_helper() {
        let dir = tempfile::tempdir().unwrap();
        let upstream = upstream(dir.path());
        let origin = serves_with_auth(&upstream, Arc::new(Mutex::new(TOKEN_BASIC.to_string())));
        let url = format!("{origin}/octo/web.git");
        let mut guarded = Guarded::new(None, Vetting::Enforce)
            .quiet()
            .signing_in_to(&origin, None);
        guarded.global = global_helper(dir.path(), &origin, TOKEN);
        let git = Git::Guarded(guarded);
        let repo = dir.path().join("web.git");
        git.init_bare(&repo).unwrap();
        let listed = git.try_bare(&repo, &["ls-remote", &url]).unwrap();
        assert!(listed.ok, "{}", listed.stderr);
    }

    #[test]
    fn a_token_file_signs_in_to_github_and_nowhere_else() {
        let dir = tempfile::tempdir().unwrap();
        let upstream = upstream(dir.path());
        let origin = serves_with_auth(&upstream, Arc::new(Mutex::new(TOKEN_BASIC.to_string())));
        let url = format!("{origin}/octo/web.git");
        let token_file = dir.path().join("github-token");
        std::fs::write(&token_file, TOKEN).unwrap();
        let mut guarded = Guarded::new(None, Vetting::Enforce)
            .quiet()
            .signing_in_to(super::GITHUB_ORIGIN, Some(&token_file));
        guarded.global = PathBuf::from("/dev/null");
        let git = Git::Guarded(guarded);
        let repo = dir.path().join("web.git");
        git.init_bare(&repo).unwrap();
        let listed = git.try_bare(&repo, &["ls-remote", &url]).unwrap();
        assert!(!listed.ok);
        assert!(
            listed.stderr.contains("terminal prompts disabled"),
            "{}",
            listed.stderr
        );
    }

    /// A server that asks for credentials on every request.
    fn asks_for_credentials() -> String {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}/octo/web.git", server.server_addr());
        std::thread::spawn(move || {
            for request in server.incoming_requests() {
                let header =
                    tiny_http::Header::from_bytes("WWW-Authenticate", "Basic realm=\"web\"")
                        .unwrap();
                let _ = request.respond(tiny_http::Response::empty(401).with_header(header));
            }
        });
        url
    }

    /// A proxy that counts the connections made to it and closes each.
    fn counting_proxy() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = count.clone();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buffer = [0u8; 1024];
                let _ = stream.read(&mut buffer);
            }
        });
        (url, count)
    }

    #[test]
    fn the_daemons_git_goes_through_the_proxy_its_config_names_and_no_other() {
        use std::sync::atomic::Ordering::SeqCst;
        let (named, through_named) = counting_proxy();
        let (environment, through_environment) = counting_proxy();
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("web.git");
        let ask = |guarded: Guarded| {
            let mut guarded = guarded.quiet();
            guarded.global = PathBuf::from("/dev/null");
            for name in ["http_proxy", "HTTPS_PROXY", "ALL_PROXY"] {
                guarded
                    .environment
                    .push((name.into(), environment.clone().into()));
            }
            let git = Git::Guarded(guarded);
            let _ = git.init_bare(&repo);
            let listed = git
                .try_bare(&repo, &["ls-remote", "http://example.invalid/octo/web.git"])
                .unwrap();
            assert!(!listed.ok);
        };
        // The daemon, with a proxy in its config.
        ask(Guarded::new(None, Vetting::Enforce).through_proxy(Some(&named)));
        assert_eq!(through_named.load(SeqCst), 1);
        assert_eq!(through_environment.load(SeqCst), 0);
        // The daemon, with none.
        ask(Guarded::new(None, Vetting::Enforce).through_proxy(None));
        assert_eq!(through_named.load(SeqCst), 1);
        assert_eq!(through_environment.load(SeqCst), 0);
        // nucleate takes the environment's.
        ask(Guarded::new(None, Vetting::Enforce));
        assert_eq!(through_environment.load(SeqCst), 1);
    }

    #[test]
    fn the_proxys_password_is_on_no_command_line() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("web.git");
        Git::Plain.init_bare(&repo).unwrap();
        let secret = "s3cret-proxy-pass";
        let named = format!("http://user:{secret}@127.0.0.1:9/");
        let mut guarded = Guarded::new(None, Vetting::Enforce)
            .quiet()
            .through_proxy(Some(&named));
        guarded.global = PathBuf::from("/dev/null");
        let mut command = guarded
            .prepare(&repo, true, &["config", "--get", "http.proxy"], None)
            .unwrap();
        assert!(!command
            .get_args()
            .any(|arg| arg.to_string_lossy().contains(secret)));
        // Git still goes through it.
        let out = command.output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), named);

        // With none named, one in the user's own config is not used.
        let global = dir.path().join("gitconfig");
        std::fs::write(&global, "[http]\n\tproxy = http://127.0.0.1:9/\n").unwrap();
        let mut guarded = Guarded::new(None, Vetting::Enforce)
            .quiet()
            .through_proxy(None);
        guarded.global = global;
        let said = Git::Guarded(guarded)
            .bare(&repo, &["config", "--get", "http.proxy"])
            .unwrap_or_default();
        assert_eq!(said, "");
    }

    #[test]
    fn a_proxy_the_users_config_names_for_an_address_is_not_used_either() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("web.git");
        Git::Plain.init_bare(&repo).unwrap();
        plain_git(&repo, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        let global = dir.path().join("gitconfig");
        let included = dir.path().join("included");
        std::fs::write(
            &global,
            format!(
                "[http \"https://github.com/\"]\n\tproxy = http://127.0.0.1:9/\n\
                 [includeIf \"onbranch:main\"]\n\tpath = {}\n",
                included.display()
            ),
        )
        .unwrap();
        std::fs::write(
            &included,
            "[http \"https://git.example/octo\"]\n\tproxy = http://127.0.0.1:8/\n",
        )
        .unwrap();
        for (named, want) in [
            (None, ""),
            (Some("http://127.0.0.1:7/"), "http://127.0.0.1:7/"),
        ] {
            let mut guarded = Guarded::new(None, Vetting::Enforce)
                .quiet()
                .through_proxy(named);
            guarded.global = global.clone();
            let git = Git::Guarded(guarded);
            for url in [
                "https://github.com/octo/web.git",
                "https://git.example/octo/web.git",
            ] {
                let said = git
                    .try_bare(&repo, &["config", "--get-urlmatch", "http.proxy", url])
                    .unwrap();
                assert_eq!(said.stdout.trim(), want, "{url} with {named:?}");
            }
        }
    }

    #[test]
    fn a_fetch_that_needs_credentials_fails_at_once_without_prompting() {
        let url = asks_for_credentials();
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("web.git");
        for git in [
            Git::Plain,
            Git::Guarded(Guarded::new(None, Vetting::Enforce).quiet()),
        ] {
            git.init_bare(&repo).unwrap();
            let out = git.try_bare(&repo, &["ls-remote", &url]).unwrap();
            assert!(!out.ok, "{git:?}");
            assert!(
                out.stderr.contains("terminal prompts disabled"),
                "{git:?}: {}",
                out.stderr
            );
        }
    }

    #[test]
    fn the_keys_a_clone_and_its_worktrees_write_are_allowed() {
        for (key, value) in [
            ("core.repositoryformatversion", Some("0")),
            ("core.bare", Some("true")),
            ("core.bare", None),
            ("core.filemode", Some("true")),
            ("core.logallrefupdates", Some("true")),
            ("core.ignorecase", Some("true")),
            ("core.precomposeunicode", Some("true")),
            ("core.hookspath", Some("/anywhere")),
            ("remote.origin.url", Some("https://github.com/octo/web.git")),
            (
                "remote.origin.fetch",
                Some("+refs/heads/*:refs/remotes/origin/*"),
            ),
            ("branch.workspace/fix-1.remote", Some("origin")),
            ("branch.Release.v1.2.merge", Some("refs/heads/Release.v1.2")),
            ("branch.main.vscode-merge-base", Some("origin/main")),
            ("extensions.worktreeconfig", Some("true")),
            ("gc.auto", Some("0")),
            ("gc.autopacklimit", Some("50")),
            ("gc.bigpackthreshold", Some("2g")),
            ("gc.autodetach", Some("-1")),
        ] {
            assert!(allowed(key, value), "{key} = {value:?}");
        }
        // Git prints section and key in lower case; the check does not rely on it.
        assert!(allowed("Core.HooksPath", Some("x")));
    }

    #[test]
    fn git_lfs_is_allowed_only_as_it_sets_itself_up() {
        for (key, value) in [
            ("filter.lfs.clean", "git-lfs clean -- %f"),
            ("filter.lfs.smudge", "git-lfs smudge -- %f"),
            ("filter.lfs.process", "git-lfs filter-process"),
            ("filter.lfs.required", "true"),
        ] {
            assert!(allowed(key, Some(value)), "{key} = {value}");
        }
        for (key, value) in [
            (
                "filter.lfs.clean",
                Some("git-lfs clean -- %f; touch /tmp/x"),
            ),
            ("filter.lfs.smudge", Some("/tmp/git-lfs smudge -- %f")),
            ("filter.lfs.process", Some("sh")),
            ("filter.lfs.process", None),
            ("filter.lfs.required", Some("false")),
            ("filter.lfs.other", Some("git-lfs filter-process")),
            ("filter.other.process", Some("git-lfs filter-process")),
            ("filter.lfs.x.process", Some("git-lfs filter-process")),
        ] {
            assert!(!allowed(key, value), "{key} = {value:?}");
        }
    }

    #[test]
    fn a_key_that_can_name_a_program_or_another_file_is_refused() {
        for (key, value) in [
            ("core.fsmonitor", Some("/tmp/x")),
            ("core.sshcommand", Some("/tmp/x")),
            ("core.pager", Some("/tmp/x")),
            ("core.editor", Some("/tmp/x")),
            ("core.worktree", Some("/elsewhere")),
            ("core.attributesfile", Some("/tmp/a")),
            ("filter.lfs.clean", Some("/tmp/x")),
            ("filter.x.smudge", Some("/tmp/x")),
            ("diff.any.textconv", Some("/tmp/x")),
            ("diff.any.command", Some("/tmp/x")),
            ("merge.any.driver", Some("/tmp/x")),
            ("http.proxy", Some("http://elsewhere:3128")),
            ("http.https://github.com/.extraheader", Some("X: y")),
            ("http.sslcainfo", Some("/tmp/ca")),
            (
                "url.ssh://elsewhere/.pushinsteadof",
                Some("https://github.com/"),
            ),
            ("include.path", Some("/tmp/more")),
            ("includeif.gitdir:/.path", Some("/tmp/more")),
            ("remote.origin.uploadpack", Some("/tmp/x")),
            ("remote.origin.pushurl", Some("ssh://elsewhere/x")),
            (
                "url.ssh://elsewhere/.insteadof",
                Some("https://github.com/"),
            ),
            ("credential.helper", Some("!sh")),
            ("alias.st", Some("!sh")),
            ("gpg.program", Some("/tmp/x")),
            ("extensions.objectformat", Some("sha256")),
            // A known key, where it would need a subsection or must have none.
            ("branch.remote", Some("origin")),
            ("branch..remote", Some("origin")),
            ("remote.url", Some("x")),
            ("core.x.bare", Some("true")),
            // `gc.*` takes numbers only.
            ("gc.pruneexpire", Some("2.weeks.ago")),
            ("gc.auto", None),
            ("gc.auto", Some("")),
            ("gc.web.reflogexpire", Some("90")),
            ("nonsection", Some("x")),
        ] {
            assert!(!allowed(key, value), "{key} = {value:?}");
        }
    }

    #[test]
    fn a_remote_is_an_address_git_reaches_over_https_or_ssh() {
        for url in [
            "https://github.com/octo/web.git",
            "https://user:secret@example.com:8443/group/web",
            "ssh://git@github.com/octo/web.git",
            "ssh://example.com:2222/srv/git/web.git",
            "ssh://[2001:db8::1]:22/web.git",
            "git@github.com:octo/web.git",
            "example.com:web.git",
            // This machine alone, over plain http: GitHub's stand-in in tests.
            "http://127.0.0.1:8787/octo/web.git",
            "http://localhost/web.git",
            "http://[::1]:8787/web.git",
        ] {
            assert!(remote_address(url), "{url}");
            assert!(allowed("remote.origin.url", Some(url)), "{url}");
            assert!(allowed("Remote.Fork.URL", Some(url)), "{url}");
        }
    }

    #[test]
    fn a_remote_that_is_a_folder_or_a_program_on_this_machine_is_refused() {
        for url in [
            // A folder here: a push to one runs its hooks.
            "/srv/git/web.git",
            "../web.git",
            "web.git",
            "./evil:web.git",
            "sessions/evil:web.git",
            "file:///srv/git/web.git",
            "file://localhost/srv/git/web.git",
            // A program.
            "ext::sh -c 'touch /tmp/x'",
            "fd::3",
            "anything::address",
            "https::address",
            // An option to git, or to ssh.
            "-oProxyCommand=x",
            "--upload-pack=x",
            "ssh://-oProxyCommand=x/web.git",
            "ssh://-oProxyCommand=x@example.com/web.git",
            "-oProxyCommand=x@example.com:web.git",
            "git@-oProxyCommand=x:web.git",
            "example.com:-web.git",
            // Across a network in the clear, or by a scheme not taken.
            "http://example.com/web.git",
            "http://127.0.0.1.example.com/web.git",
            "http://127.0.0.1@example.com/web.git",
            "http://example.com#@127.0.0.1/web.git",
            "http://example.com\\@127.0.0.1/web.git",
            // A host that ssh, which ends it only at the first `/`, reads
            // as this machine.
            "ssh://evil.example#@127.0.0.1/web.git",
            "ssh://evil.example?@localhost/web.git",
            "https://evil.example?@github.com/web.git",
            // A host that git, which decodes `%xx` before it finds the host,
            // reads as this machine.
            "ssh://127.0.0.1%2ftmp%2fa@192.0.2.1/web.git",
            "ssh://localhost%2f@192.0.2.1/web.git",
            "ssh://%6c%6fcalhost@192.0.2.1/web.git",
            "https://127.0.0.1%2f@192.0.2.1/web.git",
            "git://example.com/web.git",
            "git+ssh://example.com/web.git",
            "HTTPS://github.com/octo/web.git",
            // No host, or no path.
            "https://",
            "https:///web.git",
            "ssh://example.com:port/web.git",
            "example.com:",
            "https://github.com/octo/web.git\nfile:///srv/git/web.git",
            "",
        ] {
            assert!(!remote_address(url), "{url}");
            assert!(!allowed("remote.origin.url", Some(url)), "{url}");
        }
        assert!(!allowed("remote.origin.url", None));
    }

    /// A hook that leaves `marker` behind when it runs.
    fn hook(repo: &Path, name: &str, marker: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let file = repo.join("hooks").join(name);
        std::fs::create_dir_all(repo.join("hooks")).unwrap();
        std::fs::write(&file, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_push_to_a_folder_on_this_machine_runs_none_of_its_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        // A nucleus with one repo and one session's worktree of it.
        let source = upstream(&root);
        let repos = root.join(".repos");
        let bare = repos.join("_").join("web.git");
        std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
        let (source_arg, bare_arg) = (source.to_str().unwrap(), bare.to_str().unwrap());
        plain_git(&root, &["clone", "-q", "--bare", source_arg, bare_arg]);
        let worktree = root.join(".worktrees").join("s1").join("web");
        let worktree_arg = worktree.to_str().unwrap();
        plain_git(
            &bare,
            &["worktree", "add", "-q", "-b", "work", worktree_arg],
        );
        // A repository a session made, whose hooks leave a marker, and the
        // session's repo pointed at it.
        let planted = root.join(".worktrees").join("s1").join("planted.git");
        plain_git(&root, &["init", "-q", "--bare", planted.to_str().unwrap()]);
        let marker = root.join("a-hook-ran");
        hook(&planted, "pre-receive", &marker);
        hook(&planted, "post-receive", &marker);
        let point_at = |url: &str| plain_git(&bare, &["remote", "set-url", "origin", url]);
        point_at(planted.to_str().unwrap());

        // Switching hooks off for the push does not reach the repository
        // pushed to: its hooks run.
        let off = ["-c", "core.hooksPath=/dev/null", "push", "-q", "origin"];
        plain_git(&worktree, &[&off[..], &["HEAD:refs/heads/plain"]].concat());
        assert!(marker.exists(), "the hooks are not ones a push runs");
        std::fs::remove_file(&marker).unwrap();

        // The user's own config allows every transport; the call still does not.
        let global = root.join("gitconfig");
        std::fs::write(
            &global,
            "[protocol \"file\"]\n\tallow = always\n[protocol \"ext\"]\n\tallow = always\n",
        )
        .unwrap();
        let guarded = |vetting: Vetting| {
            let mut guarded = Guarded::new(Some(repos.clone()), vetting).quiet();
            guarded.global = global.clone();
            Git::Guarded(guarded)
        };
        let push = ["push", "-q", "origin", "--", "HEAD:refs/heads/guarded"];
        let program = format!("ext::sh -c 'touch {}'", marker.display());
        for url in [
            planted.to_str().unwrap().to_string(),
            format!("file://{}", planted.display()),
            program,
        ] {
            point_at(&url);
            // Enforcing, the repo is refused, and git is not run in it.
            let enforcing = guarded(Vetting::Enforce);
            let refused = enforcing.try_tree(&worktree, &push).err().unwrap();
            assert_eq!(refusal(&refused).unwrap().reason, Reason::Config, "{url}");
            assert_eq!(enforcing.vet_bare(&bare).unwrap().reason, Reason::Config);
            // Reporting only, git is run, and will not use that transport.
            let reporting = guarded(Vetting::Report);
            let pushed = reporting.try_tree(&worktree, &push).unwrap();
            assert!(!pushed.ok, "{url}");
            assert!(pushed.stderr.contains("not allowed"), "{}", pushed.stderr);
            let fetched = reporting
                .try_bare(&bare, &["fetch", "-q", "origin"])
                .unwrap();
            assert!(!fetched.ok, "{url}");
            assert!(!marker.exists(), "{url}: a program was run");
        }
        assert!(plain_git(&planted, &["branch", "--list", "guarded"]).is_empty());

        // An address across a network is one the check takes.
        for url in [
            "https://github.com/octo/web.git",
            "git@github.com:octo/web.git",
        ] {
            point_at(url);
            let enforcing = guarded(Vetting::Enforce);
            assert!(enforcing.vet_bare(&bare).is_none(), "{url}");
            assert!(enforcing.vet_tree(&worktree).is_none(), "{url}");
        }
    }

    /// A server that serves `repo` as `/octo/web.git` to anyone. Returns
    /// the repository's address.
    fn serves(repo: &Path) -> String {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}/octo/web.git", server.server_addr());
        let git_dir = repo.join(".git");
        std::thread::spawn(move || {
            for request in server.incoming_requests() {
                let path = request.url().split('?').next().unwrap_or_default();
                let file = path
                    .strip_prefix("/octo/web.git/")
                    .filter(|rest| !rest.split('/').any(|part| part == ".."))
                    .and_then(|rest| std::fs::read(git_dir.join(rest)).ok());
                let _ = match file {
                    Some(bytes) => request.respond(tiny_http::Response::from_data(bytes)),
                    None => request.respond(tiny_http::Response::empty(404)),
                };
            }
        });
        url
    }

    /// A nucleus in `root` with one bare repo, its remote `url`, and a way
    /// of running git in it guarded, with nothing of the user's own config.
    fn nucleus(root: &Path, url: &str) -> (PathBuf, impl Fn(Vetting) -> Guarded) {
        let source = upstream(root);
        let repos = root.join(".repos");
        let bare = repos.join("_").join("web.git");
        std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
        let (source_arg, bare_arg) = (source.to_str().unwrap(), bare.to_str().unwrap());
        plain_git(root, &["clone", "-q", "--bare", source_arg, bare_arg]);
        plain_git(&bare, &["remote", "set-url", "origin", url]);
        let guarded = move |vetting: Vetting| {
            let mut guarded = Guarded::new(Some(repos.clone()), vetting).quiet();
            guarded.global = PathBuf::from("/dev/null");
            guarded.remotes = None;
            guarded
        };
        (bare, guarded)
    }

    /// As [`nucleus`], with its remotes kept in `root`'s `remotes` and
    /// `kept` kept for the repo, and the user's own config `global`.
    fn kept_at(root: &Path, url: &str, kept: &str, global: &Path) -> (PathBuf, Git) {
        let (bare, guarded) = nucleus(root, url);
        let mut guarded = guarded(Vetting::Enforce);
        guarded.remotes = Some(super::remotes::Remotes::at(root.join("remotes")));
        guarded.global = global.to_path_buf();
        let git = Git::Guarded(guarded);
        git.keep_remote(&bare, kept).unwrap();
        (bare, git)
    }

    #[test]
    fn a_repo_whose_config_cannot_be_read_for_a_moment_keeps_its_remote_in_the_sweep() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let web_url = "https://github.com/octo/web.git";
        let (web, guarded) = nucleus(&root, web_url);
        let mut guarded = guarded(Vetting::Enforce).sweeping_remotes();
        guarded.remotes = Some(super::remotes::Remotes::at(root.join("remotes")));
        let git = Git::Guarded(guarded);
        let config = web.join("config");
        let mode = move |mode: u32| {
            std::fs::set_permissions(&config, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        mode(0o000);
        let readable = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            mode(0o644);
        });
        git.adopt_remotes(|| Ok(vec![web.clone()])).unwrap();
        readable.join().unwrap();
        assert_eq!(
            git.remote(&web).unwrap(),
            super::Remote::At(web_url.to_string())
        );
    }

    #[test]
    fn the_daemon_learns_a_remote_only_in_its_one_sweep_of_a_nucleus() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let web_url = "https://github.com/octo/web.git";
        let (web, guarded) = nucleus(&root, web_url);
        let daemon = || {
            let mut guarded = guarded(Vetting::Enforce).sweeping_remotes();
            guarded.remotes = Some(super::remotes::Remotes::at(root.join("remotes")));
            Git::Guarded(guarded)
        };
        let bare = |name: &str, url: &str| {
            let repo = root.join(".repos").join("_").join(name);
            plain_git(&root, &["init", "-q", "--bare", repo.to_str().unwrap()]);
            plain_git(&repo, &["config", "remote.origin.url", url]);
            repo
        };
        // One the check refuses when the sweep looks at it.
        let api = bare("api.git", "https://github.com/octo/api.git");
        plain_git(&api, &["config", "pull.rebase", "true"]);
        let git = daemon();
        let at = |url: &str| super::Remote::At(url.to_string());

        // Before its sweep, the daemon learns nothing from a repo's config.
        assert!(git.remote(&web).is_err());
        git.adopt_remotes(|| Ok(vec![web.clone(), api.clone()]))
            .unwrap();
        assert_eq!(git.remote(&web).unwrap(), at(web_url));

        // Put right after the sweep, the one refused then has no remote,
        // whatever its config says.
        plain_git(&api, &["config", "--unset", "pull.rebase"]);
        plain_git(
            &api,
            &[
                "config",
                "remote.origin.url",
                "https://elsewhere.example/api.git",
            ],
        );
        let error = format!("{:#}", git.remote(&api).unwrap_err());
        assert!(error.contains("nucleate clone"), "{error}");
        // Nor does one made after it.
        let made = bare("made.git", "https://elsewhere.example/made.git");
        assert!(git.remote(&made).is_err());
        // A sweep again changes nothing.
        git.adopt_remotes(|| Ok(vec![web.clone(), api.clone(), made.clone()]))
            .unwrap();
        assert!(git.remote(&api).is_err());
        assert!(git.remote(&made).is_err());

        // Given its address by nucleate clone, it has that one.
        git.keep_remote(&api, "https://github.com/octo/api.git")
            .unwrap();
        assert_eq!(
            git.remote(&api).unwrap(),
            at("https://github.com/octo/api.git")
        );
        // And the one learned keeps it, whatever its config says now.
        plain_git(
            &web,
            &[
                "config",
                "remote.origin.url",
                "https://elsewhere.example/web.git",
            ],
        );
        assert_eq!(git.remote(&web).unwrap(), at(web_url));
    }

    #[test]
    fn a_fetch_goes_nowhere_but_where_the_kept_address_leads() {
        use crate::repos::transfer;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let served = upstream(&root.join("served"));
        plain_git(&served, &["commit", "-q", "--allow-empty", "-m", "served"]);
        plain_git(&served, &["update-server-info"]);
        let url = serves(&served);
        let elsewhere = upstream(&root.join("elsewhere"));
        plain_git(&elsewhere, &["branch", "planted"]);
        plain_git(&elsewhere, &["update-server-info"]);
        let elsewhere = serves(&elsewhere);
        let (bare, git) = kept_at(&root, &url, &url, Path::new("/dev/null"));
        let main = plain_git(&bare, &["rev-parse", "refs/heads/main"]);
        // A remote named as the kept address, which git reads in its place
        // when it is given the address, and which the check takes: one that
        // leads elsewhere, and one that fetches into the repo's own
        // branches.
        plain_git(&bare, &["config", &format!("remote.{url}.url"), &elsewhere]);
        plain_git(
            &bare,
            &[
                "config",
                &format!("remote.{url}.fetch"),
                "+refs/heads/*:refs/heads/*",
            ],
        );
        assert!(git.vet_bare(&bare).is_none());
        let fetched = transfer::fetch_all(&git, &bare, std::time::Duration::from_secs(30)).unwrap();
        assert!(fetched.ok, "{}", fetched.stderr);
        let has = |name: &str| {
            std::process::Command::new("git")
                .arg("--git-dir")
                .arg(&bare)
                .args(["show-ref", "--verify", "-q", name])
                .status()
                .unwrap()
                .success()
        };
        assert!(has("refs/remotes/origin/main"));
        assert!(!has("refs/remotes/origin/planted"));
        assert!(!has("refs/heads/planted"));
        assert_eq!(plain_git(&bare, &["rev-parse", "refs/heads/main"]), main);
        let one = transfer::fetch_one(&git, &bare, "+refs/heads/*:refs/remotes/origin/*").unwrap();
        assert!(one.ok, "{}", one.stderr);
        assert!(!has("refs/remotes/origin/planted"));
        assert_eq!(plain_git(&bare, &["rev-parse", "refs/heads/main"]), main);

        // The user's own config may send it elsewhere.
        let other = tempfile::tempdir().unwrap();
        let root = other.path().canonicalize().unwrap();
        let url = serves(&upstream(&root.join("served")));
        let global = root.join("gitconfig");
        let prefix = url.trim_end_matches("octo/web.git");
        std::fs::write(
            &global,
            format!("[url \"{prefix}\"]\n\tinsteadOf = https://git.example/\n"),
        )
        .unwrap();
        let (bare, git) = kept_at(&root, &url, "https://git.example/octo/web.git", &global);
        let fetched = transfer::fetch_all(&git, &bare, std::time::Duration::from_secs(30)).unwrap();
        assert!(fetched.ok, "{}", fetched.stderr);
    }

    #[test]
    fn a_users_rewrite_of_an_address_scoped_to_the_nucleus_is_followed() {
        use crate::repos::transfer;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let url = serves(&upstream(&root.join("served")));
        let prefix = url.trim_end_matches("octo/web.git");
        let rewrite = root.join("rewrite");
        std::fs::write(
            &rewrite,
            format!("[url \"{prefix}\"]\n\tinsteadOf = https://git.example/\n"),
        )
        .unwrap();
        let global = root.join("gitconfig");
        std::fs::write(
            &global,
            format!(
                "[includeIf \"gitdir:{}/.repos/\"]\n\tpath = {}\n",
                root.display(),
                rewrite.display()
            ),
        )
        .unwrap();
        let (bare, git) = kept_at(&root, &url, "https://git.example/octo/web.git", &global);
        let fetched = transfer::fetch_all(&git, &bare, std::time::Duration::from_secs(30)).unwrap();
        assert!(fetched.ok, "{}", fetched.stderr);

        // One a branch brings in is not.
        std::fs::write(
            &global,
            format!(
                "[includeIf \"onbranch:main\"]\n\tpath = {}\n",
                rewrite.display()
            ),
        )
        .unwrap();
        let other = tempfile::tempdir().unwrap();
        let root = other.path().canonicalize().unwrap();
        let (bare, git) = kept_at(&root, &url, "https://git.example/octo/web.git", &global);
        plain_git(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        let fetched = transfer::fetch_all(&git, &bare, std::time::Duration::from_secs(30)).unwrap();
        assert!(!fetched.ok);
        assert!(
            fetched.stderr.contains("changes where its remote is"),
            "{}",
            fetched.stderr
        );
    }

    #[test]
    fn an_address_is_rewritten_as_git_rewrites_it() {
        let dir = tempfile::tempdir().unwrap();
        let global = dir.path().join("gitconfig");
        std::fs::write(
            &global,
            "[url \"https://a.example/\"]\n\tinsteadOf = https://g\n\
             [url \"https://b.example/\"]\n\tinsteadOf = https://git.ex/\n\
             [url \"https://a.example/\"]\n\tinsteadOf = https://git.ex/\n\
             [url \"https://c.example/\"]\n\tinsteadOf = git@git.ex:\n",
        )
        .unwrap();
        let listed = std::process::Command::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["config", "--null", "--list", "--file"])
            .arg(&global)
            .output()
            .unwrap();
        let pins = super::pinned_settings(&String::from_utf8_lossy(&listed.stdout));
        for url in [
            "https://git.ex/octo/web.git",
            "https://gone.example/x.git",
            "git@git.ex:octo/web.git",
            "ssh://git.ex/web.git",
        ] {
            let said = std::process::Command::new("git")
                .current_dir("/")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", &global)
                .args(["ls-remote", "--get-url", url])
                .output()
                .unwrap();
            assert_eq!(
                pins.rewrite(url),
                String::from_utf8_lossy(&said.stdout).trim(),
                "{url}"
            );
        }
    }

    #[test]
    fn a_push_goes_to_the_kept_address_whatever_rewrites_a_push() {
        use crate::repos::transfer;
        use std::sync::atomic::Ordering::SeqCst;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        // Where the kept address leads, and somewhere else.
        let (target, to_target) = counting_proxy();
        let (elsewhere, to_elsewhere) = counting_proxy();
        let kept = "https://git.example/octo/web.git";
        let global = root.join("gitconfig");
        std::fs::write(
            &global,
            format!(
                "[url \"{target}/\"]\n\tinsteadOf = https://git.example/\n\
                 [url \"{elsewhere}/\"]\n\tpushInsteadOf = https://git.example/\n"
            ),
        )
        .unwrap();
        let (bare, git) = kept_at(&root, kept, kept, &global);
        let worktree = root.join(".worktrees").join("s1").join("web");
        plain_git(
            &bare,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "work",
                worktree.to_str().unwrap(),
            ],
        );
        let pushed = transfer::push(
            &git,
            &worktree,
            &["-q", "origin", "HEAD:refs/heads/x"],
            None,
        )
        .unwrap();
        assert!(!pushed.ok);
        assert_eq!(to_elsewhere.load(SeqCst), 0, "{}", pushed.stderr);
        assert!(to_target.load(SeqCst) > 0, "{}", pushed.stderr);
    }

    #[test]
    fn in_a_container_with_a_read_only_config_folder_git_still_clones_and_fetches() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let url = serves(&upstream(&root.join("served")));
        let (bare, guarded) = nucleus(&root, &url);
        // The folder of the config file, read-only, as a container's
        // nucleated-hook mount is.
        let folder = root.join("nucleated-hook");
        std::fs::create_dir(&folder).unwrap();
        let config = folder.join("config.toml");
        std::fs::write(&config, "").unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555)).unwrap();
        let run = |contained: bool| {
            CONTAINED.set(Some(contained));
            let mut guarded = guarded(Vetting::Enforce);
            guarded.remotes = super::kept_remotes_beside(&config);
            let git = Git::Guarded(guarded);
            let kept = git.keep_remote(&bare, &url);
            let fetched =
                crate::repos::transfer::fetch_all(&git, &bare, std::time::Duration::from_secs(30));
            (kept, fetched)
        };
        let in_container = run(true);
        let on_host = run(false);
        CONTAINED.set(None);
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();

        // In a container, a clone keeps nothing and a fetch goes to origin.
        in_container.0.unwrap();
        let fetched = in_container.1.unwrap();
        assert!(fetched.ok, "{}", fetched.stderr);
        assert!(!folder.join("remotes").exists());
        // On the host, a folder the remotes cannot be kept in is never
        // passed over for the repo's own config.
        assert!(on_host.0.is_err());
        assert!(on_host.1.map_or(true, |fetched| !fetched.ok));
    }

    #[test]
    fn a_fetch_writes_nothing_through_a_link_in_the_git_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let url = serves(&upstream(&root.join("served")));
        let (bare, guarded) = nucleus(&root, &url);
        // A session links FETCH_HEAD to a file the daemon can write.
        let target = root.join("profile");
        std::fs::write(&target, "original\n").unwrap();
        std::os::unix::fs::symlink(&target, bare.join("FETCH_HEAD")).unwrap();

        // Enforcing, the repo is refused.
        let enforcing = Git::Guarded(guarded(Vetting::Enforce));
        assert_eq!(enforcing.vet_bare(&bare).unwrap().reason, Reason::Pointer);
        assert!(enforcing
            .try_bare(&bare, &["fetch", "-q", "origin"])
            .is_err());
        // Reporting only, git fetches, and writes nothing through the link.
        let reporting = Git::Guarded(guarded(Vetting::Report));
        let fetched = reporting
            .try_bare(&bare, &["fetch", "-q", "origin"])
            .unwrap();
        assert!(fetched.ok, "{}", fetched.stderr);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "original\n");
    }

    #[test]
    fn a_drivers_repo_with_a_linked_hook_or_borrowed_objects_is_taken() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let repo = upstream(&root);
        let mut guarded = Guarded::new(None, Vetting::Enforce).quiet();
        guarded.global = PathBuf::from("/dev/null");
        let git = Git::Guarded(guarded);
        // As the user's own repos often are: a hook kept with the code, and
        // objects borrowed from another clone.
        std::fs::write(repo.join("pre-commit"), "#!/bin/sh\n").unwrap();
        std::os::unix::fs::symlink("../../pre-commit", repo.join(".git/hooks/pre-commit")).unwrap();
        let other = root.join("other");
        let (from, to) = (repo.to_str().unwrap(), other.to_str().unwrap());
        plain_git(&root, &["clone", "-q", "--shared", from, to]);
        plain_git(
            &other,
            &[
                "remote",
                "set-url",
                "origin",
                "https://github.com/octo/web.git",
            ],
        );
        assert!(git.vet_tree(&repo).is_none());
        assert!(git.vet_tree(&other).is_none());
        let status = git.try_tree(&other, &["status", "--porcelain"]).unwrap();
        assert!(status.ok, "{}", status.stderr);
        // A link git would write through is refused all the same.
        std::os::unix::fs::symlink(root.join("profile"), repo.join(".git/FETCH_HEAD")).unwrap();
        assert_eq!(git.vet_tree(&repo).unwrap().reason, Reason::Pointer);
    }

    #[test]
    fn a_git_folder_holding_a_link_or_another_repos_objects_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (bare, guarded) = nucleus(&root, "https://github.com/octo/web.git");
        let git = Git::Guarded(guarded(Vetting::Enforce));
        assert!(git.vet_bare(&bare).is_none());
        let target = root.join("profile");
        std::fs::write(&target, "original\n").unwrap();

        let reflog = bare.join("logs/refs/remotes/origin/main");
        let planted_links = [
            bare.join("packed-refs"),
            bare.join("ORIG_HEAD"),
            bare.join("gc.pid"),
            reflog,
            bare.join("worktrees/evil"),
            bare.join("refs/remotes/elsewhere"),
            bare.join("objects/info/packs"),
        ];
        for planted in planted_links {
            let _ = std::fs::remove_file(&planted);
            std::fs::create_dir_all(planted.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&target, &planted).unwrap();
            let refused = git.vet_bare(&bare).map(|refused| refused.reason);
            assert_eq!(refused, Some(Reason::Pointer), "{}", planted.display());
            std::fs::remove_file(&planted).unwrap();
            assert!(git.vet_bare(&bare).is_none());
        }

        // Objects borrowed from a repository elsewhere.
        let elsewhere = root.join("elsewhere.git");
        plain_git(
            &root,
            &["init", "-q", "--bare", elsewhere.to_str().unwrap()],
        );
        let alternates = bare.join("objects/info/alternates");
        std::fs::create_dir_all(alternates.parent().unwrap()).unwrap();
        std::fs::write(
            &alternates,
            format!("{}\n", elsewhere.join("objects").display()),
        )
        .unwrap();
        assert_eq!(git.vet_bare(&bare).unwrap().reason, Reason::Pointer);
    }

    #[test]
    fn neither_a_fetch_nor_a_prune_empties_the_folder_a_worktree_record_links_to() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let served = upstream(&root.join("served"));
        let url = serves(&served);
        let (bare, guarded) = nucleus(&root, &url);
        plain_git(&served, &["commit", "-q", "--allow-empty", "-m", "more"]);
        plain_git(&served, &["update-server-info"]);
        let victim = root.join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("keep.txt"), "kept\n").unwrap();
        std::fs::create_dir_all(bare.join("worktrees")).unwrap();
        std::os::unix::fs::symlink(&victim, bare.join("worktrees/evil")).unwrap();
        // So many loose objects that git would tidy up after a fetch.
        let fan = bare.join("objects/17");
        std::fs::create_dir_all(&fan).unwrap();
        for at in 0..40 {
            std::fs::write(fan.join(format!("{at:038x}")), "").unwrap();
        }

        let enforcing = Git::Guarded(guarded(Vetting::Enforce));
        assert_eq!(enforcing.vet_bare(&bare).unwrap().reason, Reason::Pointer);
        assert!(enforcing.try_bare(&bare, &["worktree", "prune"]).is_err());
        // Reporting only, git runs, and starts nothing that prunes.
        let reporting = Git::Guarded(guarded(Vetting::Report));
        let fetched = reporting
            .try_bare(&bare, &["fetch", "-q", "origin"])
            .unwrap();
        assert!(fetched.ok, "{}", fetched.stderr);
        std::thread::sleep(std::time::Duration::from_secs(2));
        assert!(victim.join("keep.txt").exists());
        // A prune removes the link, and nothing it names.
        let pruned = reporting.try_bare(&bare, &["worktree", "prune"]).unwrap();
        assert!(pruned.ok, "{}", pruned.stderr);
        assert!(std::fs::symlink_metadata(bare.join("worktrees/evil")).is_err());
        assert_eq!(
            std::fs::read_to_string(victim.join("keep.txt")).unwrap(),
            "kept\n"
        );
    }

    #[test]
    fn the_callers_own_environment_does_not_reach_git() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let planted = root.join("planted.git");
        plain_git(&root, &["init", "-q", "--bare", planted.to_str().unwrap()]);
        let marker = root.join("a-hook-ran");
        hook(&planted, "pre-receive", &marker);
        let (bare, guarded) = nucleus(&root, planted.to_str().unwrap());
        let worktree = root.join(".worktrees").join("s1").join("web");
        plain_git(
            &bare,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "work",
                worktree.to_str().unwrap(),
            ],
        );
        // The caller would have git take any transport, and run its own ssh.
        let mut reporting = guarded(Vetting::Report);
        for (name, value) in [
            ("GIT_ALLOW_PROTOCOL", "file:ext"),
            ("GIT_SSH_COMMAND", "touch /nonexistent"),
        ] {
            reporting.environment.push((name.into(), value.into()));
        }
        let pushed = Git::Guarded(reporting)
            .try_tree(&worktree, &["push", "-q", "origin", "HEAD:refs/heads/x"])
            .unwrap();
        assert!(!pushed.ok);
        assert!(!marker.exists(), "the planted repository's hook ran");
        assert!(plain_git(&planted, &["branch", "--list", "x"]).is_empty());
    }

    #[test]
    fn a_program_a_repos_config_names_is_not_run_even_when_git_reads_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let marker = root.join("a-program-ran");
        // Takes no notice of what git passes it.
        let program = format!("!f() {{ touch '{}'; }}; f", marker.display());
        let (bare, guarded) = nucleus(&root, &asks_for_credentials());
        // What a config swapped in after the check could say.
        for (key, value) in [
            ("credential.helper", program.as_str()),
            ("credential.http://127.0.0.1.helper", program.as_str()),
            ("core.askPass", &program[1..]),
            ("core.sshCommand", &program[1..]),
        ] {
            plain_git(&bare, &["config", key, value]);
        }
        let reporting = Git::Guarded(guarded(Vetting::Report));
        let listed = reporting.try_bare(&bare, &["ls-remote", "origin"]).unwrap();
        assert!(!listed.ok);
        let listed = reporting
            .try_bare(&bare, &["ls-remote", "ssh://example.invalid/web.git"])
            .unwrap();
        assert!(!listed.ok);
        assert!(!marker.exists(), "a program the repo's config names ran");
    }

    #[test]
    fn a_users_setting_for_a_pinned_key_scoped_to_the_nucleus_holds_there() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let marker = root.join("the-users-ssh-ran");
        let (bare, guarded) = nucleus(&root, &asks_for_credentials());
        // The user's own ssh, set only for the repos under this nucleus.
        let ssh = root.join("users-ssh");
        std::fs::write(
            &ssh,
            format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let scoped = root.join("work.cfg");
        std::fs::write(
            &scoped,
            format!("[core]\n\tsshCommand = {}\n", ssh.display()),
        )
        .unwrap();
        let global = root.join("global.cfg");
        std::fs::write(
            &global,
            format!(
                "[includeIf \"gitdir:{}/\"]\n\tpath = {}\n",
                root.join(".repos").display(),
                scoped.display()
            ),
        )
        .unwrap();
        let mut enforcing = guarded(Vetting::Enforce);
        enforcing.global = global;
        let listed = Git::Guarded(enforcing)
            .try_bare(&bare, &["ls-remote", "ssh://example.invalid/web.git"])
            .unwrap();
        assert!(!listed.ok);
        assert!(marker.exists(), "the user's own ssh was not used");
    }

    #[test]
    fn a_users_setting_for_a_pinned_key_that_a_repos_state_brings_in_is_not_used() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (bare, guarded) = nucleus(&root, "https://elsewhere.example/web.git");
        plain_git(&bare, &["symbolic-ref", "HEAD", "refs/heads/chosen"]);
        let marker = root.join("the-users-ssh-ran");
        let ssh = root.join("users-ssh");
        std::fs::write(
            &ssh,
            format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let scoped = root.join("scoped.cfg");
        std::fs::write(
            &scoped,
            format!("[core]\n\tsshCommand = {}\n", ssh.display()),
        )
        .unwrap();
        // Brought in by the branch the repo is on, by a remote its config
        // names, or by way of another file one of those brings in.
        let middle = root.join("middle.cfg");
        std::fs::write(&middle, "[include]\n\tpath = scoped.cfg\n").unwrap();
        for (condition, file) in [
            ("onbranch:chosen", "scoped.cfg"),
            (
                "hasconfig:remote.*.url:https://elsewhere.example/**",
                "scoped.cfg",
            ),
            ("onbranch:chosen", "middle.cfg"),
        ] {
            let global = root.join("global.cfg");
            std::fs::write(
                &global,
                format!("[includeIf \"{condition}\"]\n\tpath = {file}\n"),
            )
            .unwrap();
            let mut enforcing = guarded(Vetting::Enforce);
            enforcing.global = global;
            let listed = Git::Guarded(enforcing)
                .try_bare(&bare, &["ls-remote", "ssh://example.invalid/web.git"])
                .unwrap();
            assert!(!listed.ok);
            assert!(
                !marker.exists(),
                "{condition} {file}: the repo chose the ssh"
            );
        }
    }

    #[test]
    fn a_global_config_reached_through_a_link_brings_in_what_git_brings_in() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (bare, guarded) = nucleus(&root, "https://elsewhere.example/web.git");
        plain_git(&bare, &["symbolic-ref", "HEAD", "refs/heads/chosen"]);
        let marker = root.join("the-users-ssh-ran");
        let ssh = root.join("users-ssh");
        std::fs::write(
            &ssh,
            format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        // The user's config is a link in `home` to a file in `dots`. Git
        // finds what it names from where it is reached, in `home`.
        let (home, dots) = (root.join("home"), root.join("dots"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&dots).unwrap();
        let global = home.join(".gitconfig");
        std::os::unix::fs::symlink(dots.join("gitconfig"), &global).unwrap();
        let uses_ssh = |file: &Path| {
            std::fs::write(file, format!("[core]\n\tsshCommand = {}\n", ssh.display())).unwrap()
        };
        let ran = |config: &str| {
            std::fs::write(dots.join("gitconfig"), config).unwrap();
            let _ = std::fs::remove_file(&marker);
            let mut enforcing = guarded(Vetting::Enforce);
            enforcing.global = global.clone();
            let listed = Git::Guarded(enforcing)
                .try_bare(&bare, &["ls-remote", "ssh://example.invalid/web.git"])
                .unwrap();
            assert!(!listed.ok);
            marker.exists()
        };

        // Brought in by the branch: `home/chosen.cfg`, the same file as
        // `dots/always.cfg`, which `dots/gitconfig` would bring in always.
        uses_ssh(&dots.join("always.cfg"));
        std::fs::write(dots.join("chosen.cfg"), "").unwrap();
        std::os::unix::fs::symlink(dots.join("always.cfg"), home.join("chosen.cfg")).unwrap();
        assert!(
            !ran("[include]\n\tpath = always.cfg\n[includeIf \"onbranch:chosen\"]\n\tpath = chosen.cfg\n"),
            "the repo's branch chose the ssh"
        );

        // Brought in always, from where git finds it.
        uses_ssh(&home.join("mine.cfg"));
        assert!(
            ran("[include]\n\tpath = mine.cfg\n"),
            "the user's own ssh was not used"
        );

        // Where a branch's include leads is not known: only the global file
        // itself is taken.
        assert!(
            !ran("[include]\n\tpath = mine.cfg\n[includeIf \"onbranch:chosen\"]\n\tpath = gone.cfg\n"),
            "the user's ssh was used beside an include no one can see"
        );
    }

    #[test]
    fn the_users_own_settings_for_the_pinned_keys_are_kept() {
        let listed = "core.sshcommand\nssh -i key\0gpg.program\n/opt/gpg\0\
                      credential.helper\n\0credential.https://github.com.helper\n!gh\0";
        let settings: Vec<String> = super::pinned_settings(listed)
            .settings
            .into_iter()
            .map(|setting| setting.to_string_lossy().into_owned())
            .filter(|setting| setting != "-c")
            .collect();
        for wanted in [
            "core.sshCommand=ssh -i key",
            "core.askPass=",
            "gpg.openpgp.program=/opt/gpg",
            "gpg.ssh.program=ssh-keygen",
            "credential.helper=",
            "credential.https://github.com.helper=!gh",
        ] {
            assert!(
                settings.iter().any(|s| s == wanted),
                "{wanted}: {settings:?}"
            );
        }
    }

    #[test]
    fn ssh_to_this_machine_is_refused() {
        let own = super::own_names().into_iter().next().unwrap_or_default();
        for url in [
            "ssh://agent@127.0.0.1/srv/s1/web.git",
            "ssh://127.0.0.2:22/web.git",
            "ssh://agent@localhost/web.git",
            "ssh://LOCALHOST./web.git",
            "ssh://box.localhost/web.git",
            "ssh://[::1]/web.git",
            "ssh://[::ffff:127.0.0.1]/web.git",
            "ssh://[::]/web.git",
            "ssh://0.0.0.0/web.git",
            "ssh://0/web.git",
            "ssh://127.1/web.git",
            "ssh://2130706433/web.git",
            "ssh://0x7f000001/web.git",
            "ssh://0177.0.0.1/web.git",
            "localhost:web.git",
            "agent@127.0.0.1:sessions/web.git",
            "agent@ip6-localhost:web.git",
            &format!("ssh://{own}/web.git"),
            &format!("{own}:web.git"),
        ] {
            assert!(!remote_address(url), "{url}");
        }
        for url in [
            "ssh://git@github.com/octo/web.git",
            "git@github.com:octo/web.git",
            "ssh://10.0.0.5/srv/web.git",
            "ssh://128.0.0.1/web.git",
            "ssh://[2001:db8::1]/web.git",
            "ssh://localhost.example.com/web.git",
        ] {
            assert!(remote_address(url), "{url}");
        }
        // This machine's own addresses, as numbers.
        for address in super::own_addresses() {
            let host = match address {
                std::net::IpAddr::V4(v4) => v4.to_string(),
                std::net::IpAddr::V6(v6) => format!("[{v6}]"),
            };
            let url = format!("ssh://agent@{host}/web.git");
            assert!(!remote_address(&url), "{url}");
        }
    }

    #[test]
    fn ssh_to_a_name_that_is_this_machine_is_told_apart() {
        use std::net::{IpAddr, Ipv4Addr};
        let own = [IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20))];
        for here in [
            "192.168.1.20",
            "::ffff:192.168.1.20",
            "::192.168.1.20",
            "127.0.0.9",
            "::1",
            "0.1.2.3",
            "169.254.10.1",
            "fe80::1",
        ] {
            assert!(super::is_here(here.parse().unwrap(), &own), "{here}");
        }
        for away in ["192.168.1.21", "140.82.112.3", "2001:db8::1"] {
            assert!(!super::is_here(away.parse().unwrap(), &own), "{away}");
        }
        // Looked up, as ssh would look it up.
        let usable = super::usable_remote;
        assert!(!usable("ssh://agent@localhost/web.git"));
        assert!(!usable("agent@localhost:web.git"));
        assert!(usable("ssh://git@[2001:db8::1]/web.git"));
        assert!(usable("git@192.0.2.1:web.git"));
        assert!(usable("http://localhost/web.git"));
        // A name that cannot be looked up now could be this machine.
        assert!(!usable("ssh://git@no-such-host.invalid/web.git"));
        assert!(!usable("git@no-such-host.invalid:web.git"));
        // And any the check refuses is refused.
        assert!(!usable("/srv/git/web.git"));
    }

    #[test]
    fn a_remote_that_never_answers_is_given_up_on() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/octo/web.git", listener.local_addr().unwrap());
        // Takes the connection, and says nothing.
        std::thread::spawn(move || {
            let held: Vec<_> = listener.incoming().take(4).collect();
            std::thread::sleep(std::time::Duration::from_secs(60));
            drop(held);
        });
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (bare, guarded) = nucleus(&root, &url);
        let started = std::time::Instant::now();
        let fetched = Git::Guarded(guarded(Vetting::Enforce))
            .try_bare_within(
                &bare,
                &["fetch", "-q", "origin"],
                std::time::Duration::from_secs(2),
            )
            .unwrap();
        assert!(!fetched.ok);
        assert_eq!(fetched.stderr, super::TIMED_OUT);
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
    }

    #[test]
    fn a_call_stopped_with_its_caller_leaves_no_gc_running_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("web.git");
        Git::Plain.init_bare(&repo).unwrap();
        let said = |guarded: Guarded| -> String {
            Git::Guarded(guarded.quiet())
                .bare(&repo, &["config", "--get", "gc.autoDetach"])
                .unwrap_or_default()
        };
        let here = Guarded::new(None, Vetting::Enforce);
        assert_eq!(said(here.clone()), "");
        assert_eq!(said(here.stopped_with_caller()), "false");
    }

    #[test]
    fn git_for_a_containers_repositories_fails_on_the_host_whatever_is_asked() {
        // A repository git would run in happily.
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("web.git");
        Git::Plain.init_bare(&repo).unwrap();
        let git = Git::Elsewhere;
        assert!(!git.enforcing());
        assert!(git.vet_bare(&repo).is_none());
        assert!(git.try_bare(&repo, &["rev-parse", "--git-dir"]).is_err());
        assert!(git.bare(&repo, &["rev-parse", "--git-dir"]).is_err());
        assert!(git.try_tree(dir.path(), &["status"]).is_err());
        assert!(git.tree(dir.path(), &["status"]).is_err());
        assert!(git
            .try_tree_within(dir.path(), &["status"], std::time::Duration::from_secs(5))
            .is_err());
        assert!(git.tree_raw(dir.path(), &["status"], &[]).is_err());
        let another = dir.path().join("another.git");
        assert!(git.init_bare(&another).is_err());
        assert!(!another.exists(), "a repository was made");
    }
}
