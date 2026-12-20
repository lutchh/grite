//! Import issues from external trackers.
//!
//! The shared part of an importer lives here: the normalized [`ImportIssue`],
//! idempotency labels, dry-run handling, per-issue error isolation and the
//! `{created, skipped, errors}` summary. Source-specific adapters (currently
//! [`git_bug`]) parse the input format and translate it into [`ImportIssue`]s,
//! so future importers (`grite import github`) can reuse this module.

pub mod git_bug;

use libgrite_cli::issue::{issue_close, issue_comment, issue_create, issue_list};
use libgrite_cli::{
    GriteContext, IssueCommentOptions, IssueCreateOptions, IssueListOptions, IssueStateOptions,
    ResolveOptions,
};
use libgrite_core::GriteError;
use serde::Serialize;

use crate::cli::{Cli, ImportCommand};
use crate::output::{output_success, print_human};

/// A single external issue normalized for import.
#[derive(Debug)]
pub struct ImportIssue {
    /// Idempotency label marking the issue as already imported (e.g. `git-bug:<id>`).
    pub label: String,
    pub title: String,
    pub body: String,
    /// Labels attached on creation. Includes [`ImportIssue::label`].
    pub labels: Vec<String>,
    /// Discussion comments ready to add, in order. Any source/author prefix is already applied.
    pub comments: Vec<String>,
    /// Close the issue after adding its comments.
    pub close: bool,
}

/// Idempotency label for an external issue: `<prefix>:<id>`.
pub fn idempotency_label(prefix: &str, id: &str) -> String {
    format!("{}:{}", prefix, id)
}

/// Counts reported by `grite import ... --json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ImportSummary {
    pub created: usize,
    pub skipped: usize,
    pub errors: usize,
}

/// What happened to one issue during an import.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueOutcome {
    Created,
    Skipped,
    WouldCreate { comments: usize, closed: bool },
    Failed,
}

/// Result of importing a batch of issues.
#[derive(Debug, Default)]
pub struct ImportReport {
    pub summary: ImportSummary,
    pub dry_run: bool,
    pub would_create: usize,
    pub issues: Vec<IssueReport>,
    pub warnings: Vec<String>,
}

/// Outcome of one issue, for human-readable output.
#[derive(Debug, Clone)]
pub struct IssueReport {
    pub title: String,
    pub label: String,
    pub outcome: IssueOutcome,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Serialize)]
struct ImportOutput {
    created: usize,
    skipped: usize,
    errors: usize,
    #[serde(skip_serializing_if = "is_false")]
    dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    would_create: Option<usize>,
}

/// Entry point for `grite import <source>`.
pub fn run(cli: &Cli, cmd: ImportCommand) -> Result<(), GriteError> {
    match cmd {
        ImportCommand::GitBug {
            input,
            from_repo,
            dry_run,
        } => {
            let ctx = GriteContext::resolve(&ResolveOptions {
                data_dir: cli.data_dir.clone(),
                actor: cli.actor.clone(),
            })?;
            let git_bug::LoadedBugs { issues, errors } =
                git_bug::load(input.as_deref(), from_repo)?;
            let mut report = import_issues(&ctx, issues, dry_run);
            report.summary.errors += errors.len();
            let mut warnings = errors;
            warnings.extend(report.warnings);
            report.warnings = warnings;
            render_report(cli, &report);
            Ok(())
        }
    }
}

