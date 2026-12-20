//! Reader for `git-bug` JSON output.
//!
//! Accepts either one JSON array of `BugSnapshot` objects (for example the
//! concatenation of several `git bug bug show <id> --format json` calls), a
//! directory of `<id>.json` files, or the current repository via `--from-repo`,
//! which shells out to `git bug`.

use std::fs;
use std::io;
use std::path::Path;
use std::process::Command;

use libgrite_core::GriteError;
use serde::{Deserialize, Deserializer};

use super::{idempotency_label, ImportIssue};

const SOURCE: &str = "git-bug";

/// Bugs loaded from an input source, plus per-bug errors that should not abort the import.
#[derive(Debug, Default)]
pub struct LoadedBugs {
    pub issues: Vec<ImportIssue>,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct GitBugIdentity {
    #[serde(default, deserialize_with = "null_to_default")]
    name: String,
    #[serde(default, deserialize_with = "null_to_default")]
    login: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct GitBugComment {
    #[serde(default, deserialize_with = "null_to_default")]
    author: GitBugIdentity,
    #[serde(default, deserialize_with = "null_to_default")]
    message: String,
}

/// The fields of a `git-bug` `BugSnapshot` that the importer uses.
///
/// `human_id`, `create_time`, `edit_time`, `author`, `actors` and `participants`
/// are ignored (authors become text prefixes, timestamps become the import time).
#[derive(Debug, Clone, Default, Deserialize)]
struct GitBugSnapshot {
    #[serde(default, deserialize_with = "null_to_default")]
    id: String,
    #[serde(default, deserialize_with = "null_to_default")]
    title: String,
    #[serde(default, deserialize_with = "null_to_default")]
    status: String,
    #[serde(default, deserialize_with = "null_to_default")]
    labels: Vec<String>,
    #[serde(default, deserialize_with = "null_to_default")]
    comments: Vec<GitBugComment>,
}

/// The only field of a `git-bug` `BugExcerpt` needed to fetch full snapshots.
#[derive(Debug, Clone, Default, Deserialize)]
struct GitBugExcerpt {
    #[serde(default, deserialize_with = "null_to_default")]
    id: String,
}

/// Go serializes nil slices as `null`; treat explicit `null` like a missing field.
fn null_to_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// Load bugs from `--input <path>` or from `git bug` in the current repository.
pub fn load(input: Option<&Path>, from_repo: bool) -> Result<LoadedBugs, GriteError> {
    match (input, from_repo) {
        (Some(path), false) => load_path(path),
        (None, true) => load_from_repo(),
        _ => Err(GriteError::InvalidArgs(
            "exactly one of --input or --from-repo is required".to_string(),
        )),
    }
}

fn load_path(path: &Path) -> Result<LoadedBugs, GriteError> {
    let metadata = fs::metadata(path).map_err(|e| {
        GriteError::InvalidArgs(format!("cannot read input path {}: {}", path.display(), e))
    })?;
    if metadata.is_dir() {
        load_directory(path)
    } else {
        load_array_file(path)
    }
}

fn load_array_file(path: &Path) -> Result<LoadedBugs, GriteError> {
    let raw = fs::read_to_string(path).map_err(|e| {
        GriteError::InvalidArgs(format!("failed to read {}: {}", path.display(), e))
    })?;
    let snapshots: Vec<GitBugSnapshot> = serde_json::from_str(&raw).map_err(|e| {
        GriteError::InvalidArgs(format!(
            "failed to parse {} as a JSON array of git-bug bug snapshots \
             (use the output of `git bug bug show <id> --format json`): {}",
            path.display(),
            e
        ))
    })?;

    let mut loaded = LoadedBugs::default();
    for snapshot in snapshots {
        collect_snapshot(&mut loaded, snapshot, &path.display().to_string());
    }
    Ok(loaded)
}

fn load_directory(dir: &Path) -> Result<LoadedBugs, GriteError> {
    let entries = fs::read_dir(dir).map_err(|e| {
        GriteError::InvalidArgs(format!(
            "failed to read input directory {}: {}",
            dir.display(),
            e
        ))
    })?;

    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| {
            GriteError::InvalidArgs(format!(
                "failed to read input directory {}: {}",
                dir.display(),
                e
            ))
        })?;
        let path = entry.path();
        let is_json = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
        if path.is_file() && is_json {
            files.push(path);
        }
    }
    files.sort();

