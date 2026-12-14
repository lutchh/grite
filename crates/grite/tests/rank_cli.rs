//! CLI tests for `grite issue rank`, `grite issue score` and
//! `grite issue list --sort rank`, including their JSON output.
//!
//! All commands run with `--no-daemon` so the tests never touch a daemon.

use std::path::Path;
use std::process::Command;

use serde_json::Value;
use tempfile::TempDir;

struct Repo {
    dir: TempDir,
}

impl Repo {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["config", "user.email", "test@example.com"]);
        git(dir.path(), &["config", "user.name", "Test"]);
        let repo = Self { dir };
        repo.ok(&["init", "--no-agents-md"]);
        repo
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_grite"));
        cmd.current_dir(self.dir.path())
            .env_remove("GRITE_HOME")
            .args(["--no-daemon", "--json"])
            .args(args);
        cmd
    }

    /// Run a command that must succeed; return its `data` payload
    fn ok(&self, args: &[&str]) -> Value {
        let out = self.cmd(args).output().unwrap();
        assert!(
            out.status.success(),
            "grite {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["schema_version"], 1);
        v["data"].clone()
    }

    /// Run a command that must fail; return (exit code, error code)
    fn err(&self, args: &[&str]) -> (i32, String) {
        let out = self.cmd(args).output().unwrap();
        assert!(
            !out.status.success(),
            "grite {:?} unexpectedly succeeded",
            args
        );
        let code = out.status.code().unwrap();
        let err: Value = serde_json::from_slice(&out.stderr).unwrap_or(Value::Null);
        let err_code = err["error"]["code"].as_str().unwrap_or("").to_string();
        (code, err_code)
    }

    fn create(&self, title: &str) -> String {
        self.ok(&["issue", "create", "--title", title])["issue_id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// (issue_id, rank, score) in `--sort rank` order
    fn backlog(&self) -> Vec<(String, Value, Value)> {
        let data = self.ok(&["issue", "list", "--sort", "rank"]);
        assert_eq!(
            data["total"].as_u64().unwrap() as usize,
            data["issues"].as_array().unwrap().len()
        );
        data["issues"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                (
                    i["issue_id"].as_str().unwrap().to_string(),
                    i["rank"].clone(),
                    i["score"].clone(),
                )
            })
            .collect()
    }

    fn order(&self) -> Vec<String> {
        self.backlog().into_iter().map(|(id, _, _)| id).collect()
    }
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(status.success(), "git {:?} failed", args);
}

fn ids_of(entries: &Value) -> Vec<String> {
    entries
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["issue_id"].as_str().unwrap().to_string())
        .collect()
}

/// Four issues a, b, c, d created in that order
fn four(repo: &Repo) -> [String; 4] {
    ["a", "b", "c", "d"].map(|t| repo.create(t))
}

#[test]
fn test_list_includes_rank_and_score_and_defaults_to_creation_order() {
    let repo = Repo::new();
    let [a, b, c, d] = four(&repo);

    let backlog = repo.backlog();
    assert!(backlog.iter().all(|(_, r, s)| r.is_null() && s.is_null()));
    assert_eq!(
        repo.order(),
        vec![a.clone(), b.clone(), c.clone(), d.clone()]
    );

    let default = repo.ok(&["issue", "list"]);
    let first = &default["issues"][0];
    assert!(
        first.get("rank").is_some(),
        "rank key present even when null"
    );
    assert!(
        first.get("score").is_some(),
        "score key present even when null"
    );

    let (code, err) = repo.err(&["issue", "list", "--sort", "priority"]);
    assert_eq!(code, 2);
    assert_eq!(err, "", "clap rejects the value before grite runs");
}

