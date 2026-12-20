//! Integration tests for `grite import git-bug`.

mod common;

use common::{git, Repo};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

const OPEN_ID: &str = "6f0d1c2a3b4e5f60718293a4b5c6d7e8f9012345";
const CLOSED_ID: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";

const OPEN_BODY: &str =
    "Steps to reproduce:\n1. Run `grite` in a directory with a mode-000 file.\n2. Observe the crash.";
const OPEN_COMMENT: &str = "**Bob** (imported from git-bug):\nI can reproduce this on Linux.";
const CLOSED_BODY: &str = "It would be nice to have a dark theme.";

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("git-bug")
}

fn fixture_path(id: &str) -> String {
    fixture_dir()
        .join(format!("{}.json", id))
        .to_str()
        .unwrap()
        .to_string()
}

fn issue_with_label<'a>(list: &'a Value, label: &str) -> &'a Value {
    list["issues"]
        .as_array()
        .unwrap()
        .iter()
        .find(|issue| {
            issue["labels"]
                .as_array()
                .unwrap()
                .iter()
                .any(|l| l.as_str() == Some(label))
        })
        .unwrap_or_else(|| panic!("no issue labelled {} in {}", label, list))
}

fn labels_of(issue: &Value) -> Vec<&str> {
    issue["labels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l.as_str().unwrap())
        .collect()
}

fn assert_imported_fixture(repo: &Repo) {
    let list = repo.ok(&["issue", "list"]);
    assert_eq!(list["total"], 2, "{}", list);

    let open_marker = format!("git-bug:{}", OPEN_ID);
    let open = issue_with_label(&list, &open_marker);
    assert_eq!(
        open["title"],
        "Crash when opening a file without read permissions"
    );
    assert_eq!(open["state"], "open");
    assert_eq!(open["comment_count"], 1);
    assert_eq!(labels_of(open), vec!["bug", open_marker.as_str()]);

    let closed_marker = format!("git-bug:{}", CLOSED_ID);
    let closed = issue_with_label(&list, &closed_marker);
    assert_eq!(closed["title"], "Add dark mode to the TUI");
    assert_eq!(closed["state"], "closed");
    assert_eq!(closed["comment_count"], 0);
    assert_eq!(labels_of(closed), vec![closed_marker.as_str()]);

    // Issue summaries do not carry bodies or comment text, so read the
    // materialized projection for those.
    let (proj, _) = repo.projection_snapshot();
    let open_proj = &proj[open["issue_id"].as_str().unwrap()];
    assert_eq!(open_proj["body"], OPEN_BODY);
    assert_eq!(open_proj["state"], "open");
    let comments = open_proj["comments"].as_array().unwrap();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0]["body"], OPEN_COMMENT);

    let closed_proj = &proj[closed["issue_id"].as_str().unwrap()];
    assert_eq!(closed_proj["body"], CLOSED_BODY);
    assert_eq!(closed_proj["state"], "closed");
    assert!(closed_proj["comments"].as_array().unwrap().is_empty());
}

#[test]
fn imports_directory_fixture_and_is_idempotent() {
    let tmp = TempDir::new().unwrap();
    let repo = Repo::init(&tmp.path().join("work"), &tmp.path().join("run"), None);
    let input = fixture_dir();
    let input = input.to_str().unwrap();

    let data = repo.ok(&["import", "git-bug", "--input", input]);
    assert_eq!(data["created"], 2, "{}", data);
    assert_eq!(data["skipped"], 0, "{}", data);
    assert_eq!(data["errors"], 0, "{}", data);
    assert!(data.get("dry_run").is_none(), "{}", data);
    assert!(data.get("would_create").is_none(), "{}", data);
    assert_imported_fixture(&repo);

    let before = repo.projection_snapshot();
    let head_before = repo.wal_head();
    let again = repo.ok(&["import", "git-bug", "--input", input]);
    assert_eq!(again["created"], 0, "{}", again);
    assert_eq!(again["skipped"], 2, "{}", again);
    assert_eq!(again["errors"], 0, "{}", again);
    assert_eq!(repo.ok(&["issue", "list"])["total"], 2);
    assert_eq!(
        repo.projection_snapshot(),
        before,
        "re-import changed the store"
    );
    assert_eq!(
        repo.wal_head(),
        head_before,
        "re-import appended WAL commits"
    );
}

