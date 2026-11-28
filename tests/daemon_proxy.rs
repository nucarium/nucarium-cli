//! The daemon asks GitHub through a proxy only when its config names one:
//! never through one its environment names. One test in a binary of its
//! own, since it sets this process's environment.

use nucleate::{github, watch};
use std::io::Read;
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

/// A listener that counts each connection made to it and closes it.
fn listener() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let count = Arc::new(AtomicUsize::new(0));
    let counted = count.clone();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            counted.fetch_add(1, Ordering::SeqCst);
            let mut stream = stream;
            let mut buffer = [0u8; 1024];
            let _ = stream.read(&mut buffer);
        }
    });
    (url, count)
}

/// A stand-in for GitHub's API that lists no pull requests.
fn github() -> (String, Arc<AtomicUsize>) {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let url = format!("http://{}", server.server_addr().to_ip().unwrap());
    let count = Arc::new(AtomicUsize::new(0));
    let counted = count.clone();
    thread::spawn(move || {
        for request in server.incoming_requests() {
            counted.fetch_add(1, Ordering::SeqCst);
            let _ = request.respond(tiny_http::Response::from_string("[]"));
        }
    });
    (url, count)
}

#[test]
fn the_daemon_asks_github_through_no_proxy_its_config_does_not_name() {
    let (proxy, through_proxy) = listener();
    let (api, asked) = github();
    for name in ["NO_PROXY", "no_proxy"] {
        std::env::remove_var(name);
    }
    for name in ["ALL_PROXY", "HTTPS_PROXY", "HTTP_PROXY"] {
        std::env::set_var(name, &proxy);
    }
    let remote = "https://github.com/octo/demo.git";
    let sha = "0123456789abcdef0123456789abcdef01234567";

    // Outside the daemon, the environment's proxy is used.
    assert_eq!(github::open_pulls(&api, remote, sha, None), None);
    assert_eq!(through_proxy.load(Ordering::SeqCst), 1);
    assert_eq!(asked.load(Ordering::SeqCst), 0);

    // The daemon's config names none: GitHub is asked directly.
    watch::use_configured_proxy(None);
    assert_eq!(
        github::open_pulls(&api, remote, sha, None),
        Some(Vec::new())
    );
    assert_eq!(through_proxy.load(Ordering::SeqCst), 1);
    assert_eq!(asked.load(Ordering::SeqCst), 1);

    // The daemon's config names one: it is used.
    watch::use_configured_proxy(Some(&proxy));
    assert_eq!(github::open_pulls(&api, remote, sha, None), None);
    assert_eq!(through_proxy.load(Ordering::SeqCst), 2);
    assert_eq!(asked.load(Ordering::SeqCst), 1);
}
