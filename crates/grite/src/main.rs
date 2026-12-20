mod agents_md;
mod cli;
mod commands;
mod context;
mod event_helper;
mod output;
mod router;

use clap::Parser;
use cli::{Cli, Command};
use libgrite_core::{ErrorReport, GriteError};

fn main() {
    let cli = Cli::parse();

    if let Err(report) = run_command(&cli) {
        output::output_error(&cli, &report);
        std::process::exit(report.exit_code);
    }
}

fn run_command(cli: &Cli) -> Result<(), ErrorReport> {
    // Commands that can run in the daemon execute the same code locally and
    // remotely (libgrite_cli::exec) and are rendered the same way.
    if let Some(ipc_cmd) = router::cli_to_ipc_command(&cli.command) {
        if router::should_route_through_daemon(&cli.command) {
            if let Some(result) = try_route_through_daemon(cli, &ipc_cmd)? {
                return result;
            }
            // Fall through to local execution if daemon not available
        }
        if let Command::Rebuild { .. } = &cli.command {
            return commands::rebuild::run(cli, &ipc_cmd);
        }
        return commands::routed::run_local(cli, &ipc_cmd);
    }

    // Local-only commands
    let result = match &cli.command {
        Command::Init { no_agents_md } => commands::init::run(cli, *no_agents_md),
        Command::Actor { cmd } => commands::actor::run(cli, cmd.clone()),
        Command::Db { cmd } => commands::db::run(cli, cmd.clone()),
        Command::Daemon { cmd } => commands::daemon::run(cli, cmd.clone()),
        Command::Lock { cmd } => commands::lock::run(cli, cmd.clone()),
        Command::Doctor { fix } => commands::doctor::run(cli, *fix),
        #[cfg(feature = "context")]
        Command::Context { cmd } => commands::context::run(cli, cmd.clone()),
        Command::InstallSkill { global, force } => {
            commands::install_skill::run(cli, *global, *force)
        }
        Command::Import { cmd } => commands::import::run(cli, cmd.clone()),
        Command::Issue { .. }
        | Command::Export { .. }
        | Command::Rebuild { .. }
        | Command::Sync { .. }
        | Command::Snapshot { .. } => unreachable!("routable commands are handled above"),
    };
    result.map_err(ErrorReport::from)
}

/// Try to route a command through the daemon.
/// Returns:
/// - Ok(Some(Ok(()))) if daemon handled the command successfully
/// - Ok(Some(Err(_))) if daemon returned an error
/// - Ok(None) if should execute locally (no daemon or --no-daemon)
/// - Err(_) if blocked by another process
fn try_route_through_daemon(
    cli: &Cli,
    ipc_cmd: &libgrite_ipc::IpcCommand,
) -> Result<Option<Result<(), ErrorReport>>, ErrorReport> {
    // Try to get context - may fail for init command
    let ctx = match context::GriteContext::resolve(cli) {
        Ok(ctx) => ctx,
        Err(_) => return Ok(None), // Execute locally
    };

    match router::route_command(&ctx, cli, ipc_cmd.clone())? {
        router::RouteResult::Local => Ok(None),
        router::RouteResult::DaemonResponse(response) => Ok(Some(
            commands::routed::handle_daemon_response(cli, ipc_cmd, response),
        )),
        router::RouteResult::Blocked { pid, expires_in_ms } => {
            Err(GriteError::DbBusy(format!(
                "Data directory locked by daemon (PID {}, expires in {}s). Use --no-daemon to wait or try later.",
                pid,
                expires_in_ms / 1000
            ))
            .into())
        }
    }
}
