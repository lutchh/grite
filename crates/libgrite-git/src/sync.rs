//! Push/pull sync operations for the WAL and snapshots
//!
//! # Algorithm
//!
//! The WAL (`refs/grite/wal`) is an append-only chain of commits. Two clones
//! that append concurrently end up with divergent chains. Sync merges them:
//!
//! 1. **Fetch** the remote WAL into a remote-tracking ref
//!    (`refs/grite-remotes/<remote>/wal`). The local `refs/grite/wal` is never
//!    overwritten by a fetch, so local events cannot be lost there.
//! 2. **Merge** the remote WAL into the local one:
//!    - remote has nothing new (equal, or local is ahead): nothing to do;
//!    - local is behind: fast-forward to the remote head;
//!    - diverged: take the remote chain as-is and re-append, in one new
//!      commit on top of the remote head, every local event (since the merge
//!      base) whose `event_id` the remote does not already have, in their
//!      original local order.
//!
//!    The result is the union of both event sets. Remote history is never
//!    rewritten, so the next push is a fast-forward. The local ref is moved
//!    with a compare-and-swap so a concurrent local append is never dropped.
//! 3. **Push** `refs/grite/wal` (fast-forward only). If the remote moved in
//!    the meantime the push is rejected; fetch, merge and push again, with a
//!    bounded number of attempts and exponential backoff.
//!
//! Projection order does not depend on WAL order: the materialized view is
//! rebuilt in canonical `(issue_id, ts, actor, event_id)` order, so both
//! clones end up with identical projections.

use git2::{FetchOptions, Oid, PushOptions, RemoteCallbacks, Repository};
use libgrite_core::types::ids::ActorId;
use std::cell::RefCell;
use std::collections::HashSet;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use crate::wal::{WalManager, WAL_REF};
use crate::GitError;

/// Namespace for remote-tracking copies of the remote WAL. It lives outside
/// `refs/grite/` so it is never pushed back and never shows up as a branch.
pub const REMOTE_TRACKING_PREFIX: &str = "refs/grite-remotes/";

/// Maximum number of push attempts (each retry fetches and merges first).
pub const MAX_PUSH_ATTEMPTS: usize = 5;

/// Maximum number of times a merge retries because the local WAL moved
/// concurrently (another local process appended).
const MAX_LOCAL_RACE_ATTEMPTS: usize = 5;

/// Non-WAL grite refs fetched from the remote (snapshots and locks).
const AUX_FETCH_REFSPECS: [&str; 2] = [
    "refs/grite/snapshots/*:refs/grite/snapshots/*",
    "refs/grite/locks/*:refs/grite/locks/*",
];

/// Result of a pull operation
#[derive(Debug)]
pub struct PullResult {
    /// Whether the pull succeeded
    pub success: bool,
    /// Local WAL head after the pull
    pub new_wal_head: Option<Oid>,
    /// Remote WAL head that was fetched (None if the remote has no WAL)
    pub remote_wal_head: Option<Oid>,
    /// Number of remote events that were new to the local WAL
    pub events_pulled: usize,
    /// Number of local-only events re-appended on top of the remote head
    pub events_rebased: usize,
    /// Message describing what happened
    pub message: String,
}

/// Result of a push operation
#[derive(Debug)]
pub struct PushResult {
    /// Whether the WAL push succeeded
    pub success: bool,
    /// Whether local events had to be re-appended on top of the remote head
    pub rebased: bool,
    /// Number of local-only events re-appended on top of the remote head
    pub events_rebased: usize,
    /// Remote events merged into the local WAL while retrying
    pub events_pulled: usize,
    /// Number of WAL push attempts made (0 if there was no local WAL)
    pub attempts: usize,
    /// Local WAL head after the push
    pub wal_head: Option<Oid>,
    /// Non-WAL refs (snapshots, locks) the remote refused, with reasons
    pub rejected_refs: Vec<String>,
    /// Message describing what happened
    pub message: String,
}

/// Outcome of merging a fetched remote WAL head into the local WAL
#[derive(Debug, Clone, Copy, Default)]
pub struct MergeResult {
    /// Local WAL head after the merge
    pub wal_head: Option<Oid>,
    /// Remote events that were new to the local WAL
    pub events_pulled: usize,
    /// Local-only events re-appended on top of the remote head
    pub events_rebased: usize,
}