#[test]
fn test_rank_order_json_and_resulting_backlog() {
    let repo = Repo::new();
    let [a, b, c, d] = four(&repo);

    // Short prefixes and whitespace are accepted
    let order = format!("{}, {}", &c[..8], a);
    let data = repo.ok(&["issue", "rank", "--order", &order]);
    assert_eq!(ids_of(&data["moved"]), vec![c.clone(), a.clone()]);
    assert_eq!(data["rebalanced"], Value::Array(vec![]));
    assert_eq!(data["event_ids"].as_array().unwrap().len(), 2);
    assert!(data["wal_head"].is_string());
    let ranks: Vec<&str> = data["moved"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["rank"].as_str().unwrap())
        .collect();
    assert!(ranks[0] < ranks[1]);

    // Ranked issues first, then unranked by creation order
    assert_eq!(
        repo.order(),
        vec![c.clone(), a.clone(), b.clone(), d.clone()]
    );

    // Applying the same order again is a no-op
    let data = repo.ok(&["issue", "rank", "--order", &format!("{},{}", c, a)]);
    assert_eq!(data["moved"], Value::Array(vec![]));
    assert_eq!(data["event_ids"], Value::Array(vec![]));
    assert!(data["wal_head"].is_null());

    // Reordering a subset only moves the minimum: d before c, a stays
    let data = repo.ok(&["issue", "rank", "--order", &format!("{},{},{}", d, c, a)]);
    assert_eq!(ids_of(&data["moved"]), vec![d.clone()]);
    assert_eq!(repo.order(), vec![d, c, a, b]);
}

#[test]
fn test_rank_single_moves() {
    let repo = Repo::new();
    let [a, b, c, d] = four(&repo);
    repo.ok(&[
        "issue",
        "rank",
        "--order",
        &[&a, &b, &c, &d].map(|s| s.as_str()).join(","),
    ]);

    let data = repo.ok(&["issue", "rank", &d, "--top"]);
    assert_eq!(ids_of(&data["moved"]), vec![d.clone()]);
    assert_eq!(
        repo.order(),
        vec![d.clone(), a.clone(), b.clone(), c.clone()]
    );

    repo.ok(&["issue", "rank", &d, "--bottom"]);
    assert_eq!(
        repo.order(),
        vec![a.clone(), b.clone(), c.clone(), d.clone()]
    );

    repo.ok(&["issue", "rank", &c, "--before", &a[..8]]);
    assert_eq!(
        repo.order(),
        vec![c.clone(), a.clone(), b.clone(), d.clone()]
    );

    repo.ok(&["issue", "rank", &c, "--after", &b]);
    assert_eq!(
        repo.order(),
        vec![a.clone(), b.clone(), c.clone(), d.clone()]
    );

    // Already there: no event
    let data = repo.ok(&["issue", "rank", &a, "--top"]);
    assert_eq!(data["moved"], Value::Array(vec![]));
    assert!(data["wal_head"].is_null());

    // Clear: the issue drops to the unranked tail
    let data = repo.ok(&["issue", "rank", &a, "--clear"]);
    assert_eq!(data["moved"][0]["issue_id"], a.as_str());
    assert!(data["moved"][0]["rank"].is_null());
    assert_eq!(repo.order(), vec![b, c, d, a]);
}

#[test]
fn test_rank_relative_to_unranked_issue_ranks_target_too() {
    let repo = Repo::new();
    let [a, b, c, _d] = four(&repo);
    repo.ok(&["issue", "rank", &a, "--top"]);

    let data = repo.ok(&["issue", "rank", &b, "--after", &c]);
    assert_eq!(ids_of(&data["moved"]), vec![c.clone(), b.clone()]);
    let order = repo.order();
    assert_eq!(&order[..3], &[a, c, b]);
}

#[test]
fn test_rank_argument_errors() {
    let repo = Repo::new();
    let [a, b, _c, _d] = four(&repo);

    // No position, or two positions: usage errors (exit 2)
    assert_eq!(repo.err(&["issue", "rank", &a]).0, 2);
    assert_eq!(repo.err(&["issue", "rank", &a, "--top", "--bottom"]).0, 2);
    assert_eq!(repo.err(&["issue", "rank", &a, "--order", &b]).0, 2);
    assert_eq!(repo.err(&["issue", "rank", "--top"]).0, 2);

    // Semantic errors use the JSON error envelope
    assert_eq!(
        repo.err(&["issue", "rank", &a, "--before", &a]),
        (2, "invalid_args".to_string())
    );
    assert_eq!(
        repo.err(&["issue", "rank", "--order", &format!("{},{}", a, a)]),
        (2, "invalid_args".to_string())
    );
    assert_eq!(
        repo.err(&["issue", "rank", "ffffffffffffffffffffffffffffffff", "--top"]),
        (3, "not_found".to_string())
    );
}

