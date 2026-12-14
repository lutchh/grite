# Syncing with Remotes

This guide explains how to synchronize your grite issues with remote repositories.

## Overview

Grite stores all data in git refs (`refs/grite/*`), which sync via standard `git fetch/push`. This means:

- Issues travel with your repository
- Works with any git remote (GitHub, GitLab, etc.)
- Automatic conflict resolution via CRDT merging

## Full Sync

The simplest way to sync is a full sync:

```bash
grite sync
```

This performs:

1. **Pull**: Fetch the remote WAL and merge it with yours (union of events)
2. **Apply**: Add the new events to the local database, so `grite issue list` shows them right away
3. **Push**: Push the merged WAL to the remote

## Pull Only

To only fetch changes from the remote:

```bash
grite sync --pull
```

Use this when you want to see what others have done without pushing your changes. Pulled issues and comments are visible immediately; no rebuild is needed.

## Push Only

To only push your changes:

```bash
grite sync --push
```

Use this when you're confident your changes won't conflict and want a quick push.

## Specifying a Remote

By default, grite syncs with `origin`. To use a different remote:

```bash
grite sync --remote upstream
```

## Handling Conflicts

### Automatic Merge

If you and someone else both added events since your last sync, the two
WALs have diverged. Grite merges them automatically:

1. Fetches the remote WAL (without touching your local one)
2. Keeps the remote history as-is and re-appends your local-only events on top of it
3. Pushes (now a fast-forward)
4. If someone pushed again in the meantime, repeats from step 1

Nothing is ever lost: the result is the union of everyone's events. The
output shows when this happens:

```
Pulled 2 events from origin
Conflict resolved: rebased 3 local events on top of remote
Applied 2 new event(s) to the local view
Pushed to origin
```

### Why This Works

Grite uses CRDT semantics, so all events are commutative:

- **Last-writer-wins** for title, body, state
- **Add/remove sets** for labels, assignees
- **Append-only** for comments

No manual conflict resolution is ever needed.

## Concurrent Agents

Multiple agents can work on the same repository safely:

### Same Machine

Each agent should use its own actor:

```bash
# Agent 1
grite actor init --label "agent-1"

# Agent 2 (different terminal/process)
grite actor init --label "agent-2"
```

### Different Machines

Just sync regularly:

```bash
# Machine A makes changes
grite issue create --title "Task from A"
grite sync --push

# Machine B pulls and makes changes
grite sync --pull
grite issue create --title "Task from B"
grite sync --push

# Machine A pulls the combined state
grite sync --pull
```

## JSON Output

Get structured sync results:

```bash
grite sync --json
```

```json
{
  "schema_version": 1,
  "ok": true,
  "data": {
    "pulled": true,
    "pushed": true,
    "pull_events": 2,
    "pull_wal_head": "abc123...",
    "push_success": true,
    "push_rebased": true,
    "push_events_rebased": 3,
    "push_attempts": 1,
    "events_applied": 2,
    "backfilled": 0,
    "wal_head": "def456...",
    "message": "..."
  }
}
```

## Retry Behavior

When the remote rejects a push because another clone pushed first:

1. Grite fetches and merges the remote WAL, then pushes again
2. At most 5 attempts, with exponential backoff (50ms, 100ms, 200ms, ... plus jitter)

If all attempts are rejected, sync fails with a `conflict` error (exit code 4).
Your events are kept in the local WAL; run `grite sync` again.

## Offline Workflow

Grite works fully offline:

```bash
# Work offline
grite issue create --title "Offline task 1"
grite issue create --title "Offline task 2"
grite issue close <id>

# Later, when connected
grite sync
```

All your changes sync when you're back online.

## Best Practices

### Sync Before Starting Work

```bash
grite sync --pull
# Now work with latest state
```

### Sync After Completing Tasks

```bash
grite issue close <id>
grite sync --push
```

### Use Full Sync for Safety

```bash
# Most reliable approach
grite sync  # pull + push
```

### Handle Errors Gracefully

```bash
if ! grite sync --push; then
  echo "Sync failed, trying full sync..."
  grite sync
fi
```

## Common Issues

### "Remote rejected push"

**Cause**: Someone else pushed while you were working.

**Solution**: Normally handled automatically (merge and retry). If it keeps happening (many clones pushing at once), run `grite sync` again.

### "Network unreachable"

**Cause**: No internet connection.

**Solution**: Work offline and sync later. Your changes are safe in the local WAL.

### "Remote ref not found"

**Cause**: First sync or remote doesn't have grite refs yet.

**Solution**: This is normal for new repositories. Push will create the refs:

```bash
grite sync --push
```

## Next Steps

- [Actor Identity](actors.md) - Multi-agent coordination
- [Distributed Locks](locking.md) - Coordinate work with locks
- [Operations](../operations/index.md) - Troubleshooting sync issues
