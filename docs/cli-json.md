# CLI JSON Output

This document defines the JSON output schemas returned by `grite` when `--json`
is provided. Schemas are versioned independently of the WAL schema.

## Envelope

All JSON responses use a common envelope. It is byte-for-byte identical
whether a command runs locally (`--no-daemon`) or through the daemon, and so
are the exit codes: both modes run the same code and the daemon sends the
`data` payload or error report back unchanged. Object keys are sorted.


```json
{
  "schema_version": 1,
  "ok": true,
  "data": { }
}
```

Errors are returned as:

```json
{
  "schema_version": 1,
  "ok": false,
  "error": {
    "code": "not_found",
    "message": "issue not found",
    "details": { }
  }
}
```

### Error codes (stable)

- `invalid_args`: CLI usage error or invalid flag value
- `not_found`: issue/actor/ref not found
- `conflict`: lock conflict or concurrent WAL update
- `db_busy`: data dir owned by another process or daemon
- `io_error`: filesystem error
- `git_error`: git command or ref failure
- `wal_error`: malformed WAL data or hash mismatch
- `ipc_error`: daemon IPC failure
- `internal_error`: unexpected error

### Exit codes

- `0`: success (`ok: true`)
- `2`: invalid arguments
- `3`: not found
- `4`: conflict or lock violation
- `5`: environment error (not a git repo, missing config, db busy)
- `1`: any other failure

## Common types

All IDs are lowercase hex without `0x`:

- `actor_id`: 16-byte hex
- `issue_id`: 16-byte hex
- `event_id`: 32-byte hex

Times are `ts_unix_ms` (milliseconds since Unix epoch).

For event objects:

- `actor` is an `actor_id`
- `parent` is an `event_id` or `null`

### Issue summary

```json
{
  "issue_id": "...",
  "title": "...",
  "state": "open",
  "labels": ["bug", "p0"],
  "assignees": ["alice"],
  "created_ts": 1700000000000,
  "updated_ts": 1700000000000,
  "comment_count": 3,
  "rank": "V",
  "score": 0.75
}
```

`rank` is the issue's backlog rank key and `score` its numeric score (see
[Ranking](ranking.md)). Both are `null` when unset.

### Event

```json
{
  "event_id": "...",
  "issue_id": "...",
  "actor": "...",
  "ts_unix_ms": 1700000000000,
  "parent": null,
  "kind": { "IssueCreated": { "title": "...", "body": "...", "labels": ["bug"] } }
}
```

### Ordering

- Issue lists are sorted by `(created_ts, issue_id)` by default. With
  `--sort rank` they are in backlog order: ranked issues by `(rank, issue_id)`,
  then unranked issues by `(created_ts, issue_id)`.
- Event lists are sorted by `(issue_id, ts_unix_ms, actor, event_id)`.

## Command outputs

The JSON blocks below describe the `data` payload inside the envelope.

### `grite init`

```json
{
  "actor_id": "...",
  "data_dir": ".git/grite/actors/<actor_id>",
  "repo_config": ".git/grite/config.toml"
}
```

### `grite actor init`

```json
{
  "actor_id": "...",
  "label": "work-laptop",
  "data_dir": ".git/grite/actors/<actor_id>"
}
```

### `grite actor list`

```json
{ "actors": [ { "actor_id": "...", "label": "...", "data_dir": "..." } ] }
```

### `grite actor show`

```json
{ "actor": { "actor_id": "...", "label": "...", "created_ts": 1700000000000 } }
```

### `grite actor current`

```json
{ "actor_id": "...", "data_dir": "...", "source": "repo_default|env|flag|auto" }
```

### `grite actor use`

```json
{ "default_actor": "...", "repo_config": ".git/grite/config.toml" }
```

### `grite issue create`

```json
{ "issue_id": "...", "event_id": "...", "wal_head": "<git-commit-hash>" }
```

### `grite issue update`

```json
{ "issue_id": "...", "event_id": "...", "wal_head": "<git-commit-hash>" }
```

### `grite issue comment`

```json
{ "issue_id": "...", "event_id": "...", "wal_head": "<git-commit-hash>" }
```

### `grite issue close`

