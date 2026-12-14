//! Shared execution of daemon-routable commands.
//!
//! The `grite` CLI runs these commands either locally or through
//! `grite-daemon`. Both paths call [`execute`], so they produce the same
//! `data` payload, the same errors (and therefore the same JSON envelope and
//! exit code) and the same warnings. The daemon only adds transport: it
//! serializes [`ExecOutput::data`] and the [`libgrite_core::ErrorReport`] of
//! a failure into the IPC response, and the CLI prints them exactly as it
//! prints a local result.
//!
//! Any new routable command (for example new event types) only needs a
//! match arm here to work identically in both modes.

use std::path::Path;
use std::sync::Mutex;

use libgrite_core::{
    config::{load_repo_config, load_signing_key, repo_sled_path},
    export::{export_json, export_markdown, ExportSince, IssueSummaryJson},
    hash::compute_event_id,
    lock::{LockCheckResult, LockPolicy},
    rank::{plan_request, validate_score, RankOutput, RankRequest, ScoreOutput},
    signing::SigningKeyPair,
    store::{IssueFilter, IssueSort},
    types::event::{DependencyType, Event, EventKind, IssueState},
    types::ids::{generate_issue_id, hex_to_id, id_to_hex, ActorId, IssueId},
    GriteError, GriteStore,
};
use libgrite_git::{GitError, LockManager, SnapshotManager, SyncManager, WalManager};
use libgrite_ipc::IpcCommand;
use serde::Serialize;
use serde_json::Value;

/// What a command needs from its environment.
pub struct ExecEnv<'a> {
    /// The (already locked) materialized view
    pub store: &'a GriteStore,
    /// The shared git directory (`.git`, or the commondir of a worktree)
    pub git_dir: &'a Path,
    /// Acting actor, hex-encoded
    pub actor_id: &'a str,
}

/// Result of a successful command.
#[derive(Debug, Clone, PartialEq)]
pub struct ExecOutput {
    /// The `data` payload of the JSON envelope
    pub data: Value,
    /// Non-fatal warnings, printed to stderr by the CLI
    pub warnings: Vec<String>,
}

/// Execute a routable command.
///
/// `DaemonStatus` and `DaemonStop` are handled by the daemon supervisor and
/// are rejected here.
pub fn execute(env: &ExecEnv<'_>, cmd: &IpcCommand) -> Result<ExecOutput, GriteError> {
    let mut ex = Executor {
        env,
        warnings: Vec::new(),
    };
    let data = ex.run(cmd)?;
    Ok(ExecOutput {
        data,
        warnings: ex.warnings,
    })
}

/// Bring the materialized view up to date with the local WAL.
///
/// Inserts every WAL event the store does not have yet and, if anything was
/// new, rebuilds projections in canonical order. Resumes from the WAL head
/// recorded by the previous catch-up, so the cost is proportional to what
/// changed. Returns the number of events that were new to the store.
pub fn catch_up_projection(store: &GriteStore, git_dir: &Path) -> Result<usize, GriteError> {
    let wal = WalManager::open(git_dir)?;
    let Some(head) = wal.head()? else {
        return Ok(0);
    };
    let head_hex = head.to_string();
    let stop = match store.projected_wal_head()? {
        Some(prev) if prev == head_hex => return Ok(0),
        Some(prev) => match git2::Oid::from_str(&prev) {
            Ok(prev) if wal.has_commit(prev) => wal.merge_base(head, prev)?,
            _ => None,
        },
        None => None,
    };
    let events = wal.read_range(head, stop)?;
    let applied = store.merge_events(&events)?;
    store.set_projected_wal_head(&head_hex)?;
    store.flush()?;
    Ok(applied)
}

/// Catch the projection up with the WAL after a sync step, even if the step
/// failed, so events that reached the local WAL are never left out of the
/// view. Returns the step's result and the number of events applied.
fn projected<T>(
    store: &GriteStore,
    git_dir: &Path,
    result: Result<T, GitError>,
) -> Result<(T, usize), GriteError> {
    let applied = catch_up_projection(store, git_dir);
    let value = result?;
    Ok((value, applied?))
}

