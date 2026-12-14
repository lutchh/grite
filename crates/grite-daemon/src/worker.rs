//! Worker module - handles commands for a single repo.
//!
//! Each worker owns exclusive access to the shared sled database for its
//! repository. Commands are processed concurrently using tokio tasks, with
//! sled's internal MVCC handling concurrent access safely.
//!
//! Actor ID is supplied per-command rather than being fixed at worker
//! creation time, reflecting the shared-sled model where actor identity
//! is authorship metadata rather than a storage partition.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;

use libgrite_cli::exec::{execute, ExecEnv};
use libgrite_core::config::repo_sled_path;
use libgrite_core::{ErrorReport, GriteStore, LockedStore};
use libgrite_ipc::{DaemonLock, IpcCommand, IpcResponse, Notification};
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

use crate::error::DaemonError;
use crate::state::{AtomicWorkerState, WorkerState};

/// Message sent to a worker
pub enum WorkerMessage {
    /// Execute a command
    Command {
        request_id: String,
        /// Actor ID (hex) for event authorship
        actor_id: String,
        command: IpcCommand,
        response_tx: tokio::sync::oneshot::Sender<IpcResponse>,
    },
    /// Refresh the heartbeat
    Heartbeat,
    /// Shutdown the worker
    Shutdown,
}

/// Worker state for a single repository
pub struct Worker {
    /// Repository root path
    pub repo_root: PathBuf,
    /// Git directory (.git or worktree commondir)
    git_dir: PathBuf,
    /// Grite data directory (.git/grite) — used for daemon lock
    grite_dir: PathBuf,
    /// Sled store with filesystem lock (shared for concurrent access)
    store: Arc<LockedStore>,
    /// Channel for receiving messages
    rx: mpsc::Receiver<WorkerMessage>,
    /// Notification sender
    notify_tx: mpsc::Sender<Notification>,
    /// Host ID for this daemon
    host_id: String,
    /// IPC endpoint
    ipc_endpoint: String,
    /// Owner actor ID used when acquiring the daemon lock
    owner_actor_id: String,
    /// Current lifecycle state
    pub state: Arc<AtomicWorkerState>,
}

impl Worker {
    /// Create a new worker
    pub fn new(
        repo_root: PathBuf,
        owner_actor_id: String,
        rx: mpsc::Receiver<WorkerMessage>,
        notify_tx: mpsc::Sender<Notification>,
        host_id: String,
        ipc_endpoint: String,
    ) -> Result<Self, DaemonError> {
        let git_dir = repo_root.join(".git");
        let grite_dir = git_dir.join("grite");
        let sled_path = repo_sled_path(&git_dir);

        // Open store with filesystem lock (blocking with timeout)
        // This ensures exclusive process-level access to the sled database
        let state = Arc::new(AtomicWorkerState::new(WorkerState::Initializing));

        let store = Arc::new(GriteStore::open_locked_blocking(
            &sled_path,
            Duration::from_secs(5),
        )?);

        state.store(WorkerState::Idle, Ordering::SeqCst);

        Ok(Self {
            repo_root,
            git_dir,
            grite_dir,
            store,
            rx,
            notify_tx,
            host_id,
            ipc_endpoint,
            owner_actor_id,
            state,
        })
    }

    /// Acquire the daemon lock
    pub fn acquire_lock(&self) -> Result<DaemonLock, DaemonError> {
        DaemonLock::acquire(
            &self.grite_dir,
            self.repo_root.to_string_lossy().to_string(),
            self.owner_actor_id.clone(),
            self.host_id.clone(),
            self.ipc_endpoint.clone(),
        )
        .map_err(|e| DaemonError::LockFailed(e.to_string()))
    }

    /// Refresh the daemon lock heartbeat
    pub fn refresh_lock(&self) -> Result<(), DaemonError> {
        if let Ok(Some(mut lock)) = DaemonLock::read(&self.grite_dir) {
            if lock.is_owned_by_current_process() {
                lock.refresh();
                lock.write(&self.grite_dir)?;
            }
        }
        Ok(())
    }