```json
{ "issue_id": "...", "event_id": "...", "state": "closed", "wal_head": "<git-commit-hash>" }
```

### `grite issue reopen`

```json
{ "issue_id": "...", "event_id": "...", "state": "open", "wal_head": "<git-commit-hash>" }
```

### `grite issue label add|remove`

```json
{ "issue_id": "...", "event_id": "...", "wal_head": "<git-commit-hash>" }
```

### `grite issue assignee add|remove`

```json
{ "issue_id": "...", "event_id": "...", "wal_head": "<git-commit-hash>" }
```

### `grite issue link add`

```json
{ "issue_id": "...", "event_id": "...", "wal_head": "<git-commit-hash>" }
```

### `grite issue attachment add`

```json
{ "issue_id": "...", "event_id": "...", "wal_head": "<git-commit-hash>" }
```

### `grite issue dep add`

```json
{
  "event_id": "...",
  "issue_id": "...",
  "target": "...",
  "dep_type": "blocks",
  "action": "added"
}
```

### `grite issue dep remove`

```json
{
  "event_id": "...",
  "issue_id": "...",
  "target": "...",
  "dep_type": "blocks",
  "action": "removed"
}
```

### `grite issue dep list`

```json
{
  "issue_id": "...",
  "direction": "dependencies|dependents",
  "deps": [
    { "issue_id": "...", "dep_type": "blocks", "title": "..." }
  ]
}
```

### `grite issue dep topo`

```json
{
  "issues": [
    { "issue_id": "...", "title": "...", "state": "open", "labels": ["..."] }
  ],
  "order": "topological"
}
```

### `grite issue list`

```json
{ "issues": [ { "...": "IssueSummary" } ], "total": 12 }
```

`--sort created|rank` selects the order (default `created`, see Ordering).

### `grite issue rank`

Covers `<id> --top|--bottom|--before <id>|--after <id>|--clear` and
`--order <id1>,<id2>,...`.

```json
{
  "moved": [ { "issue_id": "...", "rank": "V" } ],
  "rebalanced": [ { "issue_id": "...", "rank": "k" } ],
  "event_ids": ["..."],
  "wal_head": "<git-commit-hash>"
}
```

- `moved`: issues whose position changed, in final backlog order. For `--clear`
  the single entry has `"rank": null`. For `--before`/`--after` an unranked
  target, the target appears here too, because it was given a rank first.
- `rebalanced`: neighbours whose key was rewritten to make room. Their order
  did not change.
- `event_ids`: one `RankSet` event per entry, all in one WAL commit.
- A request that would not change the order returns empty lists and
  `"wal_head": null`.

### `grite issue score`

```json
{ "issue_id": "...", "event_id": "...", "score": 0.75, "wal_head": "<git-commit-hash>" }
```

`score` is `null` after `--clear`.

### `grite issue show`

```json
{
  "issue": { "...": "IssueSummary" },
  "events": [ { "...": "Event" } ]
}
```

### `grite sync`

```json
{
  "pulled": true,
  "pushed": true,
  "pull_events": 2,
  "pull_wal_head": "<git-commit-hash>",
  "push_success": true,
  "push_rebased": true,
  "push_events_rebased": 3,
  "push_attempts": 1,
  "events_applied": 2,
  "backfilled": 0,
  "wal_head": "<git-commit-hash>",
  "message": "..."
}
```

- `pull_events`: remote events that were new to the local WAL
- `push_rebased` / `push_events_rebased`: local-only events re-appended on top of the remote WAL head because both sides had diverged
- `push_attempts`: WAL push attempts (more than 1 if another clone pushed concurrently)
- `events_applied`: events newly applied to the local projection
- `backfilled`: store events copied into an empty WAL before the first push

If the push is still rejected after the bounded retries, the command fails with `conflict` (exit 4).

### `grite sync --pull`

```json
{
  "success": true,
  "events": 2,
  "events_applied": 2,
  "events_rebased": 0,
  "wal_head": "<git-commit-hash>",
  "remote_wal_head": "<git-commit-hash>",
  "message": "..."
}
```

### `grite sync --push`

```json
{
  "success": true,
  "rebased": true,
  "events_rebased": 3,
  "events_pulled": 1,
  "events_applied": 1,
  "backfilled": 0,
  "attempts": 2,
  "wal_head": "<git-commit-hash>",
  "message": "..."
}
```

