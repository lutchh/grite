//! Two-clone sync tests against a temporary bare remote.
//!
//! These exercise the promise that humans and agents can share work with
//! plain `grite sync`: concurrent appends from two clones are merged (union
//! of events), both clones end up with identical projections, and repeated
//! syncs are idempotent.

mod common;

use common::{bare_remote, remote_wal_head, Repo};
use std::collections::BTreeSet;
use tempfile::TempDir;

struct Fixture {
    _tmp: TempDir,
    remote: std::path::PathBuf,
    a: Repo,
    b: Repo,
}

fn fixture() -> Fixture {
    let tmp = TempDir::new().unwrap();
    let remote = bare_remote(&tmp.path().join("remote.git"));
    let runtime = tmp.path().join("run");
    let a = Repo::init(&tmp.path().join("a"), &runtime, Some(&remote));
    let b = Repo::init(&tmp.path().join("b"), &runtime, Some(&remote));
    Fixture {
        _tmp: tmp,
        remote,
        a,
        b,
    }
}

fn assert_converged(f: &Fixture) {
    let (proj_a, events_a) = f.a.projection_snapshot();
    let (proj_b, events_b) = f.b.projection_snapshot();
    assert_eq!(events_a, events_b, "clones hold different event sets");
    assert_eq!(proj_a, proj_b, "clones have different projections");

    let head_a = f.a.wal_head();
    assert!(head_a.is_some());
    assert_eq!(head_a, f.b.wal_head(), "local WAL heads differ");
    assert_eq!(head_a, remote_wal_head(&f.remote), "remote WAL is behind");

    // The WAL holds every projected event exactly once.
    for repo in [&f.a, &f.b] {
        let wal_ids = repo.wal_event_ids();
        let unique: BTreeSet<_> = wal_ids.iter().cloned().collect();
        assert_eq!(unique.len(), wal_ids.len(), "duplicate events in WAL");
        let unique: Vec<_> = unique.into_iter().collect();
        assert_eq!(unique, events_a, "WAL and projection disagree");
    }
}

/// Both clones add issues and comments, then sync in the given order.
fn concurrent_issues_and_comments(a_first: bool) {
    let f = fixture();

    let a1 = f.a.create_issue("A: first issue", &["bug"]);
    f.a.comment(&a1, "comment from A");
    let b1 = f.b.create_issue("B: first issue", &["feature"]);
    f.b.comment(&b1, "comment from B");
    f.b.comment(&b1, "second comment from B");

    let (first, second) = if a_first { (&f.a, &f.b) } else { (&f.b, &f.a) };
    first.ok(&["sync"]);
    let data = second.ok(&["sync"]);
    assert_eq!(data["push_success"], true, "second push failed: {}", data);
    first.ok(&["sync"]);

    assert_converged(&f);
    let (proj, events) = f.a.projection_snapshot();
    assert_eq!(proj.as_object().unwrap().len(), 2);
    assert_eq!(events.len(), 5);
    assert_eq!(proj[&b1]["comments"].as_array().unwrap().len(), 2);
    assert_eq!(proj[&a1]["comments"].as_array().unwrap().len(), 1);

    // The CLI read path sees the merged state too.
    for repo in [&f.a, &f.b] {
        let list = repo.ok(&["issue", "list"]);
        assert_eq!(list["total"], 2, "{}", list);
        let show = repo.ok(&["issue", "show", &b1]);
        assert_eq!(show["issue"]["comment_count"], 2);
    }

    // Repeated sync is idempotent: nothing pulled, nothing rebased,
    // nothing applied, heads and projections unchanged.
    let before = (f.a.wal_head(), f.a.projection_snapshot());
    for _ in 0..2 {
        for repo in [&f.a, &f.b] {
            let data = repo.ok(&["sync"]);
            assert_eq!(data["pull_events"], 0, "{}", data);
            assert_eq!(data["push_rebased"], false, "{}", data);
            assert_eq!(data["events_applied"], 0, "{}", data);
        }
    }
    assert_converged(&f);
    assert_eq!(before, (f.a.wal_head(), f.a.projection_snapshot()));
}

