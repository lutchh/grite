//! WAL merge and push-retry tests for `SyncManager`, using two clones of a
//! temporary bare remote.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use libgrite_core::hash::compute_event_id;
use libgrite_core::types::event::{Event, EventKind};
use libgrite_core::types::ids::{generate_issue_id, ActorId, EventId};
use libgrite_git::{SyncManager, WalManager};
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap()
        .status;
    assert!(status.success(), "git {:?} failed", args);
}

struct Clone {
    git_dir: PathBuf,
    actor: ActorId,
}

impl Clone {
    fn new(root: &Path, name: &str, remote: &Path, actor_byte: u8) -> Self {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q"]);
        git(&dir, &["remote", "add", "origin", remote.to_str().unwrap()]);
        Self {
            git_dir: dir.join(".git"),
            actor: [actor_byte; 16],
        }
    }

    fn wal(&self) -> WalManager {
        WalManager::open(&self.git_dir).unwrap()
    }

    fn sync_mgr(&self) -> SyncManager {
        SyncManager::open(&self.git_dir).unwrap()
    }

    /// Append one comment-like event and return its id.
    fn append(&self, ts: u64, body: &str) -> EventId {
        let kind = EventKind::CommentAdded {
            body: body.to_string(),
        };
        let issue = generate_issue_id();
        let id = compute_event_id(&issue, &self.actor, ts, None, &kind);
        let event = Event::new(id, issue, self.actor, ts, None, kind);
        self.wal().append(&self.actor, &[event]).unwrap();
        id
    }

    fn event_ids(&self) -> Vec<EventId> {
        self.wal()
            .read_all()
            .unwrap()
            .iter()
            .map(|e| e.event_id)
            .collect()
    }
}

fn setup() -> (TempDir, Clone, Clone) {
    let tmp = TempDir::new().unwrap();
    let remote = tmp.path().join("remote.git");
    std::fs::create_dir_all(&remote).unwrap();
    git(&remote, &["init", "-q", "--bare"]);
    let a = Clone::new(tmp.path(), "a", &remote, 0xaa);
    let b = Clone::new(tmp.path(), "b", &remote, 0xbb);
    (tmp, a, b)
}

fn as_set(ids: &[EventId]) -> HashSet<EventId> {
    ids.iter().copied().collect()
}

#[test]
fn diverged_histories_merge_to_union_without_loss() {
    let (_tmp, a, b) = setup();
    let a1 = a.append(1000, "a1");
    let a2 = a.append(1001, "a2");
    a.sync_mgr().push("origin", &a.actor).unwrap();

    // B has independent history (no common ancestor with A).
    let b1 = b.append(1002, "b1");
    let b2 = b.append(1003, "b2");

    let pull = b.sync_mgr().pull("origin", &b.actor).unwrap();
    assert_eq!(pull.events_pulled, 2);
    assert_eq!(pull.events_rebased, 2);

    // Remote history is kept as-is, B's events come after it in B's order.
    assert_eq!(b.event_ids(), vec![a1, a2, b1, b2]);
    let head = b.wal().head().unwrap().unwrap();
    let remote_head = pull.remote_wal_head.unwrap();
    assert!(b.wal().is_descendant_of(head, remote_head).unwrap());

    // Pulling again is a no-op.
    let again = b.sync_mgr().pull("origin", &b.actor).unwrap();
    assert_eq!((again.events_pulled, again.events_rebased), (0, 0));
    assert_eq!(b.wal().head().unwrap(), Some(head));

    // The push is now a fast-forward, and A converges by fast-forwarding.
    let push = b.sync_mgr().push("origin", &b.actor).unwrap();
    assert_eq!(push.attempts, 1);
    assert!(!push.rebased);
    let pull_a = a.sync_mgr().pull("origin", &a.actor).unwrap();
    assert_eq!((pull_a.events_pulled, pull_a.events_rebased), (2, 0));
    assert_eq!(a.wal().head().unwrap(), Some(head));
}

