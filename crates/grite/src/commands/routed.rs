//! Commands that can run locally or through the daemon.
//!
//! Both paths execute the same code (`libgrite_cli::exec`) and are rendered
//! by [`render`], so `--json` output, human output, warnings and exit codes
//! do not depend on whether a daemon handled the command.

use libgrite_cli::exec::{execute, ExecEnv};
use libgrite_core::{ErrorReport, GriteError};
use libgrite_ipc::{IpcCommand, IpcResponse};
use serde_json::Value;

use crate::cli::Cli;
use crate::context::GriteContext;
use crate::output::{format_issue_table, output_success, print_human, IssueRow};

/// Execute a routable command in this process.
pub fn run_local(cli: &Cli, cmd: &IpcCommand) -> Result<(), ErrorReport> {
    let ctx = GriteContext::resolve(cli)?;
    let store = ctx.open_store()?;
    let env = ExecEnv {
        store: &store,
        git_dir: &ctx.git_dir,
        actor_id: &ctx.actor_id,
    };
    let out = execute(&env, cmd)?;
    render(cli, cmd, &out.data, &out.warnings);
    Ok(())
}

/// Render a daemon response exactly like a local result.
pub fn handle_daemon_response(
    cli: &Cli,
    cmd: &IpcCommand,
    response: IpcResponse,
) -> Result<(), ErrorReport> {
    if !response.ok {
        return Err(match response.error {
            Some(err) => err.to_report(),
            None => GriteError::Ipc("daemon returned an error without details".to_string()).into(),
        });
    }
    let data = match response.data.as_deref() {
        Some(raw) => serde_json::from_str(raw).map_err(|e| {
            ErrorReport::from(GriteError::Ipc(format!(
                "daemon returned malformed data: {}",
                e
            )))
        })?,
        None => Value::Null,
    };
    render(cli, cmd, &data, &response.warnings);
    Ok(())
}

/// Print a command result: warnings to stderr, then the JSON envelope
/// (`--json`) or the human rendering.
pub fn render(cli: &Cli, cmd: &IpcCommand, data: &Value, warnings: &[String]) {
    if !cli.quiet {
        for w in warnings {
            eprintln!("{}", w);
        }
    }

    if !cli.json && !cli.quiet {
        match cmd {
            IpcCommand::IssueList { .. } => {
                println!("{}", format_issue_table(&issue_rows(data)));
                return;
            }
            IpcCommand::Sync { remote, .. } => print_sync_summary(cli, remote, data),
            IpcCommand::Rebuild { from_snapshot } => {
                print_rebuild_summary(cli, *from_snapshot, data)
            }
            _ => {}
        }
    }

    output_success(cli, data);
}

fn issue_rows(data: &Value) -> Vec<IssueRow> {
    let str_field =
        |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("?").to_string();
    data.get("issues")
        .and_then(Value::as_array)
        .map(|issues| {
            issues
                .iter()
                .map(|i| IssueRow {
                    id: str_field(i, "issue_id"),
                    state: str_field(i, "state"),
                    title: str_field(i, "title"),
                    created_ts: i.get("created_ts").and_then(Value::as_u64).unwrap_or(0),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn count(data: &Value, key: &str) -> u64 {
    data.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn flag(data: &Value, key: &str) -> bool {
    data.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn print_sync_summary(cli: &Cli, remote: &str, data: &Value) {
    let backfilled = count(data, "backfilled");
    if backfilled > 0 {
        print_human(
            cli,
            &format!(
                "Backfilled WAL with {} event(s) from local store",
                backfilled
            ),
        );
    }

    // Pull-only output has `events`; push-only has `rebased`; full sync has `pull_events`.
    let is_pull_only = data.get("events").is_some();
    let is_push_only = data.get("rebased").is_some();

    if is_pull_only {
        let pulled = count(data, "events");
        if pulled > 0 {
            print_human(cli, &format!("Pulled {} events from {}", pulled, remote));
        } else {
            print_human(cli, &format!("Already up to date with {}", remote));
        }
    } else if count(data, "pull_events") > 0 {
        print_human(
            cli,
            &format!(
                "Pulled {} events from {}",
                count(data, "pull_events"),
                remote
            ),
        );
    }

    let rebased = if is_push_only {
        count(data, "events_rebased")
    } else {
        count(data, "push_events_rebased")
    };
    if rebased > 0 {
        print_human(
            cli,
            &format!(
                "Conflict resolved: rebased {} local events on top of remote",
                rebased
            ),
        );
    }

    let applied = count(data, "events_applied");
    if applied > 0 {
        print_human(
            cli,
            &format!("Applied {} new event(s) to the local view", applied),
        );
    }

    if !is_pull_only {
        let success = if is_push_only {
            flag(data, "success")
        } else {
            flag(data, "push_success")
        };
        if success {
            print_human(cli, &format!("Pushed to {}", remote));
        } else {
            let msg = data.get("message").and_then(Value::as_str).unwrap_or("");
            print_human(cli, &format!("Push failed: {}", msg));
        }
    }
}

fn print_rebuild_summary(cli: &Cli, requested_snapshot: bool, data: &Value) {
    if !requested_snapshot {
        return;
    }
    match data.get("from_snapshot").and_then(Value::as_str) {
        Some(snapshot_ref) => {
            print_human(cli, &format!("Loading from snapshot: {}", snapshot_ref));
            print_human(
                cli,
                &format!(
                    "Rebuilt from {} snapshot events",
                    count(data, "snapshot_events")
                ),
            );
        }
        None => print_human(cli, "No snapshots found, falling back to full rebuild"),
    }
}