#[test]
fn test_score_set_clear_and_validation() {
    let repo = Repo::new();
    let [a, b, _c, _d] = four(&repo);

    let data = repo.ok(&["issue", "score", &a, "0.75"]);
    assert_eq!(data["issue_id"], a.as_str());
    assert_eq!(data["score"], 0.75);
    assert!(data["event_id"].is_string());
    assert!(data["wal_head"].is_string());

    let data = repo.ok(&["issue", "score", &b, "-1e-3"]);
    assert_eq!(data["score"], -0.001);

    let backlog = repo.backlog();
    let score_of = |id: &str| backlog.iter().find(|(i, _, _)| i == id).unwrap().2.clone();
    assert_eq!(score_of(&a), 0.75);
    assert_eq!(score_of(&b), -0.001);

    let data = repo.ok(&["issue", "score", &a, "--clear"]);
    assert!(data["score"].is_null());
    let backlog = repo.backlog();
    assert!(backlog
        .iter()
        .find(|(i, _, _)| *i == a)
        .unwrap()
        .2
        .is_null());

    assert_eq!(
        repo.err(&["issue", "score", &a, "nan"]),
        (2, "invalid_args".to_string())
    );
    assert_eq!(
        repo.err(&["issue", "score", &a, "inf"]),
        (2, "invalid_args".to_string())
    );
    assert_eq!(repo.err(&["issue", "score", &a, "high"]).0, 2);
    assert_eq!(repo.err(&["issue", "score", &a]).0, 2);
    assert_eq!(repo.err(&["issue", "score", &a, "1", "--clear"]).0, 2);
}

#[test]
fn test_show_and_export_include_rank_score_and_events() {
    let repo = Repo::new();
    let [a, _b, _c, _d] = four(&repo);
    repo.ok(&["issue", "rank", &a, "--top"]);
    repo.ok(&["issue", "score", &a, "2.5"]);

    let data = repo.ok(&["issue", "show", &a]);
    assert!(data["issue"]["rank"].is_string());
    assert_eq!(data["issue"]["score"], 2.5);
    let kinds: Vec<&Value> = data["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| &e["kind"])
        .collect();
    assert!(kinds.iter().any(|k| k["RankSet"]["rank"].is_string()));
    assert!(kinds.iter().any(|k| k["ScoreSet"]["score"] == 2.5));

    // Stored events still hash correctly (exact float round-trip)
    let check = repo.ok(&["db", "check"]);
    assert_eq!(check["corrupt_count"], 0);

    // Rebuilding the projection from the event log gives the same backlog
    let before = repo.backlog();
    repo.ok(&["rebuild"]);
    assert_eq!(repo.backlog(), before);
}

#[test]
fn test_rank_and_score_survive_wal_snapshot_rebuild() {
    // Exercises the CBOR chunk encoding of RankSet/ScoreSet: a snapshot is
    // built from the WAL, and the projection is rebuilt from that snapshot.
    let repo = Repo::new();
    let [a, b, c, _d] = four(&repo);
    repo.ok(&["issue", "rank", "--order", &format!("{},{},{}", c, a, b)]);
    repo.ok(&["issue", "score", &a, "0.1"]);
    repo.ok(&["issue", "score", &b, "-7"]);
    repo.ok(&["issue", "rank", &b, "--clear"]);
    let before = repo.backlog();

    repo.ok(&["snapshot", "create"]);
    let data = repo.ok(&["rebuild", "--from-snapshot"]);
    assert!(data["from_snapshot"].is_string());
    assert_eq!(repo.backlog(), before);
}