### `grite doctor`

```json
{
  "checks": [
    { "id": "wal_ref", "status": "ok|warn|error", "message": "...", "plan": ["..."] }
  ],
  "applied": [ "rebuild", "fetch" ]
}
```

### `grite rebuild`

```json
{
  "wal_head": "<git-commit-hash>",
  "event_count": 1234,
  "from_snapshot": "refs/grite/snapshots/1700000000000",
  "snapshot_events": 1200
}
```

`from_snapshot` and `snapshot_events` are `null` for a full rebuild.

### `grite db stats`

```json
{
  "path": ".git/grite/actors/<actor_id>/sled",
  "size_bytes": 1234567,
  "event_count": 1234,
  "issue_count": 12,
  "last_rebuild_ts": 1700000000000,
  "events_since_rebuild": 42,
  "days_since_rebuild": 3,
  "rebuild_recommended": false
}
```

### `grite db check`

```json
{
  "events_checked": 1234,
  "events_valid": 1234,
  "corrupt_count": 0,
  "errors": []
}
```

### `grite db verify`

```json
{
  "events_checked": 1234,
  "signatures_checked": 1000,
  "signatures_valid": 1000,
  "error_count": 0,
  "errors": []
}
```

### `grite import git-bug`

```json
{ "created": 2, "skipped": 1, "errors": 0 }
```

`created` is the number of issues created, `skipped` the number of bugs whose
idempotency label (`git-bug:<id>`) already exists, and `errors` the number of
bugs that failed. A per-bug error is reported as a warning on stderr and does
not stop the remaining bugs.

With `--dry-run` nothing is written and the payload also includes
`"dry_run": true` and `"would_create": <n>`. Import runs locally, not through
the daemon.

### `grite export`

```json
{
  "format": "json|md",
  "output_path": ".grite/export.json",
  "wal_head": "<git-commit-hash>",
  "event_count": 1234
}
```

### `grite snapshot`

```json
{
  "snapshot_ref": "refs/grite/snapshots/1700000000000",
  "wal_head": "<git-commit-hash>",
  "event_count": 1234
}
```

### `grite snapshot gc`

```json
{ "deleted": ["refs/grite/snapshots/1690000000000"] }
```

### `grite lock acquire|renew|release`

```json
{
  "lock": {
    "resource": "path:docs/cli.md",
    "owner": "<actor_id>",
    "nonce": "<random>",
    "expires_unix_ms": 1700000000000
  }
}
```

### `grite lock status`

```json
{
  "locks": [ { "...": "lock" } ],
  "conflicts": [ { "resource": "...", "owner": "...", "expires_unix_ms": 1700000000000 } ]
}
```

### `grite lock gc`

```json
{ "expired_pruned": 3 }
```

### `grite daemon status`

```json
{
  "daemon": {
    "running": true,
    "pid": 12345,
    "endpoint": "/tmp/grite-daemon.sock",
    "workers": [
      { "repo_root": "/path/to/repo", "actor_id": "...", "data_dir": "..." }
    ]
  }
}
```

### `grite daemon stop`

```json
{ "stopped": true }
```

### `grite context index`

```json
{
  "indexed": 42,
  "skipped": 15,
  "total_files": 57
}
```

### `grite context query`

```json
{
  "query": "Config",
  "matches": [
    { "symbol": "Config", "path": "src/config.rs" }
  ],
  "count": 1
}
```

### `grite context show`

```json
{
  "path": "src/main.rs",
  "language": "rust",
  "summary": "rust file with 2 functions: main, setup",
  "content_hash": "a1b2c3d4...",
  "symbols": [
    { "name": "main", "kind": "function", "line_start": 1, "line_end": 10 }
  ],
  "symbol_count": 1
}
```

### `grite context project`

```json
{
  "entries": [
    { "key": "api_version", "value": "v2" }
  ],
  "count": 1
}
```

### `grite context project <key>`

```json
{
  "key": "api_version",
  "value": "v2"
}
```

### `grite context set`

```json
{
  "key": "api_version",
  "value": "v2",
  "action": "set"
}