    if files.is_empty() {
        return Err(GriteError::InvalidArgs(format!(
            "no .json files found in {}",
            dir.display()
        )));
    }

    let mut loaded = LoadedBugs::default();
    for path in files {
        let raw = match fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(e) => {
                loaded
                    .errors
                    .push(format!("{}: failed to read: {}", path.display(), e));
                continue;
            }
        };
        match serde_json::from_str::<GitBugSnapshot>(&raw) {
            Ok(snapshot) => collect_snapshot(&mut loaded, snapshot, &path.display().to_string()),
            Err(e) => loaded.errors.push(format!(
                "{}: invalid git-bug snapshot: {}",
                path.display(),
                e
            )),
        }
    }
    Ok(loaded)
}

fn load_from_repo() -> Result<LoadedBugs, GriteError> {
    let listing = match run_git_bug(&["bug", "--format", "json"]) {
        Ok(output) => output,
        Err(GitBugFailure::NotAvailable(detail)) => return Err(git_bug_unavailable(&detail)),
        Err(GitBugFailure::Failed(detail)) => {
            return Err(GriteError::Io(io::Error::other(format!(
                "`git bug bug --format json` failed: {}",
                detail
            ))))
        }
    };
    let excerpts: Vec<GitBugExcerpt> = serde_json::from_slice(&listing).map_err(|e| {
        GriteError::InvalidArgs(format!(
            "failed to parse `git bug bug --format json` output: {}",
            e
        ))
    })?;

    let mut loaded = LoadedBugs::default();
    for excerpt in excerpts {
        let id = excerpt.id.trim().to_string();
        if id.is_empty() {
            loaded
                .errors
                .push("`git bug bug --format json` returned a bug without an id".to_string());
            continue;
        }
        match run_git_bug(&["bug", "show", &id, "--format", "json"]) {
            Ok(output) => match serde_json::from_slice::<GitBugSnapshot>(&output) {
                Ok(snapshot) => collect_snapshot(&mut loaded, snapshot, &id),
                Err(e) => loaded
                    .errors
                    .push(format!("git-bug {}: invalid snapshot JSON: {}", id, e)),
            },
            Err(GitBugFailure::NotAvailable(detail)) => return Err(git_bug_unavailable(&detail)),
            Err(GitBugFailure::Failed(detail)) => loaded.errors.push(format!(
                "git-bug {}: `git bug bug show` failed: {}",
                id, detail
            )),
        }
    }
    Ok(loaded)
}

fn collect_snapshot(loaded: &mut LoadedBugs, snapshot: GitBugSnapshot, context: &str) {
    match snapshot_to_issue(snapshot) {
        Ok(issue) => loaded.issues.push(issue),
        Err(err) => loaded.errors.push(format!("{}: {}", context, err)),
    }
}

fn author_name(author: &GitBugIdentity) -> &str {
    let name = author.name.trim();
    if !name.is_empty() {
        return name;
    }
    let login = author.login.trim();
    if !login.is_empty() {
        return login;
    }
    "unknown"
}

fn format_comment(comment: &GitBugComment) -> String {
    format!(
        "**{}** (imported from {}):\n{}",
        author_name(&comment.author),
        SOURCE,
        comment.message
    )
}

fn snapshot_to_issue(snapshot: GitBugSnapshot) -> Result<ImportIssue, String> {
    let id = snapshot.id.trim();
    if id.is_empty() {
        return Err(format!(
            "bug snapshot is missing an id (title: {:?})",
            snapshot.title
        ));
    }

    let label = idempotency_label(SOURCE, id);
    let mut labels: Vec<String> = snapshot
        .labels
        .into_iter()
        .filter(|label| !label.trim().is_empty())
        .collect();
    if !labels.iter().any(|existing| existing == &label) {
        labels.push(label.clone());
    }

    // In git-bug the first comment is the bug's description.
    let mut comments = snapshot.comments.into_iter();
    let body = comments
        .next()
        .map(|comment| comment.message)
        .unwrap_or_default();
    let comments = comments.map(|comment| format_comment(&comment)).collect();

    Ok(ImportIssue {
        label,
        title: snapshot.title,
        body,
        labels,
        comments,
        close: snapshot.status.trim().eq_ignore_ascii_case("closed"),
    })
}

enum GitBugFailure {
    NotAvailable(String),
    Failed(String),
}