/// Serializes rank commands within a process. Planning reads every issue's
/// rank and then writes new keys; the daemon runs commands concurrently, and
/// two interleaved plans could hand out the same key. (A local run already
/// holds the store lock for the whole command.)
static RANK_PLANNING: Mutex<()> = Mutex::new(());

fn current_ts() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn to_data<T: Serialize>(value: T) -> Result<Value, GriteError> {
    Ok(serde_json::to_value(value)?)
}

// ---------------------------------------------------------------------------
// Output payloads (see docs/cli-json.md)
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct IssueEventOutput {
    issue_id: String,
    event_id: String,
    wal_head: Option<String>,
}

#[derive(Serialize)]
struct IssueStateOutput {
    issue_id: String,
    event_id: String,
    state: String,
    wal_head: Option<String>,
}

#[derive(Serialize)]
struct IssueListOutput {
    issues: Vec<IssueSummaryJson>,
    total: usize,
}

#[derive(Serialize)]
struct IssueShowOutput {
    issue: IssueSummaryJson,
    events: Vec<EventJson>,
}

#[derive(Serialize)]
struct EventJson {
    event_id: String,
    issue_id: String,
    actor: String,
    ts_unix_ms: u64,
    parent: Option<String>,
    kind: Value,
}

#[derive(Serialize)]
struct DbStatsOutput {
    path: String,
    size_bytes: u64,
    event_count: usize,
    issue_count: usize,
    last_rebuild_ts: Option<u64>,
    events_since_rebuild: usize,
    days_since_rebuild: Option<u32>,
    rebuild_recommended: bool,
}

#[derive(Serialize)]
struct ExportOutput {
    format: String,
    output_path: String,
    wal_head: Option<String>,
    event_count: usize,
}

#[derive(Serialize)]
struct RebuildOutput {
    wal_head: Option<String>,
    event_count: usize,
    from_snapshot: Option<String>,
    snapshot_events: Option<usize>,
}

#[derive(Serialize)]
struct SnapshotCreateOutput {
    oid: String,
    event_count: usize,
    wal_head: String,
}

#[derive(Serialize)]
struct SnapshotListOutput {
    snapshots: Vec<SnapshotInfo>,
    total: usize,
}

#[derive(Serialize)]
struct SnapshotInfo {
    oid: String,
    timestamp: u64,
    ref_name: String,
}

#[derive(Serialize)]
struct SnapshotGcOutput {
    deleted: usize,
    kept: usize,
}

/// `grite sync --pull`
#[derive(Serialize)]
struct PullOutput {
    success: bool,
    /// Remote events that were new to the local WAL
    events: usize,
    /// Events newly applied to the local projection
    events_applied: usize,
    /// Local-only events re-appended on top of the remote WAL head
    events_rebased: usize,
    wal_head: Option<String>,
    remote_wal_head: Option<String>,
    message: String,
}

/// `grite sync --push`
#[derive(Serialize)]
struct PushOutput {
    success: bool,
    rebased: bool,
    events_rebased: usize,
    /// Remote events merged into the local WAL while retrying the push
    events_pulled: usize,
    events_applied: usize,
    backfilled: usize,
    attempts: usize,
    wal_head: Option<String>,
    message: String,
}

/// `grite sync`
#[derive(Serialize)]
struct SyncOutput {
    pulled: bool,
    pushed: bool,
    pull_events: usize,
    pull_wal_head: Option<String>,
    push_success: bool,
    push_rebased: bool,
    push_events_rebased: usize,
    push_attempts: usize,
    events_applied: usize,
    backfilled: usize,
    wal_head: Option<String>,
    message: String,
}

// ---------------------------------------------------------------------------
// Executor
// ---------------------------------------------------------------------------

struct Executor<'a> {
    env: &'a ExecEnv<'a>,
    warnings: Vec<String>,
}

/// Holds an issue lock for the duration of a command and releases it on drop.
struct LockGuard {
    manager: Option<LockManager>,
    resource: String,
    owner: String,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        if let Some(manager) = &self.manager {
            let _ = manager.release(&self.resource, &self.owner);
        }
    }
}