/// Outcome of one `git push` call
struct PushOutcome {
    /// Refs the remote refused, as `"<ref>: <reason>"`
    rejected: Vec<String>,
    /// Set if libgit2 aborted the push because an update was not a fast-forward
    aborted_non_ff: Option<String>,
}

/// Outcome of a single push of `refs/grite/wal`
enum WalPush {
    Pushed,
    Rejected(String),
}

/// Manager for sync operations
pub struct SyncManager {
    repo: Repository,
    git_dir: std::path::PathBuf,
}

impl SyncManager {
    /// Open a sync manager for the repository
    pub fn open(git_dir: &Path) -> Result<Self, GitError> {
        let repo_path = git_dir.parent().ok_or(GitError::NotARepo)?;
        let repo = Repository::open(repo_path)?;
        Ok(Self {
            repo,
            git_dir: git_dir.to_path_buf(),
        })
    }

    /// Name of the remote-tracking ref holding `remote`'s WAL head.
    pub fn remote_tracking_ref(remote_name: &str) -> String {
        format!("{}{}/wal", REMOTE_TRACKING_PREFIX, remote_name)
    }

    fn callbacks(&self) -> Result<RemoteCallbacks<'static>, GitError> {
        let config = self.repo.config()?;
        let mut callbacks = RemoteCallbacks::new();
        callbacks.credentials(move |url, username_from_url, allowed_types| {
            if allowed_types.contains(git2::CredentialType::SSH_KEY) {
                return git2::Cred::ssh_key_from_agent(username_from_url.unwrap_or("git"));
            }
            if allowed_types.contains(git2::CredentialType::USER_PASS_PLAINTEXT) {
                if let Ok(cred) = git2::Cred::credential_helper(&config, url, username_from_url) {
                    return Ok(cred);
                }
            }
            if allowed_types.contains(git2::CredentialType::USERNAME) {
                return git2::Cred::username(username_from_url.unwrap_or("git"));
            }
            Err(git2::Error::from_str("no supported authentication method"))
        });
        Ok(callbacks)
    }

    /// Fetch the remote's grite refs.
    ///
    /// The remote WAL is fetched into the remote-tracking ref (never into
    /// `refs/grite/wal`); snapshots and locks are fetched as before.
    /// Returns the remote WAL head, or `None` if the remote has no WAL.
    pub fn fetch(&self, remote_name: &str) -> Result<Option<Oid>, GitError> {
        let tracking = Self::remote_tracking_ref(remote_name);
        if !git2::Reference::is_valid_name(&tracking) {
            return Err(GitError::Sync(format!(
                "invalid remote name '{}'",
                remote_name
            )));
        }
        let mut remote = self.repo.find_remote(remote_name)?;

        // Drop the previous tracking ref so a remote without a WAL is seen as such.
        if let Ok(mut r) = self.repo.find_reference(&tracking) {
            r.delete()?;
        }

        let wal_spec = format!("+{}:{}", WAL_REF, tracking);
        let mut refspecs: Vec<&str> = vec![wal_spec.as_str()];
        refspecs.extend(AUX_FETCH_REFSPECS);

        let mut callbacks = self.callbacks()?;
        callbacks.transfer_progress(|_stats| true);
        let mut fetch_options = FetchOptions::new();
        fetch_options.remote_callbacks(callbacks);
        remote.fetch(&refspecs, Some(&mut fetch_options), None)?;

        match self.repo.find_reference(&tracking) {
            Ok(r) => Ok(r.target()),
            Err(e) if e.code() == git2::ErrorCode::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Merge a fetched remote WAL head into the local WAL (union of events).
    ///
    /// See the module documentation for the algorithm. Local events are never
    /// dropped: the local ref only moves to a commit whose history contains
    /// every event of the previous local head.
    pub fn merge_remote_wal(
        &self,
        remote_head: Option<Oid>,
        actor_id: &ActorId,
    ) -> Result<MergeResult, GitError> {
        let wal = WalManager::open(&self.git_dir)?;
        let Some(remote) = remote_head else {
            return Ok(MergeResult {
                wal_head: wal.head()?,
                ..Default::default()
            });
        };

        for _ in 0..MAX_LOCAL_RACE_ATTEMPTS {
            let local = wal.head()?;
            let (new_head, events_pulled, events_rebased) = match local {
                None => (remote, wal.read_range(remote, None)?.len(), 0),
                Some(l) if l == remote || wal.is_descendant_of(l, remote)? => {
                    // Remote has nothing we don't have.
                    return Ok(MergeResult {
                        wal_head: Some(l),
                        ..Default::default()
                    });
                }
                Some(l) if wal.is_descendant_of(remote, l)? => {
                    // Fast-forward.
                    (remote, wal.read_range(remote, Some(l))?.len(), 0)
                }
                Some(l) => {
                    // Diverged: re-append local-only events on the remote head.
                    let base = wal.merge_base(l, remote)?;
                    let remote_new = wal.read_range(remote, base)?;
                    let remote_ids: HashSet<_> = remote_new.iter().map(|e| e.event_id).collect();
                    let mut seen = HashSet::new();
                    let local_only: Vec<_> = wal
                        .read_range(l, base)?
                        .into_iter()
                        .filter(|e| !remote_ids.contains(&e.event_id) && seen.insert(e.event_id))
                        .collect();
                    let head = if local_only.is_empty() {
                        remote
                    } else {
                        wal.create_commit(Some(remote), actor_id, &local_only)?
                    };
                    (head, remote_new.len(), local_only.len())
                }
            };

            if wal.compare_and_set_head(local, new_head, "grite sync: merge remote WAL")? {
                return Ok(MergeResult {
                    wal_head: Some(new_head),
                    events_pulled,
                    events_rebased,
                });
            }
            // The local WAL moved (concurrent append); start over.
        }

        Err(GitError::Sync(
            "local WAL kept changing while merging the remote WAL".to_string(),
        ))
    }

    /// Pull: fetch the remote WAL and merge it into the local WAL.
    pub fn pull(&self, remote_name: &str, actor_id: &ActorId) -> Result<PullResult, GitError> {
        let remote_head = self.fetch(remote_name)?;
        let merge = self.merge_remote_wal(remote_head, actor_id)?;

        let message = match (merge.events_pulled, merge.events_rebased) {
            (0, 0) => "Already up to date".to_string(),
            (p, 0) => format!("Pulled {} new events", p),
            (p, r) => format!(
                "Pulled {} new events; re-appended {} local events on top of remote",
                p, r
            ),
        };

        Ok(PullResult {
            success: true,
            new_wal_head: merge.wal_head,
            remote_wal_head: remote_head,
            events_pulled: merge.events_pulled,
            events_rebased: merge.events_rebased,
            message,
        })
    }

    /// Push `refs/grite/wal` once. Rejections (non-fast-forward, refused by
    /// the remote) are returned as `WalPush::Rejected`; transport errors are
    /// returned as errors.
    fn push_wal_once(&self, remote_name: &str) -> Result<WalPush, GitError> {
        let spec = format!("{}:{}", WAL_REF, WAL_REF);
        let outcome = self.push_refspecs(remote_name, &[spec])?;
        let mut reasons = outcome.rejected;
        reasons.extend(outcome.aborted_non_ff);
        if reasons.is_empty() {
            Ok(WalPush::Pushed)
        } else {
            Ok(WalPush::Rejected(reasons.join("; ")))
        }
    }

    /// Push the given refspecs in one go.
    fn push_refspecs(
        &self,
        remote_name: &str,
        refspecs: &[String],
    ) -> Result<PushOutcome, GitError> {
        let mut remote = self.repo.find_remote(remote_name)?;
        let rejections: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let rejections_cb = Rc::clone(&rejections);

        let mut callbacks = self.callbacks()?;
        callbacks.push_update_reference(move |refname, status| {
            if let Some(msg) = status {
                rejections_cb
                    .borrow_mut()
                    .push(format!("{}: {}", refname, msg));
            }
            Ok(())
        });
        let mut push_options = PushOptions::new();
        push_options.remote_callbacks(callbacks);

        let specs: Vec<&str> = refspecs.iter().map(String::as_str).collect();
        match remote.push(&specs, Some(&mut push_options)) {
            Ok(()) => {}
            // libgit2 refuses non-fast-forward updates client-side, before
            // sending anything, and aborts the whole push.
            Err(e) if e.code() == git2::ErrorCode::NotFastForward => {
                return Ok(PushOutcome {
                    rejected: Vec::new(),
                    aborted_non_ff: Some(e.message().to_string()),
                });
            }
            Err(e) => return Err(e.into()),
        }
        let rejected = rejections.borrow().clone();
        Ok(PushOutcome {
            rejected,
            aborted_non_ff: None,
        })
    }

    /// Push grite refs to a remote, merging and retrying if the remote moved.
    ///
    /// The WAL is pushed fast-forward only. If the remote rejects it, the
    /// remote WAL is fetched and merged (see [`SyncManager::merge_remote_wal`])
    /// and the push is retried, up to [`MAX_PUSH_ATTEMPTS`] times with
    /// exponential backoff. If every attempt is rejected the call fails with
    /// [`GitError::PushRejected`]; local events stay in the local WAL.
    ///
    /// Other grite refs (snapshots, locks) are pushed afterwards on a best
    /// effort basis; refusals are reported in `rejected_refs`.
    pub fn push(&self, remote_name: &str, actor_id: &ActorId) -> Result<PushResult, GitError> {
        let wal = WalManager::open(&self.git_dir)?;
        let mut events_pulled = 0;
        let mut events_rebased = 0;
        let mut attempts = 0;

        if wal.head()?.is_some() {
            loop {
                attempts += 1;
                match self.push_wal_once(remote_name)? {
                    WalPush::Pushed => break,
                    WalPush::Rejected(message) => {
                        if attempts >= MAX_PUSH_ATTEMPTS {
                            return Err(GitError::PushRejected {
                                remote: remote_name.to_string(),
                                attempts,
                                message,
                            });
                        }
                        if attempts > 1 {
                            std::thread::sleep(backoff(attempts));
                        }
                        let remote_head = self.fetch(remote_name)?;
                        let merge = self.merge_remote_wal(remote_head, actor_id)?;
                        events_pulled += merge.events_pulled;
                        events_rebased += merge.events_rebased;
                    }
                }
            }
        }

        let rejected_refs = self.push_aux_refs(remote_name)?;

        let message = if attempts == 0 {
            "Nothing to push (no WAL)".to_string()
        } else if events_rebased > 0 || events_pulled > 0 {
            format!(
                "Push successful after merging remote WAL ({} local events re-appended on top of remote)",
                events_rebased
            )
        } else {
            "Push successful".to_string()
        };

        Ok(PushResult {
            success: true,
            rebased: events_rebased > 0,
            events_rebased,
            events_pulled,
            attempts,
            wal_head: wal.head()?,
            rejected_refs,
            message,
        })
    }

    /// Push snapshot and lock refs on a best effort basis.
    ///
    /// They are pushed in one batch; if libgit2 aborts the batch because one
    /// of them is not a fast-forward, each ref is pushed on its own so one
    /// refusal cannot block the others.
    fn push_aux_refs(&self, remote_name: &str) -> Result<Vec<String>, GitError> {
        let specs: Vec<String> = self
            .repo
            .references_glob("refs/grite/*")?
            .filter_map(Result::ok)
            .filter_map(|r| r.name().map(str::to_string))
            .filter(|n| n != WAL_REF)
            .map(|n| format!("{}:{}", n, n))
            .collect();
        if specs.is_empty() {
            return Ok(Vec::new());
        }
        let batch = self.push_refspecs(remote_name, &specs)?;
        if batch.aborted_non_ff.is_none() {
            return Ok(batch.rejected);
        }
        let mut rejected = Vec::new();
        for spec in specs {
            let outcome = self.push_refspecs(remote_name, std::slice::from_ref(&spec))?;
            rejected.extend(outcome.rejected);
            if let Some(reason) = outcome.aborted_non_ff {
                let name = spec.split(':').next().unwrap_or(&spec);
                rejected.push(format!("{}: {}", name, reason));
            }
        }
        Ok(rejected)
    }

    /// Sync: pull (fetch + merge), then push with merge-and-retry.
    pub fn sync(
        &self,
        remote_name: &str,
        actor_id: &ActorId,
    ) -> Result<(PullResult, PushResult), GitError> {
        let pull_result = self.pull(remote_name, actor_id)?;
        let push_result = self.push(remote_name, actor_id)?;
        Ok((pull_result, push_result))
    }
}

/// Exponential backoff with a little jitter so racing clones spread out.
fn backoff(attempt: usize) -> Duration {
    let base_ms = 50u64 << attempt.min(6);
    let jitter_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::from(d.subsec_nanos()) % 50)
        .unwrap_or(0);
    Duration::from_millis(base_ms + jitter_ms)
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_sync_manager_opens() {
        use std::process::Command;
        use tempfile::TempDir;

        let temp = TempDir::new().unwrap();
        Command::new("git")
            .args(["init"])
            .current_dir(temp.path())
            .output()
            .unwrap();

        let git_dir = temp.path().join(".git");
        let mgr = super::SyncManager::open(&git_dir);
        assert!(mgr.is_ok());
    }
}
