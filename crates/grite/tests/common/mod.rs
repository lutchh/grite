//! Shared helpers for `grite` CLI integration tests.
//!
//! Every helper runs the real `grite` binary in a temporary git repository
//! with an isolated environment (its own `XDG_RUNTIME_DIR`, so a daemon
//! started by one test never serves another).

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use libgrite_core::{repo_sled_path, GriteStore, IssueFilter};
use serde_json::Value;

/// Path to the `grite` binary under test.
pub fn grite_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_grite"))
}

/// Run a git command, panicking on failure.
pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("failed to run git");
    assert!(
        out.status.success(),
        "git {:?} failed in {}: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A working repository with grite initialised in it.
pub struct Repo {
    pub dir: PathBuf,
    /// Isolated runtime dir (daemon socket lives here).
    pub runtime_dir: PathBuf,
    /// Whether commands should pass `--no-daemon`.
    pub no_daemon: bool,
}

impl Repo {
    /// Create a git repo at `dir` (optionally with an `origin` remote) and
    /// run `grite init` in it.
    pub fn init(dir: &Path, runtime_dir: &Path, origin: Option<&Path>) -> Self {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::create_dir_all(runtime_dir).unwrap();
        git(dir, &["init", "-q"]);
        if let Some(origin) = origin {
            git(dir, &["remote", "add", "origin", origin.to_str().unwrap()]);
        }
        let repo = Self {
            dir: dir.to_path_buf(),
            runtime_dir: runtime_dir.to_path_buf(),
            no_daemon: true,
        };
        repo.ok(&["init", "--no-agents-md"]);
        repo
    }

    /// Build a `grite` command for this repo.
    pub fn cmd(&self, args: &[&str], no_daemon: bool) -> Command {
        let mut cmd = Command::new(grite_bin());
        if no_daemon {
            cmd.arg("--no-daemon");
        }
        cmd.args(args)
            .current_dir(&self.dir)
            .env("XDG_RUNTIME_DIR", &self.runtime_dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GRITE_HOME");
        cmd
    }

    /// Run `grite <args>` and return the raw output.
    pub fn run(&self, args: &[&str]) -> Output {
        self.cmd(args, self.no_daemon)
            .output()
            .expect("failed to run grite")
    }

    /// Run `grite --json <args>`, assert success and return `data`.
    pub fn ok(&self, args: &[&str]) -> Value {
        let mut full = vec!["--json"];
        full.extend_from_slice(args);
        let out = self.run(&full);
        assert!(
            out.status.success(),
            "grite {:?} failed (exit {:?})\nstdout: {}\nstderr: {}",
            args,
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "grite {:?} produced invalid JSON ({}): {}",
                args,
                e,
                String::from_utf8_lossy(&out.stdout)
            )
        });
        assert_eq!(v["schema_version"], 1, "missing envelope: {}", v);
        assert_eq!(v["ok"], true, "not ok: {}", v);
        v["data"].clone()
    }

    pub fn git_dir(&self) -> PathBuf {
        self.dir.join(".git")
    }

    /// Current local WAL head, if any.
    pub fn wal_head(&self) -> Option<String> {
        let out = Command::new("git")
            .args(["rev-parse", "--verify", "-q", "refs/grite/wal"])
            .current_dir(&self.dir)
            .output()
            .unwrap();
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// Create an issue and return its id.
    pub fn create_issue(&self, title: &str, labels: &[&str]) -> String {
        let mut args = vec!["issue", "create", "--title", title, "--body", "body"];
        for l in labels {
            args.push("--label");
            args.push(l);
        }
        let data = self.ok(&args);
        data["issue_id"].as_str().unwrap().to_string()
    }

    pub fn comment(&self, issue_id: &str, body: &str) {
        self.ok(&["issue", "comment", issue_id, "--body", body]);
    }

    /// Snapshot of the materialized view: every issue's full projection,
    /// keyed by issue id, plus the sorted list of all event ids in the store.
    ///
    /// Opens sled directly, so no grite process may be running against it.
    pub fn projection_snapshot(&self) -> (Value, Vec<String>) {
        let store = GriteStore::open(&repo_sled_path(&self.git_dir())).unwrap();
        let mut issues = serde_json::Map::new();
        for summary in store.list_issues(&IssueFilter::default()).unwrap() {
            let proj = store.get_issue(&summary.issue_id).unwrap().unwrap();
            issues.insert(
                hex::encode(summary.issue_id),
                serde_json::to_value(&proj).unwrap(),
            );
        }
        let mut event_ids: Vec<String> = store
            .get_all_events()
            .unwrap()
            .iter()
            .map(|e| hex::encode(e.event_id))
            .collect();
        event_ids.sort();
        (Value::Object(issues), event_ids)
    }

    /// All event ids in the local WAL, in WAL order.
    pub fn wal_event_ids(&self) -> Vec<String> {
        let wal = libgrite_git::WalManager::open(&self.git_dir()).unwrap();
        wal.read_all()
            .unwrap()
            .iter()
            .map(|e| hex::encode(e.event_id))
            .collect()
    }
}

/// `refs/grite/wal` in a bare remote, if present.
pub fn remote_wal_head(bare: &Path) -> Option<String> {
    let out = Command::new("git")
        .args(["rev-parse", "--verify", "-q", "refs/grite/wal"])
        .current_dir(bare)
        .output()
        .unwrap();
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Create a bare repository to act as a shared remote.
pub fn bare_remote(dir: &Path) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "--bare"]);
    dir.to_path_buf()
}