#[test]
fn diverged_after_common_base_only_reappends_local_events() {
    let (_tmp, a, b) = setup();
    let base = a.append(1000, "base");
    a.sync_mgr().sync("origin", &a.actor).unwrap();
    b.sync_mgr().sync("origin", &b.actor).unwrap();
    assert_eq!(b.event_ids(), vec![base]);

    let a1 = a.append(2000, "a1");
    let b1 = b.append(2001, "b1");
    a.sync_mgr().sync("origin", &a.actor).unwrap();
    let (pull, push) = b.sync_mgr().sync("origin", &b.actor).unwrap();
    assert_eq!((pull.events_pulled, pull.events_rebased), (1, 1));
    assert!(push.success);
    assert_eq!(b.event_ids(), vec![base, a1, b1]);

    a.sync_mgr().sync("origin", &a.actor).unwrap();
    assert_eq!(a.event_ids(), b.event_ids());
}

/// The remote advances between our fetch and our push: the first push is
/// rejected, sync fetches, merges and retries.
#[test]
fn push_rejected_by_race_is_retried_after_merge() {
    let (_tmp, a, b) = setup();
    a.append(1000, "a1");
    a.sync_mgr().push("origin", &a.actor).unwrap();
    b.sync_mgr().pull("origin", &b.actor).unwrap();

    // Both append; A wins the race to the remote.
    let a2 = a.append(2000, "a2");
    let b2 = b.append(2001, "b2");
    a.sync_mgr().push("origin", &a.actor).unwrap();

    // B pushes without pulling first (stale view of the remote).
    let push = b.sync_mgr().push("origin", &b.actor).unwrap();
    assert!(push.success);
    assert_eq!(push.attempts, 2, "first attempt should be rejected");
    assert!(push.rebased);
    assert_eq!(push.events_rebased, 1);
    assert_eq!(push.events_pulled, 1);

    let ids = as_set(&b.event_ids());
    assert!(ids.contains(&a2) && ids.contains(&b2));

    a.sync_mgr().pull("origin", &a.actor).unwrap();
    assert_eq!(a.event_ids(), b.event_ids());
}

#[test]
fn fetch_from_remote_without_wal_is_not_an_error() {
    let (_tmp, a, _b) = setup();
    assert_eq!(a.sync_mgr().fetch("origin").unwrap(), None);
    let pull = a.sync_mgr().pull("origin", &a.actor).unwrap();
    assert_eq!(pull.events_pulled, 0);
    assert!(pull.new_wal_head.is_none());

    // Nothing to push either, but that is fine.
    let push = a.sync_mgr().push("origin", &a.actor).unwrap();
    assert_eq!(push.attempts, 0);
}

#[test]
fn fetch_does_not_touch_local_wal() {
    let (_tmp, a, b) = setup();
    a.append(1000, "a1");
    a.sync_mgr().push("origin", &a.actor).unwrap();
    b.append(1001, "b1");
    let before = b.wal().head().unwrap();

    let remote = b.sync_mgr().fetch("origin").unwrap();
    assert!(remote.is_some());
    assert_eq!(b.wal().head().unwrap(), before, "fetch moved the local WAL");
}

#[test]
fn compare_and_set_head_refuses_stale_expectation() {
    let (_tmp, a, _b) = setup();
    a.append(1000, "a1");
    let first = a.wal().head().unwrap().unwrap();
    a.append(1001, "a2");
    let second = a.wal().head().unwrap().unwrap();

    // Expecting the old head must fail and leave the ref alone.
    assert!(!a
        .wal()
        .compare_and_set_head(Some(first), first, "test")
        .unwrap());
    assert_eq!(a.wal().head().unwrap(), Some(second));
    // Creating a ref that already exists must fail too.
    assert!(!a.wal().compare_and_set_head(None, first, "test").unwrap());
    assert!(a
        .wal()
        .compare_and_set_head(Some(second), first, "test")
        .unwrap());
}