#[test]
fn imports_json_array_file() {
    let tmp = TempDir::new().unwrap();
    let repo = Repo::init(&tmp.path().join("work"), &tmp.path().join("run"), None);

    let open = std::fs::read_to_string(fixture_path(OPEN_ID)).unwrap();
    let closed = std::fs::read_to_string(fixture_path(CLOSED_ID)).unwrap();
    let array = tmp.path().join("bugs.json");
    std::fs::write(&array, format!("[{}, {}]", open, closed)).unwrap();

    let data = repo.ok(&["import", "git-bug", "--input", array.to_str().unwrap()]);
    assert_eq!(data["created"], 2, "{}", data);
    assert_eq!(data["skipped"], 0, "{}", data);
    assert_eq!(data["errors"], 0, "{}", data);
    assert_imported_fixture(&repo);

    let again = repo.ok(&["import", "git-bug", "--input", array.to_str().unwrap()]);
    assert_eq!(again["created"], 0, "{}", again);
    assert_eq!(again["skipped"], 2, "{}", again);
    assert_eq!(again["errors"], 0, "{}", again);
}

#[test]
fn dry_run_does_not_change_issue_count() {
    let tmp = TempDir::new().unwrap();
    let repo = Repo::init(&tmp.path().join("work"), &tmp.path().join("run"), None);
    let input = fixture_dir();
    let input = input.to_str().unwrap();

    let dry = repo.ok(&["import", "git-bug", "--input", input, "--dry-run"]);
    assert_eq!(dry["created"], 0, "{}", dry);
    assert_eq!(dry["skipped"], 0, "{}", dry);
    assert_eq!(dry["errors"], 0, "{}", dry);
    assert_eq!(dry["dry_run"], true, "{}", dry);
    assert_eq!(dry["would_create"], 2, "{}", dry);
    assert_eq!(repo.ok(&["issue", "list"])["total"], 0);
    assert_eq!(repo.wal_head(), None);

    // Human output says what would be created.
    let out = repo.run(&["import", "git-bug", "--input", input, "--dry-run"]);
    assert!(
        out.status.success(),
        "dry-run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("would create:"), "{}", stdout);
    assert!(
        stdout.contains("Crash when opening a file without read permissions"),
        "{}",
        stdout
    );
    assert!(
        stdout.contains(&format!("git-bug:{}", OPEN_ID)),
        "{}",
        stdout
    );
    assert!(stdout.contains("Dry run: 2 would be created"), "{}", stdout);
    assert_eq!(repo.ok(&["issue", "list"])["total"], 0);

    // After a real import, dry-run skips the existing issues.
    let real = repo.ok(&["import", "git-bug", "--input", input]);
    assert_eq!(real["created"], 2, "{}", real);
    let dry_again = repo.ok(&["import", "git-bug", "--input", input, "--dry-run"]);
    assert_eq!(dry_again["created"], 0, "{}", dry_again);
    assert_eq!(dry_again["skipped"], 2, "{}", dry_again);
    assert_eq!(dry_again["errors"], 0, "{}", dry_again);
    assert_eq!(dry_again["would_create"], 0, "{}", dry_again);
    assert_eq!(repo.ok(&["issue", "list"])["total"], 2);
}

#[test]
fn rejects_invalid_input() {
    let tmp = TempDir::new().unwrap();
    let repo = Repo::init(&tmp.path().join("work"), &tmp.path().join("run"), None);

    let bad = tmp.path().join("bad.json");
    std::fs::write(&bad, r#"{"id": "not-an-array"}"#).unwrap();
    let out = repo
        .cmd(
            &[
                "--json",
                "import",
                "git-bug",
                "--input",
                bad.to_str().unwrap(),
            ],
            true,
        )
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err: Value = serde_json::from_slice(&out.stderr).unwrap_or_else(|e| {
        panic!(
            "error output is not a JSON envelope ({}): {}",
            e,
            String::from_utf8_lossy(&out.stderr)
        )
    });
    assert_eq!(err["ok"], false);
    assert_eq!(err["error"]["code"], "invalid_args", "{}", err);

    let missing = tmp.path().join("does-not-exist");
    let out = repo
        .cmd(
            &[
                "--json",
                "import",
                "git-bug",
                "--input",
                missing.to_str().unwrap(),
            ],
            true,
        )
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(err["error"]["code"], "invalid_args", "{}", err);

    // clap requires exactly one of --input / --from-repo.
    let out = repo
        .cmd(&["--json", "import", "git-bug"], true)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let out = repo
        .cmd(
            &[
                "--json",
                "import",
                "git-bug",
                "--input",
                bad.to_str().unwrap(),
                "--from-repo",
            ],
            true,
        )
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn from_repo_reports_missing_git_bug() {
    let tmp = TempDir::new().unwrap();
    let repo = Repo::init(&tmp.path().join("work"), &tmp.path().join("run"), None);
    let empty = tmp.path().join("empty-path");
    std::fs::create_dir_all(&empty).unwrap();

    let out = repo
        .cmd(&["--json", "import", "git-bug", "--from-repo"], true)
        .env("PATH", &empty)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "expected --from-repo to fail without git"
    );
    let err: Value = serde_json::from_slice(&out.stderr).unwrap_or_else(|e| {
        panic!(
            "error output is not a JSON envelope ({}): {}",
            e,
            String::from_utf8_lossy(&out.stderr)
        )
    });
    assert_eq!(err["ok"], false, "{}", err);
    assert_eq!(err["error"]["code"], "io_error", "{}", err);
    let message = err["error"]["message"].as_str().unwrap();
    assert!(message.contains("git bug"), "{}", message);
    assert!(
        message.contains("git-bug") && message.contains("--input"),
        "{}",
        message
    );
}

fn git_bug_available() -> bool {
    Command::new("git")
        .args(["bug", "version"])
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

#[test]
fn from_repo_imports_git_bug_repository() {
    if !git_bug_available() {
        eprintln!("skipping from_repo_imports_git_bug_repository: `git bug` is not installed");
        return;
    }

    let tmp = TempDir::new().unwrap();
    let repo = Repo::init(&tmp.path().join("work"), &tmp.path().join("run"), None);
    let dir = &repo.dir;
    git(dir, &["config", "user.name", "Test"]);
    git(dir, &["config", "user.email", "test@example.com"]);
    git(dir, &["commit", "--allow-empty", "-m", "init"]);
    git(
        dir,
        &[
            "bug",
            "user",
            "new",
            "--name",
            "Alice",
            "--email",
            "alice@example.com",
            "--non-interactive",
        ],
    );
    git(
        dir,
        &[
            "bug",
            "bug",
            "new",
            "--title",
            "Open bug",
            "--message",
            "Open description",
            "--non-interactive",
        ],
    );
    git(
        dir,
        &[
            "bug",
            "bug",
            "new",
            "--title",
            "Closed bug",
            "--message",
            "Closed description",
            "--non-interactive",
        ],
    );

    let list_out = Command::new("git")
        .args(["bug", "bug", "--format", "json"])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        list_out.status.success(),
        "git bug list failed: {}",
        String::from_utf8_lossy(&list_out.stderr)
    );
    let bugs: Value = serde_json::from_slice(&list_out.stdout).unwrap();
    let bugs = bugs.as_array().unwrap();
    assert_eq!(bugs.len(), 2, "{}", Value::Array(bugs.clone()));
    let id_for = |title: &str| -> String {
        bugs.iter()
            .find(|bug| bug["title"] == title)
            .and_then(|bug| bug["id"].as_str())
            .unwrap_or_else(|| {
                panic!(
                    "bug {:?} not found in {}",
                    title,
                    Value::Array(bugs.clone())
                )
            })
            .to_string()
    };
    let open_id = id_for("Open bug");
    let closed_id = id_for("Closed bug");

    git(
        dir,
        &[
            "bug",
            "bug",
            "comment",
            "new",
            &open_id,
            "--message",
            "A comment",
            "--non-interactive",
        ],
    );
    git(dir, &["bug", "bug", "label", "new", &open_id, "bug"]);
    git(dir, &["bug", "bug", "status", "close", &closed_id]);

    let data = repo.ok(&["import", "git-bug", "--from-repo"]);
    assert_eq!(data["created"], 2, "{}", data);
    assert_eq!(data["skipped"], 0, "{}", data);
    assert_eq!(data["errors"], 0, "{}", data);

    let list = repo.ok(&["issue", "list"]);
    assert_eq!(list["total"], 2, "{}", list);

    let open_marker = format!("git-bug:{}", open_id);
    let open = issue_with_label(&list, &open_marker);
    assert_eq!(open["title"], "Open bug");
    assert_eq!(open["state"], "open");
    assert_eq!(open["comment_count"], 1);
    let open_labels = labels_of(open);
    assert!(open_labels.contains(&"bug"), "{:?}", open_labels);
    assert!(
        open_labels.contains(&open_marker.as_str()),
        "{:?}",
        open_labels
    );

    let closed_marker = format!("git-bug:{}", closed_id);
    let closed = issue_with_label(&list, &closed_marker);
    assert_eq!(closed["title"], "Closed bug");
    assert_eq!(closed["state"], "closed");

    let (proj, _) = repo.projection_snapshot();
    let open_proj = &proj[open["issue_id"].as_str().unwrap()];
    assert_eq!(open_proj["body"], "Open description");
    assert_eq!(
        open_proj["comments"][0]["body"],
        "**Alice** (imported from git-bug):\nA comment"
    );
    let closed_proj = &proj[closed["issue_id"].as_str().unwrap()];
    assert_eq!(closed_proj["body"], "Closed description");
    assert_eq!(closed_proj["state"], "closed");

    let again = repo.ok(&["import", "git-bug", "--from-repo"]);
    assert_eq!(again["created"], 0, "{}", again);
    assert_eq!(again["skipped"], 2, "{}", again);
    assert_eq!(again["errors"], 0, "{}", again);
}
