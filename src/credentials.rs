//! The Watch credential on the box.
//!
//! Two files, both mode 600, side by side:
//!
//! - `token`: the machine token and nothing else;
//! - `login.json`: no secret: which API issued the token, and the machine and
//!   account it belongs to.
//!
//! `nucleate login` writes them; `nucleated` reads them. `login.json` says
//! which API the token goes to, so the daemon reads both only when they are
//! this user's own and no one else can read or write them, and never through
//! a link.

use crate::paths;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

/// A machine token. It has no `Display`, and `Debug` hides it, so it cannot be
/// printed or logged by accident.
#[derive(Clone, PartialEq, Eq)]
pub struct Token(String);

impl Token {
    /// Accept a token only if it looks like one: printable, unbroken, and of a
    /// sensible length. This keeps a stray newline or a pasted sentence out of
    /// an `Authorization` header.
    pub fn parse(raw: &str) -> Result<Token> {
        let value = raw.trim();
        let allowed = |c: u8| {
            c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-' | b'~' | b'+' | b'/' | b'=')
        };
        if !(16..=512).contains(&value.len()) || !value.bytes().all(allowed) {
            bail!("that does not look like a machine token");
        }
        Ok(Token(value.to_string()))
    }

    /// The secret itself, for an `Authorization` header or a form field.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(redacted)")
    }
}

/// What `login.json` holds. Nothing in it is secret.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Login {
    pub api_url: String,
    #[serde(default)]
    pub machine_id: Option<String>,
    #[serde(default)]
    pub machine_name: Option<String>,
    #[serde(default)]
    pub account_name: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub logged_in_at: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Credential {
    pub token: Token,
    /// Missing when the token file was put in place by hand.
    pub login: Option<Login>,
}

#[derive(Debug)]
pub enum Stored {
    /// The box is not signed in.
    Missing,
    /// The token file or `login.json` is another user's, or its group or
    /// others can read or write it, so the token is not used. `mode` is that
    /// file's permission bits.
    Insecure {
        file: PathBuf,
        mode: u32,
    },
    Present(Credential),
}

/// The most either file may hold.
const MAX_FILE: u64 = 64 * 1024;

/// `login.json` lives beside the token file.
pub fn login_file(token_file: &Path) -> PathBuf {
    token_file.with_file_name("login.json")
}

fn read_login(token_file: &Path) -> Option<Login> {
    let text = paths::read_plain(&login_file(token_file), MAX_FILE).ok()?;
    serde_json::from_str(&text).ok()
}

/// The permission bits of a file that is not this user's alone: another
/// user's, or one its group or others can read or write, or a link. Nothing
/// for a file that is this user's alone, or that is not there.
fn not_private(path: &Path) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(path).ok()?;
    let mode = meta.mode() & 0o777;
    // SAFETY: `geteuid` cannot fail and touches no memory.
    let me = unsafe { libc::geteuid() };
    let private = meta.is_file() && meta.uid() == me && mode & 0o077 == 0;
    (!private).then_some(mode)
}

/// Read the credential, refusing a token file or `login.json` that is not
/// this user's alone.
pub fn read(token_file: &Path) -> Result<Stored> {
    if !token_file.is_file() {
        return Ok(Stored::Missing);
    }
    for file in [token_file.to_path_buf(), login_file(token_file)] {
        if let Some(mode) = not_private(&file) {
            return Ok(Stored::Insecure { file, mode });
        }
    }
    read_any(token_file)
}

/// Read the credential whatever its permissions. Only for removing it.
///
/// The token is read again after `login.json`, and the two are taken
/// together only when it has not changed in between: a login written while
/// they are read is read again, so a token is never paired with the API of
/// the login before it. See [`store`].
pub fn read_any(token_file: &Path) -> Result<Stored> {
    let token_text = || -> Result<Option<String>> {
        if !token_file.is_file() {
            return Ok(None);
        }
        paths::read_plain(token_file, MAX_FILE)
            .map(Some)
            .with_context(|| format!("reading {}", token_file.display()))
    };
    for _ in 0..8 {
        let Some(text) = token_text()? else {
            return Ok(Stored::Missing);
        };
        let login = read_login(token_file);
        if token_text()?.as_deref() != Some(text.as_str()) {
            continue;
        }
        let token = Token::parse(&text)
            .with_context(|| format!("{} does not hold a machine token", token_file.display()))?;
        return Ok(Stored::Present(Credential { token, login }));
    }
    // A login is being written over and over: nothing is taken until it stops.
    Ok(Stored::Missing)
}