/// Import normalized issues, skipping any whose idempotency label already exists.
///
/// A failure on one issue is recorded in the report (`errors` + warning) and
/// does not stop the remaining issues. With `dry_run`, nothing is written.
pub fn import_issues(ctx: &GriteContext, issues: Vec<ImportIssue>, dry_run: bool) -> ImportReport {
    let mut report = ImportReport {
        dry_run,
        ..ImportReport::default()
    };

    for issue in issues {
        let existing = issue_list(
            ctx,
            &IssueListOptions {
                state: None,
                label: Some(issue.label.clone()),
                sort: None,
            },
        );
        match existing {
            Ok(list) if !list.issues.is_empty() => {
                report.summary.skipped += 1;
                report.issues.push(IssueReport {
                    title: issue.title,
                    label: issue.label,
                    outcome: IssueOutcome::Skipped,
                });
                continue;
            }
            Ok(_) => {}
            Err(err) => {
                report.summary.errors += 1;
                report
                    .warnings
                    .push(format!("{} [{}]: {}", issue.title, issue.label, err));
                report.issues.push(IssueReport {
                    title: issue.title,
                    label: issue.label,
                    outcome: IssueOutcome::Failed,
                });
                continue;
            }
        }

        if dry_run {
            report.would_create += 1;
            report.issues.push(IssueReport {
                title: issue.title,
                label: issue.label,
                outcome: IssueOutcome::WouldCreate {
                    comments: issue.comments.len(),
                    closed: issue.close,
                },
            });
            continue;
        }

        match apply_issue(ctx, &issue) {
            Ok(()) => {
                report.summary.created += 1;
                report.issues.push(IssueReport {
                    title: issue.title,
                    label: issue.label,
                    outcome: IssueOutcome::Created,
                });
            }
            Err(err) => {
                report.summary.errors += 1;
                report
                    .warnings
                    .push(format!("{} [{}]: {}", issue.title, issue.label, err));
                report.issues.push(IssueReport {
                    title: issue.title,
                    label: issue.label,
                    outcome: IssueOutcome::Failed,
                });
            }
        }
    }

    report
}

/// Create the issue, replay its comments and close it if requested.
fn apply_issue(ctx: &GriteContext, issue: &ImportIssue) -> Result<(), GriteError> {
    let created = issue_create(
        ctx,
        &IssueCreateOptions {
            title: issue.title.clone(),
            body: issue.body.clone(),
            labels: issue.labels.clone(),
        },
    )?;

    for body in &issue.comments {
        issue_comment(
            ctx,
            &IssueCommentOptions {
                issue_id: created.issue_id.clone(),
                body: body.clone(),
                acquire_lock: false,
            },
        )?;
    }

    if issue.close {
        issue_close(
            ctx,
            &IssueStateOptions {
                issue_id: created.issue_id,
                acquire_lock: false,
            },
        )?;
    }

    Ok(())
}

fn render_report(cli: &Cli, report: &ImportReport) {
    if !cli.quiet {
        for warning in &report.warnings {
            eprintln!("warning: {}", warning);
        }
    }

    if cli.json {
        let output = ImportOutput {
            created: report.summary.created,
            skipped: report.summary.skipped,
            errors: report.summary.errors,
            dry_run: report.dry_run,
            would_create: report.dry_run.then_some(report.would_create),
        };
        output_success(cli, output);
        return;
    }

    for issue in &report.issues {
        let line = match issue.outcome {
            IssueOutcome::Created => format!("created: \"{}\" [{}]", issue.title, issue.label),
            IssueOutcome::Skipped => format!(
                "skip (already imported): \"{}\" [{}]",
                issue.title, issue.label
            ),
            IssueOutcome::WouldCreate { comments, closed } => format!(
                "would create: \"{}\" [{}] ({} comment(s), {})",
                issue.title,
                issue.label,
                comments,
                if closed { "closed" } else { "open" }
            ),
            IssueOutcome::Failed => format!("failed: \"{}\" [{}]", issue.title, issue.label),
        };
        print_human(cli, &line);
    }

    if report.dry_run {
        print_human(
            cli,
            &format!(
                "Dry run: {} would be created, {} skipped, {} error(s)",
                report.would_create, report.summary.skipped, report.summary.errors
            ),
        );
    } else {
        print_human(
            cli,
            &format!(
                "Imported {} issue(s), {} skipped, {} error(s)",
                report.summary.created, report.summary.skipped, report.summary.errors
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idempotency_label_is_prefix_and_id() {
        assert_eq!(idempotency_label("git-bug", "abc123"), "git-bug:abc123");
        assert_eq!(idempotency_label("gh", "42"), "gh:42");
    }
}