impl<'a> Executor<'a> {
    fn store(&self) -> &'a GriteStore {
        self.env.store
    }

    fn actor(&self) -> Result<ActorId, GriteError> {
        Ok(hex_to_id::<16>(self.env.actor_id)?)
    }

    fn open_wal(&self) -> Result<WalManager, GriteError> {
        Ok(WalManager::open(self.env.git_dir)?)
    }

    fn sign(&self, mut event: Event) -> Event {
        let key = load_signing_key(self.env.git_dir, self.env.actor_id)
            .and_then(|seed| SigningKeyPair::from_seed_hex(&seed).ok());
        if let Some(keypair) = key {
            event.sig = Some(keypair.sign_event(&event));
        }
        event
    }

    fn lock_policy(&self) -> LockPolicy {
        load_repo_config(self.env.git_dir)
            .ok()
            .flatten()
            .map(|c| c.get_lock_policy())
            .unwrap_or(LockPolicy::Warn)
    }

    /// Check other actors' locks on `resource` before a write.
    ///
    /// Under the `warn` policy conflicts become warnings; under `require`
    /// they are a `conflict` error.
    fn check_lock(&mut self, resource: &str) -> Result<(), GriteError> {
        let policy = self.lock_policy();
        if policy == LockPolicy::Off {
            return Ok(());
        }
        let manager = LockManager::open(self.env.git_dir)?;
        match manager.check_conflicts(resource, self.env.actor_id, policy)? {
            LockCheckResult::Clear => Ok(()),
            LockCheckResult::Warning(conflicts) => {
                for lock in &conflicts {
                    self.warnings.push(format!(
                        "Warning: {} is locked by {} (expires in {}s)",
                        lock.resource,
                        lock.owner,
                        lock.time_remaining_ms() / 1000
                    ));
                }
                Ok(())
            }
            LockCheckResult::Blocked(conflicts) => {
                let desc: Vec<String> = conflicts
                    .iter()
                    .map(|l| {
                        format!(
                            "{} (owned by {}, expires in {}s)",
                            l.resource,
                            l.owner,
                            l.time_remaining_ms() / 1000
                        )
                    })
                    .collect();
                Err(GriteError::Conflict(format!(
                    "Blocked by lock policy: {}",
                    desc.join(", ")
                )))
            }
        }
    }

    /// With `lock`, acquire the issue lock for the command; otherwise check
    /// for conflicting locks.
    fn issue_lock(&mut self, issue_id: &str, lock: bool) -> Result<LockGuard, GriteError> {
        let resource = format!("issue:{}", issue_id);
        let owner = self.env.actor_id.to_string();
        if !lock {
            self.check_lock(&resource)?;
            return Ok(LockGuard {
                manager: None,
                resource,
                owner,
            });
        }
        let manager = LockManager::open(self.env.git_dir)?;
        manager
            .acquire(&resource, &owner, None)
            .map_err(|e| match e {
                GitError::LockConflict {
                    resource,
                    owner,
                    expires_in_ms,
                } => GriteError::Conflict(format!(
                    "Cannot acquire lock on {} - held by {} (expires in {}s)",
                    resource,
                    owner,
                    expires_in_ms / 1000
                )),
                other => GriteError::Internal(other.to_string()),
            })?;
        Ok(LockGuard {
            manager: Some(manager),
            resource,
            owner,
        })
    }

    /// Resolve an issue id (or unique prefix) to an existing issue.
    fn existing_issue(&self, id: &str) -> Result<IssueId, GriteError> {
        let issue_id = self.store().resolve_issue_id(id)?;
        self.store()
            .get_issue(&issue_id)?
            .ok_or_else(|| GriteError::NotFound(format!("Issue {} not found", id)))?;
        Ok(issue_id)
    }

    /// Persist an event in the store and the WAL. A WAL failure is a
    /// warning: the event is safe in the store.
    fn persist(&mut self, event: &Event) -> Result<Option<String>, GriteError> {
        self.persist_all(std::slice::from_ref(event))
    }

    /// Persist events in the store and append them to the WAL as a single
    /// commit. An empty slice writes nothing and returns no WAL head.
    fn persist_all(&mut self, events: &[Event]) -> Result<Option<String>, GriteError> {
        if events.is_empty() {
            return Ok(None);
        }
        let wal = self.open_wal()?;
        let actor = self.actor()?;
        for event in events {
            self.store().insert_event(event)?;
        }
        self.store().flush()?;
        match wal.append(&actor, events) {
            Ok(oid) => Ok(Some(oid.to_string())),
            Err(e) => {
                self.warnings
                    .push(format!("Warning: Failed to append to WAL: {}", e));
                Ok(None)
            }
        }
    }

    fn new_event(&self, issue_id: IssueId, kind: EventKind) -> Result<Event, GriteError> {
        let actor = self.actor()?;
        let ts = current_ts();
        let event_id = compute_event_id(&issue_id, &actor, ts, None, &kind);
        Ok(Event::new(event_id, issue_id, actor, ts, None, kind))
    }

    /// The common shape of a write on an existing issue.
    fn issue_write(
        &mut self,
        id: &str,
        lock: bool,
        kind: impl FnOnce() -> Result<EventKind, GriteError>,
    ) -> Result<(IssueId, Event, Option<String>), GriteError> {
        let _guard = self.issue_lock(id, lock)?;
        let issue_id = self.existing_issue(id)?;
        let event = self.new_event(issue_id, kind()?)?;
        let event = self.sign(event);
        let wal_head = self.persist(&event)?;
        Ok((issue_id, event, wal_head))
    }

    fn issue_event_output(
        &mut self,
        id: &str,
        lock: bool,
        kind: impl FnOnce() -> Result<EventKind, GriteError>,
    ) -> Result<Value, GriteError> {
        let (issue_id, event, wal_head) = self.issue_write(id, lock, kind)?;
        to_data(IssueEventOutput {
            issue_id: id_to_hex(&issue_id),
            event_id: id_to_hex(&event.event_id),
            wal_head,
        })
    }

    fn issue_state_output(
        &mut self,
        id: &str,
        lock: bool,
        state: IssueState,
    ) -> Result<Value, GriteError> {
        let (issue_id, event, wal_head) =
            self.issue_write(id, lock, || Ok(EventKind::StateChanged { state }))?;
        to_data(IssueStateOutput {
            issue_id: id_to_hex(&issue_id),
            event_id: id_to_hex(&event.event_id),
            state: format!("{:?}", state).to_lowercase(),
            wal_head,
        })
    }

    fn run(&mut self, cmd: &IpcCommand) -> Result<Value, GriteError> {
        match cmd {
            IpcCommand::IssueCreate {
                title,
                body,
                labels,
            } => {
                self.check_lock("repo:global")?;
                let kind = EventKind::IssueCreated {
                    title: title.clone(),
                    body: body.clone(),
                    labels: labels.clone(),
                };
                let event = self.new_event(generate_issue_id(), kind)?;
                let event = self.sign(event);
                let wal_head = self.persist(&event)?;
                to_data(IssueEventOutput {
                    issue_id: id_to_hex(&event.issue_id),
                    event_id: id_to_hex(&event.event_id),
                    wal_head,
                })
            }

            IpcCommand::IssueList { state, label, sort } => {
                let sort = sort
                    .as_deref()
                    .map(IssueSort::parse)
                    .transpose()?
                    .unwrap_or_default();
                let filter = IssueFilter {
                    state: state.as_ref().map(|s| match s.to_lowercase().as_str() {
                        "closed" => IssueState::Closed,
                        _ => IssueState::Open,
                    }),
                    label: label.clone(),
                };
                let issues = self.store().list_issues_sorted(&filter, sort)?;
                to_data(IssueListOutput {
                    total: issues.len(),
                    issues: issues.iter().map(IssueSummaryJson::from).collect(),
                })
            }

            IpcCommand::IssueShow { issue_id: id } => {
                let issue_id = self.store().resolve_issue_id(id)?;
                let proj = self
                    .store()
                    .get_issue(&issue_id)?
                    .ok_or_else(|| GriteError::NotFound(format!("Issue {} not found", id)))?;
                let events = self
                    .store()
                    .get_issue_events(&issue_id)?
                    .iter()
                    .map(|e| EventJson {
                        event_id: id_to_hex(&e.event_id),
                        issue_id: id_to_hex(&e.issue_id),
                        actor: id_to_hex(&e.actor),
                        ts_unix_ms: e.ts_unix_ms,
                        parent: e.parent.as_ref().map(id_to_hex),
                        kind: serde_json::to_value(&e.kind).unwrap_or(Value::Null),
                    })
                    .collect();
                let summary = libgrite_core::IssueSummary::from(&proj);
                to_data(IssueShowOutput {
                    issue: IssueSummaryJson::from(&summary),
                    events,
                })
            }

            IpcCommand::IssueUpdate {
                issue_id,
                title,
                body,
                lock,
            } => {
                if title.is_none() && body.is_none() {
                    return Err(GriteError::InvalidArgs(
                        "At least one of --title or --body must be provided".to_string(),
                    ));
                }
                self.issue_event_output(issue_id, *lock, || {
                    Ok(EventKind::IssueUpdated {
                        title: title.clone(),
                        body: body.clone(),
                    })
                })
            }

            IpcCommand::IssueComment {
                issue_id,
                body,
                lock,
            } => self.issue_event_output(issue_id, *lock, || {
                Ok(EventKind::CommentAdded { body: body.clone() })
            }),

            IpcCommand::IssueClose { issue_id, lock } => {
                self.issue_state_output(issue_id, *lock, IssueState::Closed)
            }

            IpcCommand::IssueReopen { issue_id, lock } => {
                self.issue_state_output(issue_id, *lock, IssueState::Open)
            }

            IpcCommand::IssueLabel {
                issue_id,
                label,
                remove,
                lock,
            } => self.issue_event_output(issue_id, *lock, || {
                let label = label.clone();
                Ok(if *remove {
                    EventKind::LabelRemoved { label }
                } else {
                    EventKind::LabelAdded { label }
                })
            }),

            IpcCommand::IssueAssign {
                issue_id,
                user,
                remove,
                lock,
            } => self.issue_event_output(issue_id, *lock, || {
                let user = user.clone();
                Ok(if *remove {
                    EventKind::AssigneeRemoved { user }
                } else {
                    EventKind::AssigneeAdded { user }
                })
            }),

            IpcCommand::IssueLink {
                issue_id,
                url,
                note,
                lock,
            } => self.issue_event_output(issue_id, *lock, || {
                Ok(EventKind::LinkAdded {
                    url: url.clone(),
                    note: note.clone(),
                })
            }),

            IpcCommand::IssueAttach {
                issue_id,
                name,
                sha256,
                mime,
                lock,
            } => self.issue_event_output(issue_id, *lock, || {
                Ok(EventKind::AttachmentAdded {
                    name: name.clone(),
                    sha256: hex_to_id::<32>(sha256)?,
                    mime: mime.clone(),
                })
            }),

            IpcCommand::IssueRank {
                issue_id,
                position,
                target,
                lock,
            } => {
                let _guard = self.issue_lock(issue_id, *lock)?;
                let issue = self.store().resolve_issue_id(issue_id)?;
                let target = target
                    .as_deref()
                    .map(|t| self.store().resolve_issue_id(t))
                    .transpose()?;
                let request = RankRequest::from_position(issue, position, target)?;
                self.rank(&request)
            }

            IpcCommand::IssueRankOrder { issue_ids } => {
                let mut ids = Vec::with_capacity(issue_ids.len());
                for raw in issue_ids {
                    let raw = raw.trim();
                    self.check_lock(&format!("issue:{}", raw))?;
                    ids.push(self.store().resolve_issue_id(raw)?);
                }
                self.rank(&RankRequest::Order(ids))
            }

            IpcCommand::IssueScore {
                issue_id,
                score,
                lock,
            } => {
                let score = score.map(validate_score).transpose()?;
                let (issue_id, event, wal_head) =
                    self.issue_write(issue_id, *lock, || Ok(EventKind::ScoreSet { score }))?;
                to_data(ScoreOutput {
                    issue_id: id_to_hex(&issue_id),
                    event_id: id_to_hex(&event.event_id),
                    score,
                    wal_head,
                })
            }

            IpcCommand::IssueDepAdd {
                issue_id,
                target_id,
                dep_type,
            } => self.dep_change(issue_id, target_id, dep_type, true),

            IpcCommand::IssueDepRemove {
                issue_id,
                target_id,
                dep_type,
            } => self.dep_change(issue_id, target_id, dep_type, false),

            IpcCommand::IssueDepList { issue_id, reverse } => {
                let id = self.store().resolve_issue_id(issue_id)?;
                let deps = if *reverse {
                    self.store().get_dependents(&id)?
                } else {
                    self.store().get_dependencies(&id)?
                };
                let deps: Vec<Value> = deps
                    .iter()
                    .map(|(target, dep_type)| {
                        let title = self
                            .store()
                            .get_issue(target)
                            .ok()
                            .flatten()
                            .map(|p| p.title)
                            .unwrap_or_else(|| "?".to_string());
                        serde_json::json!({
                            "issue_id": id_to_hex(target),
                            "dep_type": dep_type.as_str(),
                            "title": title,
                        })
                    })
                    .collect();
                Ok(serde_json::json!({
                    "issue_id": id_to_hex(&id),
                    "direction": if *reverse { "dependents" } else { "dependencies" },
                    "deps": deps,
                }))
            }

            IpcCommand::IssueDepTopo { state, label } => {
                let filter = IssueFilter {
                    state: state.as_deref().map(|s| match s {
                        "closed" => IssueState::Closed,
                        _ => IssueState::Open,
                    }),
                    label: label.clone(),
                };
                let issues: Vec<Value> = self
                    .store()
                    .topological_order(&filter)?
                    .iter()
                    .map(|s| {
                        serde_json::json!({
                            "issue_id": id_to_hex(&s.issue_id),
                            "title": s.title,
                            "state": format!("{:?}", s.state).to_lowercase(),
                            "labels": s.labels,
                            "created_ts": s.created_ts,
                            "updated_ts": s.updated_ts,
                        })
                    })
                    .collect();
                Ok(serde_json::json!({ "issues": issues, "order": "topological" }))
            }

            IpcCommand::DbStats => {
                let stats = self.store().stats(&repo_sled_path(self.env.git_dir))?;
                to_data(DbStatsOutput {
                    path: stats.path,
                    size_bytes: stats.size_bytes,
                    event_count: stats.event_count,
                    issue_count: stats.issue_count,
                    last_rebuild_ts: stats.last_rebuild_ts,
                    events_since_rebuild: stats.events_since_rebuild,
                    days_since_rebuild: stats.days_since_rebuild,
                    rebuild_recommended: stats.rebuild_recommended,
                })
            }

            IpcCommand::Export { format, since } => self.export(format, since.as_deref()),

            IpcCommand::Rebuild { from_snapshot } => self.rebuild(*from_snapshot),

            IpcCommand::Sync { remote, pull, push } => self.sync(remote, *pull, *push),

            IpcCommand::SnapshotCreate => {
                let wal = self.open_wal()?;
                let snapshots = SnapshotManager::open(self.env.git_dir)?;
                let wal_head = wal
                    .head()?
                    .ok_or_else(|| GriteError::NotFound("No WAL commits found".to_string()))?;
                let events = wal.read_all()?;
                if events.is_empty() {
                    return Err(GriteError::InvalidArgs("No events to snapshot".to_string()));
                }
                let oid = snapshots.create(wal_head, &events)?;
                to_data(SnapshotCreateOutput {
                    oid: oid.to_string(),
                    event_count: events.len(),
                    wal_head: wal_head.to_string(),
                })
            }

            IpcCommand::SnapshotList => {
                let snapshots = SnapshotManager::open(self.env.git_dir)?.list()?;
                to_data(SnapshotListOutput {
                    total: snapshots.len(),
                    snapshots: snapshots
                        .into_iter()
                        .map(|s| SnapshotInfo {
                            oid: s.oid.to_string(),
                            timestamp: s.timestamp,
                            ref_name: s.ref_name,
                        })
                        .collect(),
                })
            }

            IpcCommand::SnapshotGc { keep } => {
                let stats = SnapshotManager::open(self.env.git_dir)?.gc(*keep as usize)?;
                to_data(SnapshotGcOutput {
                    deleted: stats.deleted,
                    kept: stats.kept,
                })
            }

            IpcCommand::DaemonStatus | IpcCommand::DaemonStop => Err(GriteError::Internal(
                "daemon control commands are handled by the daemon supervisor".to_string(),
            )),
        }
    }

    /// Plan a rank request and write its `RankSet` events in one WAL commit.
    fn rank(&mut self, request: &RankRequest) -> Result<Value, GriteError> {
        let _planning = RANK_PLANNING.lock().unwrap_or_else(|e| e.into_inner());
        let changes = plan_request(&self.store().rank_entries()?, request)?;
        let actor = self.actor()?;
        let ts = current_ts();
        let events: Vec<Event> = changes
            .iter()
            .map(|c| {
                let kind = EventKind::RankSet {
                    rank: c.rank.clone(),
                };
                let event_id = compute_event_id(&c.issue_id, &actor, ts, None, &kind);
                self.sign(Event::new(event_id, c.issue_id, actor, ts, None, kind))
            })
            .collect();
        let event_ids = events.iter().map(|e| id_to_hex(&e.event_id)).collect();
        let wal_head = self.persist_all(&events)?;
        to_data(RankOutput::new(&changes, event_ids, wal_head))
    }

    fn dep_change(
        &mut self,
        issue_id: &str,
        target_id: &str,
        dep_type: &str,
        add: bool,
    ) -> Result<Value, GriteError> {
        let id = self.store().resolve_issue_id(issue_id)?;
        let target = self.store().resolve_issue_id(target_id)?;
        let dep = DependencyType::from_str(dep_type).ok_or_else(|| {
            GriteError::InvalidArgs(format!(
                "Invalid dependency type '{}'. Valid types: blocks, depends_on, related_to",
                dep_type
            ))
        })?;

        let kind = if add {
            if self.store().get_issue(&id)?.is_none() {
                return Err(GriteError::NotFound(format!(
                    "Issue {} not found",
                    issue_id
                )));
            }
            if self.store().get_issue(&target)?.is_none() {
                return Err(GriteError::NotFound(format!(
                    "Target issue {} not found",
                    target_id
                )));
            }
            if self.store().would_create_cycle(&id, &target, &dep)? {
                return Err(GriteError::InvalidArgs(format!(
                    "Adding this dependency would create a cycle in the {} graph",
                    dep.as_str()
                )));
            }
            EventKind::DependencyAdded {
                target,
                dep_type: dep,
            }
        } else {
            EventKind::DependencyRemoved {
                target,
                dep_type: dep,
            }
        };

        let event = self.new_event(id, kind)?;
        self.persist(&event)?;
        Ok(serde_json::json!({
            "event_id": id_to_hex(&event.event_id),
            "issue_id": id_to_hex(&id),
            "target": id_to_hex(&target),
            "dep_type": dep.as_str(),
            "action": if add { "added" } else { "removed" },
        }))
    }

    fn export(&mut self, format: &str, since: Option<&str>) -> Result<Value, GriteError> {
        let since = match since {
            Some(s) if s.len() == 64 => Some(ExportSince::EventId(hex_to_id(s)?)),
            Some(s) => Some(ExportSince::Timestamp(s.parse().map_err(|_| {
                GriteError::InvalidArgs(format!("Invalid since value: {}", s))
            })?)),
            None => None,
        };

        let repo_root = self.env.git_dir.parent().ok_or_else(|| {
            GriteError::Internal("Cannot determine repository root from git directory".to_string())
        })?;
        let export_dir = repo_root.join(".grite");

        let (format, output_path, event_count) = match format {
            "json" => {
                std::fs::create_dir_all(&export_dir)?;
                let export = export_json(self.store(), since)?;
                let path = export_dir.join("export.json");
                std::fs::write(&path, serde_json::to_string_pretty(&export)?)?;
                ("json", path, export.meta.event_count)
            }
            "md" | "markdown" => {
                std::fs::create_dir_all(&export_dir)?;
                let md = export_markdown(self.store(), since)?;
                let path = export_dir.join("export.md");
                std::fs::write(&path, &md)?;
                let count = md.lines().filter(|l| l.starts_with("**ID:**")).count();
                ("md", path, count)
            }
            other => {
                return Err(GriteError::InvalidArgs(format!(
                    "Unknown export format: {}",
                    other
                )))
            }
        };

        to_data(ExportOutput {
            format: format.to_string(),
            output_path: output_path.to_string_lossy().to_string(),
            wal_head: None,
            event_count,
        })
    }

    fn rebuild(&mut self, from_snapshot: bool) -> Result<Value, GriteError> {
        let wal_head = || {
            WalManager::open(self.env.git_dir)
                .ok()
                .and_then(|w| w.head().ok().flatten())
                .map(|oid| oid.to_string())
        };

        if from_snapshot {
            let snapshots = SnapshotManager::open(self.env.git_dir)?;
            if let Some(latest) = snapshots.list()?.into_iter().next() {
                // List is sorted newest-first
                let events = snapshots.read(latest.oid)?;
                let stats = self.store().rebuild_from_events(&events)?;
                return to_data(RebuildOutput {
                    wal_head: wal_head(),
                    event_count: stats.event_count,
                    from_snapshot: Some(latest.ref_name),
                    snapshot_events: Some(events.len()),
                });
            }
            // No snapshot: fall back to a full rebuild (reported by the CLI).
        }

        let stats = self.store().rebuild()?;
        to_data(RebuildOutput {
            wal_head: wal_head(),
            event_count: stats.event_count,
            from_snapshot: None,
            snapshot_events: None,
        })
    }

    /// Copy store events into an empty WAL so a first push publishes them.
    fn backfill_wal_if_needed(&mut self) -> Result<usize, GriteError> {
        let wal = self.open_wal()?;
        if wal.head()?.is_some() {
            return Ok(0);
        }
        let mut events = self.store().get_all_events()?;
        if events.is_empty() {
            return Ok(0);
        }
        events.sort_by_key(|e| e.ts_unix_ms);
        wal.append(&self.actor()?, &events)?;
        Ok(events.len())
    }

    fn sync(&mut self, remote: &str, pull: bool, push: bool) -> Result<Value, GriteError> {
        // Neither flag (or both) means a full sync.
        let do_pull = pull || !push;
        let do_push = push || !pull;
        let actor = self.actor()?;

        let mut backfilled = 0;
        if do_push {
            self.check_lock("repo:global")?;
            backfilled = self.backfill_wal_if_needed()?;
        }

        let mgr = SyncManager::open(self.env.git_dir)?;
        let (store, git_dir) = (self.store(), self.env.git_dir);

        if do_pull && !do_push {
            let (r, applied) = projected(store, git_dir, mgr.pull(remote, &actor))?;
            return to_data(PullOutput {
                success: r.success,
                events: r.events_pulled,
                events_applied: applied,
                events_rebased: r.events_rebased,
                wal_head: r.new_wal_head.map(|o| o.to_string()),
                remote_wal_head: r.remote_wal_head.map(|o| o.to_string()),
                message: r.message,
            });
        }

        if do_push && !do_pull {
            let (r, applied) = projected(store, git_dir, mgr.push(remote, &actor))?;
            self.push_warnings(&r.rejected_refs);
            return to_data(PushOutput {
                success: r.success,
                rebased: r.rebased,
                events_rebased: r.events_rebased,
                events_pulled: r.events_pulled,
                events_applied: applied,
                backfilled,
                attempts: r.attempts,
                wal_head: r.wal_head.map(|o| o.to_string()),
                message: r.message,
            });
        }

        let (pull_r, applied_pull) = projected(store, git_dir, mgr.pull(remote, &actor))?;
        let (push_r, applied_push) = projected(store, git_dir, mgr.push(remote, &actor))?;
        self.push_warnings(&push_r.rejected_refs);
        let events_rebased = pull_r.events_rebased + push_r.events_rebased;
        to_data(SyncOutput {
            pulled: true,
            pushed: true,
            pull_events: pull_r.events_pulled + push_r.events_pulled,
            pull_wal_head: pull_r.new_wal_head.map(|o| o.to_string()),
            push_success: push_r.success,
            push_rebased: events_rebased > 0,
            push_events_rebased: events_rebased,
            push_attempts: push_r.attempts,
            events_applied: applied_pull + applied_push,
            backfilled,
            wal_head: push_r.wal_head.map(|o| o.to_string()),
            message: format!("{} / {}", pull_r.message, push_r.message),
        })
    }

    fn push_warnings(&mut self, rejected_refs: &[String]) {
        for r in rejected_refs {
            self.warnings
                .push(format!("Warning: remote refused grite ref {}", r));
        }
    }
}