fn run_git_bug(args: &[&str]) -> Result<Vec<u8>, GitBugFailure> {
    let output = Command::new("git")
        .arg("bug")
        .args(args)
        .output()
        .map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                GitBugFailure::NotAvailable("git executable not found".to_string())
            } else {
                GitBugFailure::Failed(format!("failed to run git: {}", e))
            }
        })?;

    if output.status.success() {
        return Ok(output.stdout);
    }

    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let detail = if !stderr.is_empty() {
        stderr
    } else if !stdout.is_empty() {
        stdout
    } else {
        format!("git exited with {}", output.status)
    };

    // `git` reports an unknown subcommand this way when git-bug is not on PATH.
    if detail.to_lowercase().contains("is not a git command") {
        Err(GitBugFailure::NotAvailable(detail))
    } else {
        Err(GitBugFailure::Failed(detail))
    }
}

fn git_bug_unavailable(detail: &str) -> GriteError {
    GriteError::Io(io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "`git bug` is not available on PATH ({}). Install git-bug or pass --input <dir-or-file>.",
            detail
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(json: &str) -> GitBugSnapshot {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn first_comment_becomes_body_and_the_rest_are_prefixes() {
        let issue = snapshot_to_issue(snapshot(
            r#"{
                "id": "abc123",
                "title": "Broken thing",
                "status": "open",
                "labels": ["bug"],
                "comments": [
                    {"author": {"name": "Alice", "login": "alice"}, "message": "Description"},
                    {"author": {"name": "Bob", "login": "bob"}, "message": "More details"},
                    {"author": {"name": "", "login": "carol"}, "message": "Fixed?"}
                ]
            }"#,
        ))
        .unwrap();

        assert_eq!(issue.label, "git-bug:abc123");
        assert_eq!(issue.title, "Broken thing");
        assert_eq!(issue.body, "Description");
        assert_eq!(
            issue.comments,
            vec![
                "**Bob** (imported from git-bug):\nMore details".to_string(),
                "**carol** (imported from git-bug):\nFixed?".to_string(),
            ]
        );
        assert_eq!(
            issue.labels,
            vec!["bug".to_string(), "git-bug:abc123".to_string()]
        );
        assert!(!issue.close);
    }

    #[test]
    fn author_name_falls_back_to_login_then_unknown() {
        assert_eq!(
            author_name(&GitBugIdentity {
                name: " Alice ".to_string(),
                login: "alice".to_string()
            }),
            "Alice"
        );
        assert_eq!(
            author_name(&GitBugIdentity {
                name: "".to_string(),
                login: "alice".to_string()
            }),
            "alice"
        );
        assert_eq!(author_name(&GitBugIdentity::default()), "unknown");
        assert_eq!(
            format_comment(&GitBugComment::default()),
            "**unknown** (imported from git-bug):\n"
        );
    }

    #[test]
    fn marker_label_is_added_once_and_empty_labels_are_dropped() {
        let issue = snapshot_to_issue(snapshot(
            r#"{
                "id": "abc123",
                "title": "T",
                "status": "closed",
                "labels": ["", "git-bug:abc123", "bug"],
                "comments": []
            }"#,
        ))
        .unwrap();

        assert_eq!(
            issue.labels,
            vec!["git-bug:abc123".to_string(), "bug".to_string()]
        );
        assert!(issue.comments.is_empty());
        assert_eq!(issue.body, "");
        assert!(issue.close);
    }

    #[test]
    fn null_lists_and_missing_fields_are_tolerated() {
        let issue = snapshot_to_issue(snapshot(
            r#"{"id": "abc123", "title": "T", "labels": null, "comments": null}"#,
        ))
        .unwrap();
        assert_eq!(issue.labels, vec!["git-bug:abc123".to_string()]);
        assert!(issue.comments.is_empty());
        assert!(!issue.close);
    }

    #[test]
    fn missing_id_is_an_error() {
        let err = snapshot_to_issue(snapshot(r#"{"title": "No id", "comments": []}"#)).unwrap_err();
        assert!(err.contains("missing an id"), "{}", err);
    }

    #[test]
    fn excerpt_list_with_comment_counts_is_not_a_snapshot_array() {
        let err = serde_json::from_str::<Vec<GitBugSnapshot>>(
            r#"[{"id": "abc123", "title": "T", "status": "open", "comments": 2}]"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("expected a sequence"), "{}", err);
    }
}
