//! The notifier is never handed the GitHub token the workspace's own config
//! names. One test in a binary of its own, since it sets this process's
//! environment.

use std::fs;

#[test]
fn the_github_token_the_workspace_names_is_never_the_notify_token() {
    let dir = tempfile::tempdir().unwrap();
    let github = dir.path().join("gh.token");
    let own = dir.path().join("ntfy.token");
    for file in [&github, &own] {
        nucleate::paths::write_private(file, b"tk_abc123\n").unwrap();
    }
    let workspace = dir.path().join("nucleate.toml");
    fs::write(
        &workspace,
        format!("github_token_file = \"{}\"\n", github.display()),
    )
    .unwrap();
    std::env::remove_var("NUCLEATE_GITHUB_TOKEN_FILE");
    std::env::set_var("NUCLEATE_CONFIG", &workspace);
    let root = dir.path().join("work");
    fs::create_dir_all(&root).unwrap();
    let config = dir.path().join("config.toml");
    let load = |notify_token: &std::path::Path| {
        fs::write(
            &config,
            format!(
                "[[environment]]\nname = \"client-a\"\nroot = \"{}\"\n\
                 [notify]\nurl = \"https://ntfy.sh/topic\"\ntoken_file = \"{}\"\n",
                root.display(),
                notify_token.display()
            ),
        )
        .unwrap();
        nucleate::settings::load_from(&config)
    };
    let refused = load(&github).unwrap_err();
    assert!(
        format!("{refused:#}").contains("notify.token_file"),
        "{refused:#}"
    );
    assert!(load(&own).is_ok());
}
