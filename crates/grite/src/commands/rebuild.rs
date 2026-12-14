//! Rebuild command.
//!
//! Rebuild never auto-starts the daemon, but if one is running it owns the
//! store, so the rebuild is sent to it with a generous timeout. Either way
//! the work is done by `libgrite_cli::exec` and rendered identically.

use crate::cli::Cli;
use crate::commands::routed;
use crate::context::{ExecutionMode, GriteContext};
use libgrite_core::{ErrorReport, GriteError};
use libgrite_ipc::{IpcClient, IpcCommand, IpcRequest};

/// Rebuild can take much longer than normal IPC commands (minutes for large stores).
const REBUILD_TIMEOUT_MS: u64 = 300_000; // 5 minutes

pub fn run(cli: &Cli, cmd: &IpcCommand) -> Result<(), ErrorReport> {
    let ctx = GriteContext::resolve(cli)?;

    match ctx.execution_mode(cli.no_daemon) {
        ExecutionMode::Daemon { endpoint, .. } => rebuild_via_daemon(cli, &ctx, &endpoint, cmd),
        ExecutionMode::Blocked { lock } => Err(GriteError::DbBusy(format!(
            "Store is locked by pid {} (expires in {}s). \
                 Try again later or run 'grite daemon stop' first.",
            lock.pid,
            lock.time_remaining_ms() / 1000
        ))
        .into()),
        ExecutionMode::Local => routed::run_local(cli, cmd),
    }
}

/// Send rebuild command through the daemon's IPC with a long timeout.
fn rebuild_via_daemon(
    cli: &Cli,
    ctx: &GriteContext,
    endpoint: &str,
    cmd: &IpcCommand,
) -> Result<(), ErrorReport> {
    let mut client =
        IpcClient::connect_with_timeout(endpoint, REBUILD_TIMEOUT_MS).map_err(GriteError::from)?;

    let request = IpcRequest::new(
        uuid::Uuid::new_v4().to_string(),
        ctx.repo_root().to_string_lossy().to_string(),
        ctx.actor_id.clone(),
        ctx.data_dir.to_string_lossy().to_string(),
        cmd.clone(),
    );

    let response = client.send(&request).map_err(GriteError::from)?;
    routed::handle_daemon_response(cli, cmd, response)
}
