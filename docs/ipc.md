# IPC Schema

This document specifies the daemon IPC message schema used between `grite`
and `grite-daemon`. The wire format is `rkyv`-serialized structs transported over
Unix sockets with length-prefixed framing (`u32` BE + payload). JSON examples are
provided for readability; actual bytes are `rkyv`.

## Versioning

- `ipc_schema_version`: starts at `1` and increments on breaking changes. The current version is `3`.
- Requests and responses must include the same version.
- Version 2: responses carry the CLI `data` payload verbatim, error reports
  (code, message, suggestions, exit code) and warnings; command payloads
  mirror the CLI flags (for example `lock`). After upgrading, stop a daemon
  started by an older `grite` (`grite daemon stop`).
- Version 3 added `IssueRank`, `IssueRankOrder`, `IssueScore` and the `sort`
  field of `IssueList`. These change the archived layout of the command
  enum, so a version 2 daemon cannot serve a version 3 client.

## Common envelope

### Request

```json
{
  "ipc_schema_version": 3,
  "request_id": "uuid",
  "repo_root": "/path/to/repo",
  "actor_id": "<hex-16-bytes>",
  "data_dir": ".git/grite/actors/<actor_id>",
  "command": { "...": "payload" }
}
```

### Response

```json
{
  "ipc_schema_version": 3,
  "request_id": "uuid",
  "ok": true,
  "data": "{ ...JSON-encoded data payload... }",
  "warnings": ["Warning: issue:abc is locked by ... (expires in 120s)"]
}
```

`data` is exactly the `data` member of the CLI JSON envelope
(`docs/cli-json.md`). The CLI wraps it in `{schema_version, ok, data}` itself,
so output is identical to a local run. `warnings` are printed to stderr.

Errors:

```json
{
  "ipc_schema_version": 3,
  "request_id": "uuid",
  "ok": false,
  "error": {
    "code": "invalid_args",
    "message": "invalid arguments: At least one of --title or --body must be provided",
    "details": null,
    "suggestions": [],
    "exit_code": 2
  },
  "warnings": []
}
```

The error is the same report a local run produces (code from
`docs/cli-json.md`, message, suggestions, exit code); the CLI renders it
unchanged. Failures of the daemon itself (version mismatch, worker
unavailable, timeout) are reported as `ipc_error` with exit code 6.

A command that fails is still a successful IPC exchange: the client returns
the response and the caller renders the error. Only transport and protocol
failures are client errors.

## Command set

The daemon accepts the same logical commands as the CLI and executes them
with the same code as a local run (`libgrite_cli::exec`). Payloads are
equivalent to CLI flags and the response `data` matches the JSON schemas
in `docs/cli-json.md`.

### Examples

`IssueCreate` request payload:

```json
{ "IssueCreate": { "title": "...", "body": "...", "labels": ["bug"] } }
```

`IssueList` request payload:

```json
{ "IssueList": { "state": "open", "label": "bug", "sort": "rank" } }
```

`IssueLabel` request payload (`remove: true` for `label remove`):

```json
{ "IssueLabel": { "issue_id": "...", "label": "bug", "remove": false, "lock": false } }
```

`IssueRank`, `IssueRankOrder` and `IssueScore` request payloads:

```json
{ "IssueRank": { "issue_id": "...", "position": "before", "target": "...", "lock": false } }
{ "IssueRankOrder": { "issue_ids": ["...", "..."] } }
{ "IssueScore": { "issue_id": "...", "score": 0.75, "lock": false } }
```

`position` is one of `top`, `bottom`, `before`, `after` or `clear`; `target`
is set only for `before` and `after`. A `null` score clears it. `lock` is
`--lock` (`IssueRankOrder` has none: `--order` does not take `--lock`).

`Sync` request payload:

```json
{ "Sync": { "remote": "origin", "pull": true, "push": true } }
```

`Rebuild` request payload:

```json
{ "Rebuild": { "from_snapshot": false } }
```

## Notifications (PUB/SUB)

The daemon emits asynchronous notifications:

```json
{ "EventApplied": { "issue_id": "...", "event_id": "...", "ts_unix_ms": 0 } }
{ "WalSynced": { "wal_head": "<git-commit-hash>", "remote": "origin" } }
{ "LockChanged": { "resource": "path:docs/", "owner": "...", "expires_unix_ms": 0 } }
{ "SnapshotCreated": { "snapshot_ref": "refs/grite/snapshots/1700000000000" } }
```

Clients must treat unknown notification variants as ignorable.

## Timeouts and retries

- Request/response calls must have a bounded timeout (default 10s).
- On timeout, the CLI must retry using exponential backoff.
- Requests are idempotent only if the command itself is idempotent.
