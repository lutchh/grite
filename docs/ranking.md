# Ranking

Grite can keep a backlog order ("rank") and a numeric score per issue. Both are ordinary events in the WAL, so they sync and merge like every other field. They are designed so that an external ranking tool can write its result back into the repo with `grite issue rank --order` and `grite issue score`.

## Rank keys

An issue's position is a rank key: a string of base-62 digits read as a fraction in the open interval `(0, 1)`.

- Alphabet: `0-9A-Za-z`, in ASCII order, so plain byte-wise string comparison gives the backlog order.
- A key is non-empty and never ends in `0`. That guarantees a key exists between any two distinct keys.
- The first key handed out is `V` (the midpoint). The next one at the bottom is `k`, the next one at the top is `F`, and a key between `V` and `W` is `VV`.

Moving an issue writes one new key for that issue only. No other issue changes, which keeps concurrent moves from conflicting.

### Key growth and rebalancing

Inserting into the same gap again and again makes keys longer: each insert halves the gap, so a key gains one digit about every six inserts. When a new key would be longer than 10 digits, the planner re-spreads a window of neighbours around the gap instead. The window starts at the two neighbours and doubles until evenly spaced keys of at most 6 digits fit between its outer bounds. In the worst case it covers the whole ranked list. Rebalanced issues keep their order relative to each other and to every other issue, so only their keys change. Command output lists them under `rebalanced`.

The planner also rebalances when two neighbours have the same key (see "Concurrency" below) or a malformed key written by another tool.

## Events

| Tag | Event | Payload | Meaning |
|-----|-------|---------|---------|
| 15 | `RankSet` | `[rank_opt]` | Set the issue's rank key, or clear it with `null` |
| 16 | `ScoreSet` | `[score_opt]` | Set the issue's score (a finite `f64`), or clear it with `null` |

Both payloads use the same canonical CBOR hashing as the other events (see [Data Model](data-model.md)). Scores are encoded as CBOR floats in preferred (shortest exact) form, `-0.0` is written as `0.0`, and `NaN`/infinity are rejected.

## Projection and merge semantics

`rank` and `score` are last-writer-wins registers, exactly like `title`, `body` and `state`:

- Each has its own version `(ts_unix_ms, actor, event_id)`. A `RankSet` or `ScoreSet` event is applied only if its version is newer than the stored one.
- When two actors set the rank (or score) of the same issue concurrently, the later timestamp wins, then the higher actor ID, then the higher event ID. Every replica picks the same winner regardless of the order it sees the events in.
- Clearing is just a write of `null` and takes part in the same rule.

Rank and score are independent: a concurrent rank change and score change on the same issue both survive.

### Concurrency

Because each move writes only the moved issue's key, concurrent moves of different issues merge without loss: each issue ends up where its own last move put it. Two edge cases are worth knowing:

- Two actors inserting different issues into the same gap at the same time may generate the same key. Ties are broken by `issue_id`, so the order is still deterministic, and a later insert between the tied issues rebalances their keys apart.
- A rebalance rewrites a few neighbours' keys. A concurrent insert that used the neighbours' old keys still lands between keys that are in the same relative order, but may end up a slot or two away from where it was aimed.

## Backlog order

`grite issue list --sort rank` sorts:

1. Ranked issues by `(rank, issue_id)`.
2. Then unranked issues by `(created_ts, issue_id)`, the same order as the default listing.

Closed issues keep their rank. Filters (`--state`, `--label`) apply before sorting.

## Commands

```bash
grite issue rank <id> --top
grite issue rank <id> --bottom
grite issue rank <id> --before <other>
grite issue rank <id> --after <other>
grite issue rank <id> --clear
grite issue rank --order <id1>,<id2>,<id3>
grite issue score <id> <value>
grite issue score <id> --clear
```

- A move that would not change the order (for example `--top` on the issue that is already first) writes no event.
- `--before`/`--after` an unranked issue first appends that issue to the bottom of the ranked list (one extra `RankSet`), then places the moved issue next to it.
- `--order` applies the given order (highest priority first) to that set of issues only. Issues not in the list keep their positions. The planner keeps the largest subset of already-ranked issues that is already in the requested relative order (a longest increasing subsequence) and moves the rest, so the number of events is minimal. Each moved run is placed right after the previous kept issue, or right before the first kept issue for a leading run. Issues in the list that have no rank always receive one. If no issue can stay in place, the whole set goes to the bottom of the ranked list.
- All events from one command are appended to the WAL in a single commit.
- The commands run in the shared executor (`libgrite_cli::exec`), so they behave identically with and without the daemon: same JSON, errors and exit codes, `--lock` and lock-policy checks, and signed events. `RankSet`/`ScoreSet` events are merged by `grite sync` like any other event (see [Git WAL](git-wal.md)).

JSON output is described in [CLI JSON Output](cli-json.md).

## Backward compatibility

- Logs without `RankSet`/`ScoreSet` events project exactly as before: every issue is unranked and unscored, and `--sort rank` falls back to creation order.
- Projections already stored in the local database without `rank`/`score` fields load with both unset. No rebuild is needed.
- Older grite releases do not know kind tags 15 and 16 and refuse to decode WAL chunks that contain them. Upgrade every client that syncs a repository before anyone ranks or scores issues in it.