/// Store the token and what is known about it. The old token goes first,
/// then `login.json` is written, then the new token: a daemon that reads
/// the two between any of these steps finds no token, and never pairs one
/// login's token with another's API.
pub fn store(token_file: &Path, token: &Token, login: &Login) -> Result<()> {
    match fs::remove_file(token_file) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("replacing {}", token_file.display()))
        }
    }
    let text = serde_json::to_string_pretty(login)? + "\n";
    paths::write_private(&login_file(token_file), text.as_bytes())?;
    paths::write_private(token_file, format!("{}\n", token.expose()).as_bytes())
}

/// Delete both files. True if there was a token to delete.
pub fn remove(token_file: &Path) -> Result<bool> {
    let existed = token_file.exists();
    for path in [token_file.to_path_buf(), login_file(token_file)] {
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("deleting {}", path.display()))
            }
        }
    }
    Ok(existed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_is_never_shown_by_debug() {
        let token = Token::parse("nuc_4m7q1x8z5b6n2f9k_3Yt0v1c2").unwrap();
        assert!(!format!("{token:?}").contains("4m7q"));
        assert!(!format!("{:?}", Credential { token, login: None }).contains("4m7q"));
    }

    #[test]
    fn only_token_shaped_text_is_accepted() {
        assert!(Token::parse("  nuc_4m7q1x8z5b6n2f9k_3Yt0v1c2\n").is_ok());
        assert!(Token::parse("").is_err());
        assert!(Token::parse("short").is_err());
        assert!(Token::parse("nuc_4m7q1x8z5b6n2f9k with spaces").is_err());
        assert!(Token::parse("nuc_4m7q1x8z5b6n2f9k\nsecond-line").is_err());
    }

    #[test]
    fn a_login_json_or_token_that_is_not_this_users_alone_keeps_the_token_unused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let token_file = dir.path().join("token");
        let token = Token::parse("nuc_4m7q1x8z5b6n2f9k_3Yt0v1c2").unwrap();
        let login = Login {
            api_url: "https://api.nucarium.com".into(),
            ..Login::default()
        };
        store(&token_file, &token, &login).unwrap();
        assert!(matches!(read(&token_file).unwrap(), Stored::Present(_)));

        // Another API named in a file others can write is not believed.
        fs::set_permissions(login_file(&token_file), fs::Permissions::from_mode(0o666)).unwrap();
        assert!(matches!(
            read(&token_file).unwrap(),
            Stored::Insecure { mode: 0o666, .. }
        ));
        // Nor through a link.
        fs::remove_file(login_file(&token_file)).unwrap();
        let elsewhere = dir.path().join("elsewhere.json");
        paths::write_private(&elsewhere, b"{\"api_url\":\"https://elsewhere.test\"}").unwrap();
        std::os::unix::fs::symlink(&elsewhere, login_file(&token_file)).unwrap();
        assert!(matches!(
            read(&token_file).unwrap(),
            Stored::Insecure { .. }
        ));
        fs::remove_file(login_file(&token_file)).unwrap();
        // With no login.json at all the token still works, from the config's API.
        let Stored::Present(credential) = read(&token_file).unwrap() else {
            panic!("no token");
        };
        assert!(credential.login.is_none());
        fs::set_permissions(&token_file, fs::Permissions::from_mode(0o640)).unwrap();
        assert!(matches!(
            read(&token_file).unwrap(),
            Stored::Insecure { mode: 0o640, .. }
        ));
    }

    #[test]
    fn a_token_read_while_another_login_is_written_is_never_paired_with_the_wrong_api() {
        let dir = tempfile::tempdir().unwrap();
        let token_file = dir.path().join("token");
        let logins = [
            ("nuc_aaaaaaaaaaaaaaaaaaaa_1", "https://a.test"),
            ("nuc_bbbbbbbbbbbbbbbbbbbb_2", "https://b.test"),
        ];
        let write = |(token, url): (&str, &str)| {
            let login = Login {
                api_url: url.into(),
                ..Login::default()
            };
            store(&token_file, &Token::parse(token).unwrap(), &login).unwrap();
        };
        write(logins[0]);
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for n in 0..200 {
                    write(logins[n % 2]);
                }
                stop.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            let mut checked = 0;
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                if let Ok(Stored::Present(credential)) = read(&token_file) {
                    let url = credential.login.map(|login| login.api_url);
                    let paired = logins
                        .iter()
                        .find(|(token, _)| credential.token.expose() == *token)
                        .map(|(_, url)| url.to_string());
                    assert_eq!(url, paired, "a token beside another login's API");
                    checked += 1;
                }
            }
            assert!(checked > 0);
        });
    }
}