    /// Run the worker event loop
    pub async fn run(mut self) {
        info!(
            repo = %self.repo_root.display(),
            "Worker started"
        );

        // Acquire lock
        match self.acquire_lock() {
            Ok(_lock) => {
                debug!("Daemon lock acquired");
            }
            Err(e) => {
                error!("Failed to acquire lock: {}", e);
                return;
            }
        }

        // Notify worker started
        let _ = self
            .notify_tx
            .send(Notification::WorkerStarted {
                repo_root: self.repo_root.to_string_lossy().to_string(),
                actor_id: self.owner_actor_id.clone(),
            })
            .await;

        // Track in-flight commands so we can wait for them on shutdown
        let in_flight = Arc::new(AtomicUsize::new(0));
        // Commands that rebuild projections (sync, rebuild) run exclusively;
        // everything else runs concurrently. Otherwise a write racing a
        // rebuild could be dropped from (or fail against) the projection.
        let projection_lock = Arc::new(RwLock::new(()));
        let worker_state = Arc::clone(&self.state);

        // Event loop - commands are spawned as concurrent tasks
        while let Some(msg) = self.rx.recv().await {
            match msg {
                WorkerMessage::Command {
                    request_id,
                    actor_id,
                    command,
                    response_tx,
                } => {
                    // Clone data needed for the spawned task
                    let store = Arc::clone(&self.store);
                    let git_dir = self.git_dir.clone();
                    let in_flight = Arc::clone(&in_flight);
                    let state = Arc::clone(&worker_state);
                    let projection_lock = Arc::clone(&projection_lock);

                    let was_idle = in_flight.load(Ordering::SeqCst) == 0;
                    in_flight.fetch_add(1, Ordering::SeqCst);
                    if was_idle {
                        state.store(WorkerState::Busy, Ordering::SeqCst);
                    }

                    // Run on the blocking thread pool — sled and git2 do
                    // synchronous I/O that must not starve the async runtime.
                    tokio::task::spawn_blocking(move || {
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            // A poisoned lock only means another command panicked;
                            // the guarded data is `()`, so carry on.
                            let _guard = if rebuilds_projection(&command) {
                                ProjectionGuard::Exclusive(
                                    projection_lock.write().unwrap_or_else(|e| e.into_inner()),
                                )
                            } else {
                                ProjectionGuard::Shared(
                                    projection_lock.read().unwrap_or_else(|e| e.into_inner()),
                                )
                            };
                            execute_command(&store, &actor_id, &git_dir, &request_id, &command)
                        }));
                        let response = match result {
                            Ok(resp) => resp,
                            Err(_) => IpcResponse::error(
                                request_id,
                                "panic".to_string(),
                                "Command handler panicked".to_string(),
                            ),
                        };
                        let _ = response_tx.send(response);
                        let remaining = in_flight.fetch_sub(1, Ordering::SeqCst);
                        if remaining == 1 {
                            state.store(WorkerState::Idle, Ordering::SeqCst);
                        }
                    });
                }
                WorkerMessage::Heartbeat => {
                    if let Err(e) = self.refresh_lock() {
                        warn!("Failed to refresh lock: {}", e);
                    }
                }
                WorkerMessage::Shutdown => {
                    worker_state.store(WorkerState::ShuttingDown, Ordering::SeqCst);
                    info!("Worker shutdown requested");
                    break;
                }
            }
        }

        // Wait for in-flight commands to complete (with timeout)
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while in_flight.load(Ordering::SeqCst) > 0 {
            if tokio::time::Instant::now() >= deadline {
                warn!(
                    "Timed out waiting for {} in-flight commands",
                    in_flight.load(Ordering::SeqCst)
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // Cleanup
        self.shutdown();
        self.state.store(WorkerState::Stopped, Ordering::SeqCst);
    }

    /// Shutdown cleanup
    fn shutdown(&self) {
        // Release lock
        if let Err(e) = DaemonLock::release(&self.grite_dir) {
            warn!("Failed to release lock: {}", e);
        }

        // Flush store
        if let Err(e) = self.store.flush() {
            warn!("Failed to flush store: {}", e);
        }

        info!(
            repo = %self.repo_root.display(),
            "Worker stopped"
        );
    }
}

/// Held while a command runs; see `projection_lock` in [`Worker::run`].
/// The guards are only held for their `Drop`.
#[allow(dead_code)]
enum ProjectionGuard<'a> {
    Shared(RwLockReadGuard<'a, ()>),
    Exclusive(RwLockWriteGuard<'a, ()>),
}

/// Whether a command may rebuild the materialized view.
fn rebuilds_projection(command: &IpcCommand) -> bool {
    matches!(
        command,
        IpcCommand::Sync { .. } | IpcCommand::Rebuild { .. }
    )
}

/// Execute a command with the given context.
///
/// The command runs through the same code as a local `grite` invocation
/// (`libgrite_cli::exec`), so the response carries exactly the `data`
/// payload, warnings and error report a local run would produce.
fn execute_command(
    store: &LockedStore,
    actor_id: &str,
    git_dir: &Path,
    request_id: &str,
    command: &IpcCommand,
) -> IpcResponse {
    let env = ExecEnv {
        store,
        git_dir,
        actor_id,
    };
    match execute(&env, command) {
        Ok(out) => IpcResponse::success(request_id.to_string(), Some(out.data.to_string()))
            .with_warnings(out.warnings),
        Err(e) => IpcResponse::from_report(request_id.to_string(), &ErrorReport::from(&e)),
    }
}
