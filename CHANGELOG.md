# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Fixed
- Linked git worktrees of one clone no longer share one actor. Each linked
  worktree keeps its own default actor in `.git/worktrees/<name>/grite/config.toml`,
  created by the first grite command there or by `grite init`, so leases taken
  in one worktree conflict with another worktree's. `grite actor use` in a
  worktree changes only that worktree's default, and `grite init` keeps the
  existing repo config fields when it sets a default (#27, finding 1).

## [0.5.4] - 2026-12-18

### Added
- Backlog ranking: `RankSet` events carry a fractional rank key per issue
  (last-writer-wins). New `grite issue rank <id>
  --top|--bottom|--before|--after|--clear` and `grite issue rank --order
  <ids>`, which applies an order to a set of issues with the minimal number
  of moves. See `docs/ranking.md`.
- Issue scores: `ScoreSet` events and `grite issue score <id> <value>|--clear`.
- `grite issue list --sort created|rank`; issue JSON (list, show, export) now
  includes `rank` and `score`.
- Rank and score commands run through the shared executor
  (`libgrite_cli::exec`), so they behave identically locally and through the
  daemon (including `--lock`, lock-policy checks and event signing), and
  `RankSet`/`ScoreSet` events are merged by `grite sync` like any other event.
- `libgrite-core::rank` (key generation and move planning) and `libgrite-cli`
  `issue_rank`, `issue_rank_order`, `issue_score`.
- `context` Cargo feature (on by default) on `grite`, `libgrite-core`,
  `libgrite-cli` and `libgrite-git`. Building with `--no-default-features`
  drops `grite context` and the tree-sitter dependencies.

### Fixed
- `grite rebuild` now reads the WAL as well as the local store, so it
  restores every event in a fresh clone whose `refs/grite/*` were fetched
  with plain git, instead of reporting success with 0 events.
- `grite sync --pull` now applies pulled events to the local view. Previously
  the WAL ref moved but `issue list`/`show` never showed remote events until a
  snapshot rebuild.
- `grite sync` no longer fails with a non-fast-forward error when two clones
  appended events concurrently. Sync fetches the remote WAL into
  `refs/grite-remotes/<remote>/wal`, merges it with the local WAL (union of
  events: local-only events are re-appended on top of the remote head) and
  pushes; rejected pushes are retried after another fetch and merge (at most
  5 attempts, exponential backoff). Local events are never dropped; if every
  attempt is rejected, sync fails with `conflict` (exit 4).
- Commands routed through the daemon now print the same
  `{schema_version, ok, data}` / `{schema_version, ok, error}` JSON envelope
  and exit with the same code as local runs. Validation errors are
  `invalid_args` (exit 2) instead of `internal_error` (exit 1). Both paths
  now execute the same code (`libgrite_cli::exec`), so `--lock`, event
  signing, lock-policy checks, `snapshot` and `rebuild --from-snapshot` also
  behave the same through the daemon.
- `grite issue dep topo` output order is deterministic.
- `grite issue dep topo` includes `created_ts` and `updated_ts`, so issues
  no longer show epoch dates.
- `grite install-skill` writes `.claude/skills/grite/SKILL.md` (or
  `~/.claude/skills/grite/SKILL.md` with `--global`), where Claude Code
  discovers skills. An old flat `grite.md` is moved to
  `grite.md.<uuid>.bak` and JSON output reports `"action": "migrated"`.
- WAL chunks with several events are read back in append order.
- Rebuilding projections no longer fails when another actor's clock is behind
  and its event predates the issue's `IssueCreated`.

### Changed
- IPC schema version 3. Version 2: responses carry the CLI data payload,
  error report and warnings; payloads mirror CLI flags. Version 3: new
  `IssueRank`, `IssueRankOrder` and `IssueScore` commands and `sort` on
  `IssueList`. Stop a daemon started by an older `grite` after upgrading
  (`grite daemon stop`).
- Sync JSON output gained `events_applied`, `wal_head`, `push_attempts` and
  related fields (see `docs/cli-json.md`).
- Repository moved to github.com/tokenshore/grite (old URLs redirect).
- `grite issue dep add|remove|list` accept unique ID prefixes like other
  issue commands, and report full IDs.
- Keys in `--json` output objects are now sorted alphabetically (the same in
  local and daemon mode).
- WAL chunks may contain kind tags 15 (`RankSet`) and 16 (`ScoreSet`). Older
  releases cannot decode them, so upgrade all clients of a repository before
  ranking or scoring issues.

## [0.5.1] - 2026-05-04

## [0.5.1] - 2026-05-04

## [0.5.0] - 2026-05-02

### Added
- New `libgrite-cli` crate: programmatic API for all CLI operations, with optional async wrappers via `tokio`
- `grite install-skill` subcommand to install a Claude Code skill file per-repo or globally
- Expanded public API surface for `libgrite-core` (`IssueFilter`, `FileContext`, `ProjectContextEntry`, etc.)
- Expanded public API surface for `grite-daemon` (`Supervisor`, `Worker`, `WorkerMessage`, signal helpers)

### Changed
- `libgrite-core/src/lib.rs` now exports `actor_dir`, `list_actors`, `export_json`, `check_store_integrity`
- `grite-daemon/src/lib.rs` includes a runnable doctest example

## [0.3.0] - 2025-04-15

### Added
- Daemon mode with Unix-socket IPC for faster repeated commands
- `grite-daemon` binary and `libgrite-ipc` crate
- `grite actor` subcommand for multi-actor identity management
- `grite sync` subcommand for distributed merge and snapshot operations
- Ed25519 event signing and signature verification
- Store integrity checker (`grite db check`)
- Colored table output for `grite issue list`
- Sort-by-created-timestamp support in issue list
- Idempotent actor initialization and shared sled per repo/worker
- Git worktree support

### Changed
- Switched from libgit2 to git2 crate with vendored libgit2
- Replaced custom hash with BLAKE2b for event IDs

## [0.2.0] - 2025-03-01

### Added
- Project context extraction (`grite context`)
- File-level symbol indexing with tree-sitter
- Label and assignee management
- Issue dependencies and links
- Attachment support with SHA-256 verification
- Export to JSON and Markdown

### Changed
- Refactored storage layer to use sled for projections

## [0.1.0] - 2025-01-15

### Added
- Initial release: git-backed issue tracker
- Event-sourced data model with CRDT semantics
- Basic issue CRUD operations
- Git WAL for event persistence
