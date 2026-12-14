//! Local vs daemon-routed output parity.
//!
//! Every command that can be routed through the daemon must produce the
//! same `{schema_version, ok, data}` / `{schema_version, ok, error}` JSON
//! envelope, byte for byte, and the same exit code whether it runs locally
//! (`--no-daemon`) or through `grite-daemon`.

mod common;

use common::{bare_remote, Repo};
use regex::Regex;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// What a single CLI run produced.
#[derive(Debug, PartialEq, Eq)]
struct RunResult {
    exit: Option<i32>,
    stdout: String,
    stderr: String,
}

fn run(repo: &Repo, args: &[&str], no_daemon: bool) -> RunResult {
    let mut full = vec!["--json"];
    full.extend_from_slice(args);
    let out = repo.cmd(&full, no_daemon).output().unwrap();
    RunResult {
        exit: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// Make sure an up-to-date `grite-daemon` binary sits next to `grite`
/// (that is where `grite` looks for it). `cargo test -p grite` does not
/// rebuild other packages' binaries, so build it explicitly; this is a
/// no-op when it is already fresh.
fn ensure_daemon_binary() -> PathBuf {
    let grite = common::grite_bin();
    let daemon = grite.with_file_name("grite-daemon");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let mut build = Command::new(cargo);
    build.args(["build", "-p", "grite-daemon", "--bin", "grite-daemon"]);
    if !cfg!(debug_assertions) {
        build.arg("--release");
    }
    let status = build.status().expect("failed to build grite-daemon");
    assert!(status.success(), "building grite-daemon failed");
    assert!(daemon.exists(), "grite-daemon not found at {:?}", daemon);
    daemon
}

/// Stops the daemon when dropped, even if an assertion fails.
struct DaemonGuard<'a> {
    repo: &'a Repo,
}

impl<'a> DaemonGuard<'a> {
    fn start(repo: &'a Repo) -> Self {
        ensure_daemon_binary();
        let out = repo
            .cmd(&["daemon", "start", "--idle-timeout", "120"], false)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "daemon start failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Self { repo }
    }
}

impl Drop for DaemonGuard<'_> {
    fn drop(&mut self) {
        let _ = self.repo.cmd(&["daemon", "stop"], false).output();
        // Wait for the worker to release the store lock.
        let lock = self.repo.git_dir().join("grite").join("daemon.lock");
        let deadline = Instant::now() + Duration::from_secs(10);
        while lock.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Replace identifiers that legitimately differ between two runs (issue,
/// event and commit ids, sled size) so write commands can be compared.
fn normalize(s: &str) -> String {
    let hex = Regex::new(r"\b[0-9a-f]{32,64}\b").unwrap();
    let size = Regex::new(r#""size_bytes": \d+"#).unwrap();
    let ts = Regex::new(r#""(\w*_ts|ts_unix_ms|timestamp)": \d+"#).unwrap();
    let s = hex.replace_all(s, "<hex>");
    let s = size.replace_all(&s, r#""size_bytes": <n>"#);
    ts.replace_all(&s, r#""$1": <ts>"#).into_owned()
}

fn assert_envelope(r: &RunResult, args: &[&str]) {
    let text = if r.exit == Some(0) {
        &r.stdout
    } else {
        &r.stderr
    };
    let v: serde_json::Value = serde_json::from_str(text)
        .unwrap_or_else(|e| panic!("{:?}: output is not a JSON envelope ({}): {:?}", args, e, r));
    assert_eq!(v["schema_version"], 1, "{:?}: {}", args, v);
    assert_eq!(v["ok"], r.exit == Some(0), "{:?}: {}", args, v);
}

struct Setup {
    _tmp: TempDir,
    repo: Repo,
    i1: String,
    i2: String,
    i3: String,
}

fn setup() -> Setup {
    let tmp = TempDir::new().unwrap();
    let remote = bare_remote(&tmp.path().join("remote.git"));
    let repo = Repo::init(
        &tmp.path().join("work"),
        &tmp.path().join("run"),
        Some(&remote),
    );
    let i1 = repo.create_issue("first", &["bug"]);
    let i2 = repo.create_issue("first", &["bug"]);
    let i3 = repo.create_issue("third", &["feature"]);
    repo.comment(&i1, "hello");
    repo.comment(&i2, "hello");
    repo.ok(&[
        "issue", "dep", "add", &i3, "--target", &i1, "--type", "blocks",
    ]);
    repo.ok(&["issue", "close", &i3]);
    // Only i3 is ranked: the write round ranks i1 (local) and i2 (daemon)
    // from the same starting backlog and clears them again, so both get
    // the same keys.
    repo.ok(&["issue", "rank", &i3, "--top"]);
    repo.ok(&["issue", "score", &i3, "1.5"]);
    repo.ok(&["sync"]);
    Setup {
        _tmp: tmp,
        repo,
        i1,
        i2,
        i3,
    }
}

fn read_and_error_cases(s: &Setup) -> Vec<Vec<String>> {
    let (i1, i3) = (s.i1.as_str(), s.i3.as_str());
    let missing = "0123456789abcdef0123456789abcdef";
    let sha = "a".repeat(64);
    let order_dup = format!("{},{}", i1, i1);
    let cases: Vec<Vec<&str>> = vec![
        // Success: reads.
        vec!["issue", "list"],
        vec!["issue", "list", "--state", "closed"],
        vec!["issue", "list", "--label", "bug"],
        vec!["issue", "show", i1],
        vec!["issue", "show", &i1[..8]],
        vec!["issue", "dep", "list", i3],
        vec!["issue", "dep", "list", i1, "--reverse"],
        vec!["issue", "dep", "topo"],
        vec!["export", "--format", "json"],
        vec!["export", "--format", "md"],
        vec!["snapshot", "list"],
        vec!["db", "stats"],
        // Errors: validation, not found, bad input.
        vec!["issue", "show", missing],
        vec!["issue", "show", "zzzz"],
        vec!["issue", "show", "ab"],
        vec!["issue", "update", i1],
        vec!["issue", "comment", missing, "--body", "x"],
        vec!["issue", "close", missing],
        vec!["issue", "dep", "add", i1, "--target", i3, "--type", "bogus"],
        vec![
            "issue", "dep", "add", i1, "--target", i3, "--type", "blocks",
        ],
        vec!["issue", "dep", "add", i1, "--target", missing],
        vec!["issue", "dep", "list", "nothex"],
        vec![
            "issue",
            "attachment",
            "add",
            i1,
            "--name",
            "f.txt",
            "--sha256",
            "xyz",
            "--mime",
            "text/plain",
        ],
        vec![
            "issue",
            "attachment",
            "add",
            missing,
            "--name",
            "f.txt",
            "--sha256",
            &sha,
            "--mime",
            "text/plain",
        ],
        vec!["export", "--format", "json", "--since", "notanumber"],
        vec!["sync", "--remote", "no-such-remote"],
        // Rank and score: reads.
        vec!["issue", "list", "--sort", "rank"],
        vec!["issue", "list", "--sort", "rank", "--state", "open"],
        vec!["issue", "list", "--sort", "created"],
        vec!["issue", "show", i3],
        // Rank and score: errors.
        vec!["issue", "rank", missing, "--top"],
        vec!["issue", "rank", i1, "--before", i1],
        vec!["issue", "rank", i1, "--after", missing],
        vec!["issue", "rank", "--order", &order_dup],
        vec!["issue", "score", missing, "1"],
        vec!["issue", "score", i1, "nan"],
    ];
    cases
        .into_iter()
        .map(|c| c.into_iter().map(String::from).collect())
        .collect()
}

fn write_cases(target: &str, other: &str) -> Vec<Vec<String>> {
    let sha = "b".repeat(64);
    let order = format!("{},{}", other, target);
    let cases: Vec<Vec<&str>> = vec![
        vec!["issue", "create", "--title", "new", "--label", "x"],
        vec!["issue", "update", target, "--title", "renamed"],
        vec!["issue", "update", target, "--body", "new body", "--lock"],
        vec!["issue", "comment", target, "--body", "a comment"],
        vec!["issue", "label", "add", target, "--label", "p1"],
        vec!["issue", "label", "remove", target, "--label", "p1"],
        vec!["issue", "assignee", "add", target, "--user", "alice"],
        vec!["issue", "assignee", "remove", target, "--user", "alice"],
        vec![
            "issue",
            "link",
            "add",
            target,
            "--url",
            "https://example.com",
            "--note",
            "see",
        ],
        vec![
            "issue",
            "attachment",
            "add",
            target,
            "--name",
            "a:b.txt",
            "--sha256",
            &sha,
            "--mime",
            "text/plain",
        ],
        vec!["issue", "close", target],
        vec!["issue", "reopen", target],
        vec![
            "issue",
            "dep",
            "add",
            target,
            "--target",
            other,
            "--type",
            "related_to",
        ],
        vec![
            "issue",
            "dep",
            "remove",
            target,
            "--target",
            other,
            "--type",
            "related_to",
        ],
        vec!["issue", "show", target],
        vec!["issue", "score", target, "0.75"],
        vec!["issue", "score", target, "-1e-3", "--lock"],
        vec!["issue", "score", target, "--clear"],
        vec!["issue", "rank", target, "--top"],
        vec!["issue", "rank", target, "--after", other],
        vec!["issue", "rank", target, "--before", other, "--lock"],
        vec!["issue", "rank", target, "--before", other],
        vec!["issue", "rank", target, "--clear"],
        vec!["issue", "rank", "--order", &order],
        vec!["issue", "rank", target, "--bottom"],
        vec!["issue", "rank", target, "--clear"],
        vec!["issue", "rank", target, "--clear"],
        vec!["sync"],
    ];
    cases
        .into_iter()
        .map(|c| c.into_iter().map(String::from).collect())
        .collect()
}

fn run_all(repo: &Repo, cases: &[Vec<String>], no_daemon: bool) -> Vec<RunResult> {
    cases
        .iter()
        .map(|c| {
            let args: Vec<&str> = c.iter().map(String::as_str).collect();
            let r = run(repo, &args, no_daemon);
            assert_envelope(&r, &args);
            r
        })
        .collect()
}

fn daemon_socket(repo: &Repo) -> PathBuf {
    Path::new(&repo.runtime_dir).join("grite-daemon.sock")
}

#[test]
fn local_and_daemon_envelopes_are_identical() {
    let s = setup();
    let repo = &s.repo;

    // Round 1: reads and errors, which do not change state.
    let cases = read_and_error_cases(&s);
    let local = run_all(repo, &cases, true);
    let daemon = {
        let _d = DaemonGuard::start(repo);
        assert!(daemon_socket(repo).exists(), "daemon did not start");
        let r = run_all(repo, &cases, false);
        assert!(
            repo.git_dir().join("grite").join("daemon.lock").exists(),
            "commands did not go through the daemon"
        );
        r
    };
    for ((case, l), d) in cases.iter().zip(&local).zip(&daemon) {
        assert_eq!(
            l.exit, d.exit,
            "exit code differs for {:?}\nlocal: {:?}\ndaemon: {:?}",
            case, l, d
        );
        let (l_out, d_out) = if case[0] == "db" {
            (normalize(&l.stdout), normalize(&d.stdout))
        } else {
            (l.stdout.clone(), d.stdout.clone())
        };
        assert_eq!(l_out, d_out, "stdout differs for {:?}", case);
        assert_eq!(l.stderr, d.stderr, "stderr differs for {:?}", case);
    }

    // The error cases really are errors with the documented codes.
    let codes: Vec<(Option<i32>, String)> = local
        .iter()
        .filter(|r| r.exit != Some(0))
        .map(|r| {
            let v: serde_json::Value = serde_json::from_str(&r.stderr).unwrap();
            (r.exit, v["error"]["code"].as_str().unwrap().to_string())
        })
        .collect();
    assert_eq!(
        codes,
        vec![
            (Some(3), "not_found".to_string()),
            (Some(2), "invalid_args".to_string()),
            (Some(2), "invalid_args".to_string()),
            (Some(2), "invalid_args".to_string()),
            (Some(3), "not_found".to_string()),
            (Some(3), "not_found".to_string()),
            (Some(2), "invalid_args".to_string()),
            (Some(2), "invalid_args".to_string()),
            (Some(3), "not_found".to_string()),
            (Some(2), "invalid_args".to_string()),
            (Some(2), "invalid_args".to_string()),
            (Some(3), "not_found".to_string()),
            (Some(2), "invalid_args".to_string()),
            (Some(3), "not_found".to_string()),
            // rank / score
            (Some(3), "not_found".to_string()),
            (Some(2), "invalid_args".to_string()),
            (Some(3), "not_found".to_string()),
            (Some(2), "invalid_args".to_string()),
            (Some(3), "not_found".to_string()),
            (Some(2), "invalid_args".to_string()),
        ]
    );

    // Round 2: writes. Local writes go to i1, daemon writes to i2, which
    // was created identically; ids are normalized before comparing.
    let local = run_all(repo, &write_cases(&s.i1, &s.i3), true);
    let daemon = {
        let _d = DaemonGuard::start(repo);
        run_all(repo, &write_cases(&s.i2, &s.i3), false)
    };
    for ((case, l), d) in write_cases(&s.i1, &s.i3).iter().zip(&local).zip(&daemon) {
        assert_eq!(l.exit, Some(0), "{:?} failed locally: {:?}", case, l);
        assert_eq!(l.exit, d.exit, "exit code differs for {:?}", case);
        assert_eq!(
            normalize(&l.stdout),
            normalize(&d.stdout),
            "stdout differs for {:?}",
            case
        );
        assert_eq!(l.stderr, d.stderr, "stderr differs for {:?}", case);
    }
}

/// Sync through the daemon merges and projects remote events too (the
/// daemon owns the store, so it must apply them itself).
#[test]
fn daemon_sync_merges_and_projects_remote_events() {
    let tmp = TempDir::new().unwrap();
    let remote = bare_remote(&tmp.path().join("remote.git"));
    let a = Repo::init(
        &tmp.path().join("a"),
        &tmp.path().join("run-a"),
        Some(&remote),
    );
    let b = Repo::init(
        &tmp.path().join("b"),
        &tmp.path().join("run-b"),
        Some(&remote),
    );

    let a1 = a.create_issue("from A", &[]);
    a.comment(&a1, "hello from A");
    a.ok(&["sync"]);
    let b1 = b.create_issue("from B", &[]);

    let mut b_daemon = Repo {
        dir: b.dir.clone(),
        runtime_dir: b.runtime_dir.clone(),
        no_daemon: false,
    };
    {
        let _d = DaemonGuard::start(&b_daemon);
        let data = b_daemon.ok(&["sync"]);
        assert_eq!(data["pull_events"], 2, "{}", data);
        assert_eq!(data["events_applied"], 2, "{}", data);
        assert_eq!(data["push_events_rebased"], 1, "{}", data);
        let list = b_daemon.ok(&["issue", "list"]);
        assert_eq!(list["total"], 2, "{}", list);
        let show = b_daemon.ok(&["issue", "show", &a1]);
        assert_eq!(show["issue"]["comment_count"], 1);
    }
    b_daemon.no_daemon = true;

    a.ok(&["sync"]);
    let (proj_a, events_a) = a.projection_snapshot();
    let (proj_b, events_b) = b_daemon.projection_snapshot();
    assert_eq!(events_a, events_b);
    assert_eq!(proj_a, proj_b);
    assert!(proj_a.get(&b1).is_some());
}
