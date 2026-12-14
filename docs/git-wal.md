# Git WAL and Snapshots

## WAL ref

- Ref: `refs/grite/wal`
- Each append creates a new commit, parented to the current WAL head.
- Trees contain only WAL data; no working tree files are touched.

## WAL commit tree

```
meta.json
events/YYYY/MM/DD/<chunk>.bin
```

`meta.json` includes:

- `schema_version`
- `actor_id`
- `chunk_hash` (BLAKE2b-256 of the chunk file)
- `prev_wal` (parent commit hash)

### Chunk encoding

Chunk files contain a small header and a portable CBOR payload:

- magic: `GRITECNK`
- version: `u16`
- codec: `cbor-v1`
- payload: canonical CBOR array of `Event` records

`Event` record encoding (fixed-order array):

```
[event_id, issue_id, actor, ts_unix_ms, parent, kind_tag, kind_payload, sig]
```

- `event_id`: 32-byte bstr (BLAKE2b-256 of canonical preimage)
- `issue_id`: 16-byte bstr
- `actor`: 16-byte bstr
- `ts_unix_ms`: u64
- `parent`: null or 32-byte bstr
- `kind_tag`/`kind_payload`: same tags and payloads as in `docs/data-model.md`
- `sig`: null or bstr (optional)

Chunk integrity is verified by `chunk_hash`.

## Append algorithm

1. Read current `refs/grite/wal` head (if present).
2. Create a new commit with parent = head, adding a new chunk file.
3. Update `refs/grite/wal` to the new commit.
4. Push the ref (optional).

If the push is rejected because the remote advanced, sync merges the remote
WAL into the local one and pushes again (see below).

History is never rewritten: neither the remote's nor (except for re-appending
local-only events on top of the remote head) the local one's.

## Sync

`grite sync` = pull, then push. `--pull` and `--push` run one half.

### Pull: fetch and merge

1. Fetch the remote WAL into a remote-tracking ref, never into the local WAL:
   `+refs/grite/wal:refs/grite-remotes/<remote>/wal`. Snapshot and lock refs
   are fetched as before (`refs/grite/snapshots/*`, `refs/grite/locks/*`).
   The tracking namespace lives outside `refs/grite/` so it is never pushed.
2. Merge the remote head `R` into the local head `L`:

   | Case | Result |
   |------|--------|
   | no remote WAL, `R == L`, or `L` already contains `R` | nothing to do |
   | no local WAL, or `R` contains `L` | fast-forward `refs/grite/wal` to `R` |
   | diverged | one new commit on top of `R` holding every event reachable from `L` since `merge-base(L, R)` (the whole of `L` if there is none) whose `event_id` is not in `R`, in local append order |

   The result is the union of both event sets. Events are deduplicated by
   `event_id`. `refs/grite/wal` is moved with a compare-and-swap; if another
   local process appended in the meantime the merge starts over, so local
   events are never dropped.
3. Apply the new events to the local projection (see "Projection" below).

### Push: fast-forward with merge and retry

1. Push `refs/grite/wal:refs/grite/wal` (never forced).
2. If the remote rejects it (non-fast-forward because another clone pushed
   first), fetch and merge as above, then push again. Retries are bounded
   (5 attempts) with exponential backoff and jitter. If every attempt is
   rejected, sync fails with a `conflict` error (exit code 4); the merged
   events stay in the local WAL and the next `grite sync` picks up from there.
3. Snapshot and lock refs are pushed afterwards on a best-effort basis;
   refusals are reported as warnings.

### Projection

After a pull or push, the local materialized view catches up with the local
WAL: every WAL event the store does not have is inserted, and if anything
was new all projections are rebuilt in canonical order
(`(issue_id, ts_unix_ms, actor, event_id)`, with an issue's `IssueCreated`
first). The projection therefore depends only on the set of events, not on
WAL order or arrival order, so every clone that has the same events has the
same projection. The WAL head that was last projected is recorded in the
store, so the catch-up only reads the commits that are new since then.

This applies to any event type: sync moves opaque events and the
projection rules decide what they mean.

## Snapshots (periodic, no daemon required)

Snapshots are optional, monotonic optimization refs that speed rebuilds without changing the WAL.

- Ref format: `refs/grite/snapshots/<unix_ms>`
- A snapshot commit stores a compacted set of events plus a `snapshot.json` metadata file.
- Rebuild uses the latest snapshot, then replays WAL commits after its `wal_head`.

### Snapshot commit tree

```
snapshot.json
events/0000.bin
events/0001.bin
```

Snapshots may contain multiple chunk files. Chunks use the same `GRITECNK`
encoding as WAL chunks.

### Snapshot semantics

Snapshots must be replayable into the same materialized view as the WAL head
they reference. They may be compacted (for example, by dropping events that are
superseded by later last-writer-wins updates), but they must preserve:

- The final issue state
- All comments
- All links
- All attachments
- All labels/assignees and their current membership

### Snapshot metadata schema

`snapshot.json` includes:

- `schema_version`
- `created_ts`
- `wal_head` (commit hash)
- `event_count` (total events encoded in snapshot chunks)
- `chunks`: array of `{ path, chunk_hash, event_count }`

### When snapshots are created

Snapshots are created opportunistically, even without an always-on daemon:

- During `grite sync --push` if WAL growth exceeds a threshold
- During explicit `grite snapshot` command
- During `grite doctor --apply` if snapshot staleness is detected

When a daemon is running, it may also create snapshots on the same thresholds.

Suggested thresholds (configurable):

- WAL events since last snapshot > 10,000
- OR last snapshot older than 7 days

Snapshots are never rewritten; older snapshots can be pruned with `grite snapshot gc`.