#[test]
fn sync_a_then_b_merges_both_clones() {
    concurrent_issues_and_comments(true);
}

#[test]
fn sync_b_then_a_merges_both_clones() {
    concurrent_issues_and_comments(false);
}

/// Both clones edit the same issue concurrently after a first exchange.
#[test]
fn concurrent_edits_on_shared_issue_converge() {
    let f = fixture();
    let shared = f.a.create_issue("shared", &["triage"]);
    f.a.ok(&["sync"]);
    f.b.ok(&["sync"]);

    // Concurrent edits on both sides.
    f.a.comment(&shared, "A says hi");
    f.a.ok(&["issue", "label", "add", &shared, "--label", "from-a"]);
    f.a.ok(&["issue", "close", &shared]);
    f.b.comment(&shared, "B says hi");
    f.b.ok(&["issue", "update", &shared, "--title", "renamed by B"]);
    f.b.ok(&["issue", "label", "remove", &shared, "--label", "triage"]);

    f.b.ok(&["sync"]);
    f.a.ok(&["sync"]);
    f.b.ok(&["sync"]);

    assert_converged(&f);
    let (proj, _) = f.b.projection_snapshot();
    let issue = &proj[&shared];
    assert_eq!(issue["comments"].as_array().unwrap().len(), 2);
    assert_eq!(issue["title"], "renamed by B");
    assert_eq!(issue["state"], "closed");
    let labels: Vec<_> = issue["labels"].as_array().unwrap().iter().collect();
    assert_eq!(labels, vec!["from-a"]);
}

/// `grite sync --pull` applies remote events to the local projection.
#[test]
fn pull_projects_remote_events() {
    let f = fixture();
    let a1 = f.a.create_issue("from A", &[]);
    f.a.comment(&a1, "hello");
    f.a.ok(&["sync", "--push"]);

    let b1 = f.b.create_issue("from B", &[]);

    let data = f.b.ok(&["sync", "--pull"]);
    assert_eq!(data["events"], 2, "{}", data);
    assert_eq!(data["events_applied"], 2, "{}", data);

    let list = f.b.ok(&["issue", "list"]);
    assert_eq!(list["total"], 2, "pulled issue not projected: {}", list);
    let show = f.b.ok(&["issue", "show", &a1]);
    assert_eq!(show["issue"]["comment_count"], 1);
    // B's own unpushed issue survives the pull.
    f.b.ok(&["issue", "show", &b1]);

    // Pulling again is a no-op.
    let data = f.b.ok(&["sync", "--pull"]);
    assert_eq!(data["events"], 0, "{}", data);
    assert_eq!(data["events_applied"], 0, "{}", data);
}

/// `grite sync --push` after the remote advanced must merge and retry
/// rather than fail, and must not lose local events.
#[test]
fn push_after_remote_advanced_merges_and_retries() {
    let f = fixture();
    f.a.create_issue("from A", &[]);
    f.a.ok(&["sync", "--push"]);

    let b1 = f.b.create_issue("from B", &[]);
    f.b.comment(&b1, "only on B");

    let data = f.b.ok(&["sync", "--push"]);
    assert_eq!(data["success"], true, "{}", data);
    assert_eq!(data["rebased"], true, "{}", data);
    assert_eq!(data["events_rebased"], 2, "{}", data);
    assert_eq!(data["events_applied"], 1, "{}", data);

    f.a.ok(&["sync", "--pull"]);
    assert_converged(&f);
}

/// A clone that has never pushed can sync against an empty remote, and a
/// fresh clone with no local events picks everything up.
#[test]
fn fresh_clone_catches_up() {
    let f = fixture();
    let a1 = f.a.create_issue("from A", &[]);
    f.a.comment(&a1, "c1");
    f.a.ok(&["sync"]);

    let data = f.b.ok(&["sync"]);
    assert_eq!(data["pull_events"], 2, "{}", data);
    assert_eq!(data["events_applied"], 2, "{}", data);
    assert_converged(&f);
}
