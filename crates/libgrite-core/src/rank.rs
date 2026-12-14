//! Backlog ordering: fractional rank keys and move planning.
//!
//! An issue's position in the backlog is a *rank key*: a short string of
//! base-62 digits (`0-9A-Za-z`, in ASCII order) read as a fraction in the open
//! interval `(0, 1)`. Keys compare with plain byte-wise string comparison, so
//! any tool can sort by them without knowing the scheme.
//!
//! A key never ends in `0`, so between any two distinct keys there is always
//! another key. Moving one issue therefore writes exactly one new key and never
//! touches the others. Keys grow when many issues are inserted at the same
//! spot; once a new key would exceed [`MAX_KEY_LEN`], the planner re-spreads a
//! small window of neighbours (keeping their relative order) so key length
//! stays bounded.
//!
//! See `docs/ranking.md` for the design and merge semantics.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::error::GriteError;
use crate::types::ids::{id_to_hex, IssueId};
use crate::types::issue::IssueSummary;

/// Digits of the rank alphabet, in ascending (ASCII) order.
pub const DIGITS: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

const BASE_I: i128 = 62;

/// A newly generated key longer than this triggers a rebalance of neighbours.
pub const MAX_KEY_LEN: usize = 10;

/// A rebalance window is only accepted if its new keys are at most this long.
pub const REBALANCE_KEY_LEN: usize = 6;

/// Upper bound on keys generated for a single gap (keeps arithmetic in i128).
const MAX_KEYS_PER_GAP: usize = 1 << 32;

fn digit_value(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'A'..=b'Z' => Some(c - b'A' + 10),
        b'a'..=b'z' => Some(c - b'a' + 36),
        _ => None,
    }
}

/// Whether `key` is a well-formed rank key: non-empty, only base-62 digits,
/// and not ending in `0`.
///
/// Projections accept any string from the log (merging must never fail), but
/// the planner only generates keys between well-formed neighbours.
pub fn is_valid_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    !bytes.is_empty()
        && bytes.iter().all(|&c| digit_value(c).is_some())
        && *bytes.last().unwrap_or(&b'0') != b'0'
}

fn to_digits(key: &str) -> Vec<u8> {
    key.bytes().filter_map(digit_value).collect()
}

fn check_bounds(lo: Option<&str>, hi: Option<&str>) -> Result<(), GriteError> {
    for k in [lo, hi].into_iter().flatten() {
        if !is_valid_key(k) {
            return Err(GriteError::InvalidArgs(format!(
                "invalid rank key: {:?}",
                k
            )));
        }
    }
    if let (Some(a), Some(b)) = (lo, hi) {
        if a >= b {
            return Err(GriteError::InvalidArgs(format!(
                "rank bounds out of order: {:?} >= {:?}",
                a, b
            )));
        }
    }
    Ok(())
}

/// Generate one key strictly between `lo` and `hi`.
///
/// `None` means the open end: `key_between(None, None)` is the first key ever
/// handed out, `key_between(None, Some(first))` goes before the first issue and
/// `key_between(Some(last), None)` goes after the last one. The result is the
/// shortest key available in the gap.
pub fn key_between(lo: Option<&str>, hi: Option<&str>) -> Result<String, GriteError> {
    let mut keys = keys_between(lo, hi, 1)?;
    Ok(keys.remove(0))
}

/// Generate `n` increasing keys strictly between `lo` and `hi`, evenly spread
/// and as short as the gap allows.
pub fn keys_between(
    lo: Option<&str>,
    hi: Option<&str>,
    n: usize,
) -> Result<Vec<String>, GriteError> {
    check_bounds(lo, hi)?;
    if n == 0 {
        return Ok(Vec::new());
    }

    if n > MAX_KEYS_PER_GAP {
        return Err(GriteError::InvalidArgs(format!(
            "cannot place more than {} issues in one gap",
            MAX_KEYS_PER_GAP
        )));
    }

    let lo_d = lo.map(to_digits).unwrap_or_default();
    let hi_d = hi.map(to_digits);
    let digit = |d: &[u8], i: usize| i128::from(d.get(i).copied().unwrap_or(0));

    // At length `len`, the keys strictly between the bounds are the integers
    // in (A, B) scaled by 62^-len, where A = floor(lo * 62^len) and
    // B = ceil(hi * 62^len) (62^len for the open end). A can be huge for long
    // keys, but only the gap B - A matters, and it follows the recurrence
    // gap(len) = 62 * gap(len - 1) + hi[len - 1] - lo[len - 1], with the ceil
    // adding 1 while `hi` has digits beyond `len`. We stop at the first
    // length whose gap holds `n` keys, so the gap never exceeds 62n + 62.
    let n_i = n as i128;
    let mut floor_gap: i128 = if hi_d.is_none() { 1 } else { 0 };
    let max_len = lo_d.len().max(hi_d.as_ref().map_or(0, Vec::len)) + 8;
    for len in 1..=max_len {
        let hi_digit = hi_d.as_deref().map_or(0, |h| digit(h, len - 1));
        floor_gap = BASE_I * floor_gap + hi_digit - digit(&lo_d, len - 1);
        let ceil = hi_d.as_ref().map_or(0, |h| i128::from(h.len() > len));
        let span = floor_gap + ceil;
        if span <= n_i {
            continue;
        }
        let keys = (1..=n_i)
            .map(|j| {
                // v = A + j * span / (n + 1), added digit-wise to lo's prefix
                let mut digits: Vec<u8> = (0..len).map(|i| digit(&lo_d, i) as u8).collect();
                let mut carry = j * span / (n_i + 1);
                for d in digits.iter_mut().rev() {
                    if carry == 0 {
                        break;
                    }
                    let sum = i128::from(*d) + carry;
                    *d = (sum % BASE_I) as u8;
                    carry = sum / BASE_I;
                }
                while digits.last() == Some(&0) {
                    digits.pop();
                }
                digits.iter().map(|&d| DIGITS[d as usize] as char).collect()
            })
            .collect();
        return Ok(keys);
    }
    // Unreachable for well-formed, ordered bounds: past the longer bound the
    // gap grows by a factor of 62 per digit.
    Err(GriteError::Internal(format!(
        "no room for {} rank keys between {:?} and {:?}",
        n, lo, hi
    )))
}

/// One issue as seen by the planner.
#[derive(Debug, Clone)]
pub struct RankEntry {
    pub issue_id: IssueId,
    pub rank: Option<String>,
    pub created_ts: u64,
}

/// Where to move a single issue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RankTarget {
    Top,
    Bottom,
    Before(IssueId),
    After(IssueId),
}

/// A rank key to write for one issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RankAssignment {
    pub issue_id: IssueId,
    pub rank: String,
}

/// The `RankSet` events needed to carry out a move.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RankPlan {
    /// Issues whose position changes, in final backlog order.
    pub moved: Vec<RankAssignment>,
    /// Neighbours that got a new key to make room. Their relative order,
    /// and their order relative to everything else, is unchanged.
    pub rebalanced: Vec<RankAssignment>,
}

impl RankPlan {
    /// All assignments, moved first.
    pub fn assignments(&self) -> impl Iterator<Item = &RankAssignment> {
        self.moved.iter().chain(self.rebalanced.iter())
    }

    pub fn is_empty(&self) -> bool {
        self.moved.is_empty() && self.rebalanced.is_empty()
    }
}

/// Backlog order: ranked issues by `(rank, issue_id)`, then unranked issues by
/// `(created_ts, issue_id)`.
pub fn backlog_cmp(a: (Option<&str>, u64, &IssueId), b: (Option<&str>, u64, &IssueId)) -> Ordering {
    match (a.0, b.0) {
        (Some(ra), Some(rb)) => ra.cmp(rb).then_with(|| a.2.cmp(b.2)),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => a.1.cmp(&b.1).then_with(|| a.2.cmp(b.2)),
    }
}

/// Sort issue summaries into backlog order (see [`backlog_cmp`]).
pub fn sort_by_rank(issues: &mut [IssueSummary]) {
    issues.sort_by(|a, b| {
        backlog_cmp(
            (a.rank.as_deref(), a.created_ts, &a.issue_id),
            (b.rank.as_deref(), b.created_ts, &b.issue_id),
        )
    });
}

/// Ranked issues in backlog order, as `(issue_id, rank)`.
struct Board {
    items: Vec<(IssueId, String)>,
    changes: BTreeMap<IssueId, String>,
}

impl Board {
    fn new(entries: &[RankEntry], exclude: &HashSet<IssueId>) -> Self {
        let mut items: Vec<(IssueId, String)> = entries
            .iter()
            .filter(|e| !exclude.contains(&e.issue_id))
            .filter_map(|e| e.rank.clone().map(|r| (e.issue_id, r)))
            .collect();
        items.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        Self {
            items,
            changes: BTreeMap::new(),
        }
    }

    fn position(&self, id: &IssueId) -> Option<usize> {
        self.items.iter().position(|(i, _)| i == id)
    }

    fn gap_ok(&self, l: usize, r: usize) -> bool {
        let lo = l.checked_sub(1).map(|i| self.items[i].1.as_str());
        let hi = self.items.get(r).map(|(_, k)| k.as_str());
        check_bounds(lo, hi).is_ok()
    }

    /// Insert `ids` (in order) at index `idx`, re-keying a window of
    /// neighbours if the gap is too tight, malformed or tied.
    fn place(&mut self, idx: usize, ids: &[IssueId]) -> Result<(), GriteError> {
        if ids.is_empty() {
            return Ok(());
        }
        let len = self.items.len();
        let (mut l, mut r) = (idx, idx);
        loop {
            let full = l == 0 && r == len;
            if self.gap_ok(l, r) {
                let lo = l.checked_sub(1).map(|i| self.items[i].1.as_str());
                let hi = self.items.get(r).map(|(_, k)| k.as_str());
                let keys = keys_between(lo, hi, (r - l) + ids.len())?;
                let longest = keys.iter().map(String::len).max().unwrap_or(0);
                let limit = if l == r {
                    MAX_KEY_LEN
                } else {
                    REBALANCE_KEY_LEN
                };
                if longest <= limit || full {
                    let order: Vec<IssueId> = self.items[l..idx]
                        .iter()
                        .map(|(i, _)| *i)
                        .chain(ids.iter().copied())
                        .chain(self.items[idx..r].iter().map(|(i, _)| *i))
                        .collect();
                    let new_items: Vec<(IssueId, String)> = order.into_iter().zip(keys).collect();
                    for (id, key) in &new_items {
                        let unchanged = self.items[l..r].iter().any(|(i, k)| i == id && k == key);
                        if !unchanged {
                            self.changes.insert(*id, key.clone());
                        }
                    }
                    self.items.splice(l..r, new_items);
                    return Ok(());
                }
            }
            let grow = (r - l).max(1);
            l = l.saturating_sub(grow);
            r = (r + grow).min(len);
        }
    }

    fn into_plan(self, moved_order: &[IssueId]) -> RankPlan {
        let mut changes = self.changes;
        let moved = moved_order
            .iter()
            .filter_map(|id| {
                changes.remove(id).map(|rank| RankAssignment {
                    issue_id: *id,
                    rank,
                })
            })
            .collect();
        let rank_of: HashMap<IssueId, usize> = self
            .items
            .iter()
            .enumerate()
            .map(|(i, (id, _))| (*id, i))
            .collect();
        let mut rebalanced: Vec<RankAssignment> = changes
            .into_iter()
            .map(|(issue_id, rank)| RankAssignment { issue_id, rank })
            .collect();
        rebalanced.sort_by_key(|a| rank_of.get(&a.issue_id).copied().unwrap_or(usize::MAX));
        RankPlan { moved, rebalanced }
    }
}

fn find_entry<'a>(entries: &'a [RankEntry], id: &IssueId) -> Result<&'a RankEntry, GriteError> {
    entries
        .iter()
        .find(|e| &e.issue_id == id)
        .ok_or_else(|| GriteError::NotFound(format!("Issue {} not found", id_to_hex(id))))
}

/// Plan moving one issue to the top, bottom, or next to another issue.
///
/// Only `issue` gets a new key, unless the gap is exhausted (then a few
/// neighbours are re-spread, see [`RankPlan::rebalanced`]) or the target issue
/// has no rank yet (then it is first appended to the bottom of the ranked list
/// and reported in [`RankPlan::moved`]). If `issue` is already in the requested
/// position the plan is empty.
pub fn plan_move(
    entries: &[RankEntry],
    issue: IssueId,
    target: RankTarget,
) -> Result<RankPlan, GriteError> {
    let me = find_entry(entries, &issue)?;
    let ranked = Board::new(entries, &HashSet::new());
    let my_pos = me.rank.as_ref().and_then(|_| ranked.position(&issue));
    let neighbour = |offset: isize| {
        my_pos
            .and_then(|p| p.checked_add_signed(offset))
            .and_then(|p| ranked.items.get(p))
            .map(|(id, _)| *id)
    };

    let noop = match target {
        RankTarget::Top => my_pos == Some(0),
        RankTarget::Bottom => my_pos.is_some() && my_pos == ranked.items.len().checked_sub(1),
        RankTarget::Before(t) | RankTarget::After(t) if t == issue => {
            return Err(GriteError::InvalidArgs(
                "cannot rank an issue relative to itself".to_string(),
            ))
        }
        RankTarget::Before(t) => neighbour(1) == Some(t),
        RankTarget::After(t) => neighbour(-1) == Some(t),
    };
    if noop {
        return Ok(RankPlan::default());
    }

    let mut board = Board::new(entries, &HashSet::from([issue]));
    let mut moved_order = Vec::new();
    let idx = match target {
        RankTarget::Top => 0,
        RankTarget::Bottom => board.items.len(),
        RankTarget::Before(t) | RankTarget::After(t) => {
            if find_entry(entries, &t)?.rank.is_none() {
                board.place(board.items.len(), &[t])?;
                moved_order.push(t);
            }
            let p = board.position(&t).expect("target is ranked");
            if matches!(target, RankTarget::After(_)) {
                p + 1
            } else {
                p
            }
        }
    };
    board.place(idx, &[issue])?;
    moved_order.push(issue);
    moved_order.sort_by_key(|id| board.position(id));
    Ok(board.into_plan(&moved_order))
}

/// Plan applying `order` (highest priority first) to a set of issues.
///
/// Only issues in `order` move, and only relative to each other: the planner
/// keeps the longest run of already-ranked issues that is already in the
/// requested relative order (a longest increasing subsequence) and gives new
/// keys to the rest, so the number of `RankSet` events is minimal. Issues in
/// `order` that have no rank are always given one. If none of them can stay,
/// the whole set is placed at the bottom of the ranked list.
pub fn plan_order(entries: &[RankEntry], order: &[IssueId]) -> Result<RankPlan, GriteError> {
    if order.is_empty() {
        return Err(GriteError::InvalidArgs(
            "--order needs at least one issue".to_string(),
        ));
    }
    let mut seen = HashSet::new();
    for id in order {
        find_entry(entries, id)?;
        if !seen.insert(*id) {
            return Err(GriteError::InvalidArgs(format!(
                "issue {} appears twice in --order",
                id_to_hex(id)
            )));
        }
    }

    let ranked = Board::new(entries, &HashSet::new());
    let positions: Vec<Option<usize>> = order.iter().map(|id| ranked.position(id)).collect();
    let anchors: HashSet<IssueId> = longest_increasing(&positions)
        .into_iter()
        .map(|j| order[j])
        .collect();
    let movers: HashSet<IssueId> = order
        .iter()
        .filter(|id| !anchors.contains(*id))
        .copied()
        .collect();

    let mut board = Board::new(entries, &movers);
    let mut last_anchor: Option<IssueId> = None;
    let mut run: Vec<IssueId> = Vec::new();
    for id in order {
        if !anchors.contains(id) {
            run.push(*id);
            continue;
        }
        if !run.is_empty() {
            let idx = match last_anchor {
                Some(prev) => board.position(&prev).expect("anchor on board") + 1,
                None => board.position(id).expect("anchor on board"),
            };
            board.place(idx, &run)?;
            run.clear();
        }
        last_anchor = Some(*id);
    }
    if !run.is_empty() {
        let idx = match last_anchor {
            Some(prev) => board.position(&prev).expect("anchor on board") + 1,
            None => board.items.len(),
        };
        board.place(idx, &run)?;
    }

    let moved_order: Vec<IssueId> = order
        .iter()
        .filter(|id| movers.contains(*id))
        .copied()
        .collect();
    Ok(board.into_plan(&moved_order))
}

/// A rank request with issue IDs already resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RankRequest {
    /// Move one issue (see [`plan_move`])
    Move { issue: IssueId, target: RankTarget },
    /// Remove one issue's rank
    Clear { issue: IssueId },
    /// Apply an order to a set of issues (see [`plan_order`])
    Order(Vec<IssueId>),
}

impl RankRequest {
    /// Build a single-issue request from a position name as used by the CLI
    /// and IPC: `top`, `bottom`, `before`, `after` or `clear`.
    pub fn from_position(
        issue: IssueId,
        position: &str,
        target: Option<IssueId>,
    ) -> Result<Self, GriteError> {
        let need_target = || {
            target.ok_or_else(|| {
                GriteError::InvalidArgs(format!("rank position '{}' needs a target", position))
            })
        };
        let target = match position {
            "top" => RankTarget::Top,
            "bottom" => RankTarget::Bottom,
            "before" => RankTarget::Before(need_target()?),
            "after" => RankTarget::After(need_target()?),
            "clear" => return Ok(RankRequest::Clear { issue }),
            other => {
                return Err(GriteError::InvalidArgs(format!(
                    "invalid rank position '{}': expected top, bottom, before, after or clear",
                    other
                )))
            }
        };
        Ok(RankRequest::Move { issue, target })
    }
}

/// One `RankSet` event to write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RankChange {
    pub issue_id: IssueId,
    /// New key, or `None` to clear
    pub rank: Option<String>,
    /// True for neighbours re-keyed to make room (their order is unchanged)
    pub rebalanced: bool,
}

/// Plan the `RankSet` events for a request. An empty result means the
/// request would not change anything.
pub fn plan_request(
    entries: &[RankEntry],
    request: &RankRequest,
) -> Result<Vec<RankChange>, GriteError> {
    let plan = match request {
        RankRequest::Move { issue, target } => plan_move(entries, *issue, *target)?,
        RankRequest::Order(order) => plan_order(entries, order)?,
        RankRequest::Clear { issue } => {
            let ranked = find_entry(entries, issue)?.rank.is_some();
            return Ok(if ranked {
                vec![RankChange {
                    issue_id: *issue,
                    rank: None,
                    rebalanced: false,
                }]
            } else {
                Vec::new()
            });
        }
    };
    let changes = plan
        .moved
        .into_iter()
        .map(|a| (a, false))
        .chain(plan.rebalanced.into_iter().map(|a| (a, true)))
        .map(|(a, rebalanced)| RankChange {
            issue_id: a.issue_id,
            rank: Some(a.rank),
            rebalanced,
        })
        .collect();
    Ok(changes)
}

/// Validate a score for a `ScoreSet` event: it must be finite. `-0.0` is
/// normalized to `0.0`.
pub fn validate_score(score: f64) -> Result<f64, GriteError> {
    if !score.is_finite() {
        return Err(GriteError::InvalidArgs(format!(
            "score must be a finite number, got {}",
            score
        )));
    }
    Ok(if score == 0.0 { 0.0 } else { score })
}

/// An issue and its rank, as reported in command output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RankOutputEntry {
    pub issue_id: String,
    pub rank: Option<String>,
}

/// JSON output of `grite issue rank` (see `docs/cli-json.md`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RankOutput {
    /// Issues whose position changed, in final backlog order
    pub moved: Vec<RankOutputEntry>,
    /// Neighbours re-keyed to make room; their order did not change
    pub rebalanced: Vec<RankOutputEntry>,
    /// One `RankSet` event per entry
    pub event_ids: Vec<String>,
    /// WAL commit holding the events, if any were written
    pub wal_head: Option<String>,
}

impl RankOutput {
    pub fn new(changes: &[RankChange], event_ids: Vec<String>, wal_head: Option<String>) -> Self {
        let entry = |c: &RankChange| RankOutputEntry {
            issue_id: id_to_hex(&c.issue_id),
            rank: c.rank.clone(),
        };
        Self {
            moved: changes
                .iter()
                .filter(|c| !c.rebalanced)
                .map(entry)
                .collect(),
            rebalanced: changes.iter().filter(|c| c.rebalanced).map(entry).collect(),
            event_ids,
            wal_head,
        }
    }
}

/// JSON output of `grite issue score`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScoreOutput {
    pub issue_id: String,
    pub event_id: String,
    pub score: Option<f64>,
    pub wal_head: Option<String>,
}

/// Indices of a longest strictly increasing subsequence of the `Some` values.
fn longest_increasing(values: &[Option<usize>]) -> Vec<usize> {
    // Patience sorting: tails[k] = index of the smallest tail of an
    // increasing run of length k + 1.
    let mut tails: Vec<usize> = Vec::new();
    let mut prev: Vec<Option<usize>> = vec![None; values.len()];
    for (i, v) in values.iter().enumerate() {
        let Some(v) = *v else { continue };
        let k = tails.partition_point(|&t| values[t].expect("tail has value") < v);
        if k > 0 {
            prev[i] = Some(tails[k - 1]);
        }
        if k == tails.len() {
            tails.push(i);
        } else {
            tails[k] = i;
        }
    }
    let mut out = Vec::new();
    let mut cur = tails.last().copied();
    while let Some(i) = cur {
        out.push(i);
        cur = prev[i];
    }
    out.reverse();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    fn kb(lo: Option<&str>, hi: Option<&str>) -> String {
        let k = key_between(lo, hi).unwrap();
        assert!(is_valid_key(&k), "generated invalid key {:?}", k);
        if let Some(lo) = lo {
            assert!(lo < k.as_str(), "{:?} !< {:?}", lo, k);
        }
        if let Some(hi) = hi {
            assert!(k.as_str() < hi, "{:?} !< {:?}", k, hi);
        }
        k
    }

    fn id(n: u8) -> IssueId {
        [n; 16]
    }

    fn entry(n: u8, rank: Option<&str>) -> RankEntry {
        RankEntry {
            issue_id: id(n),
            rank: rank.map(str::to_string),
            created_ts: 1000 + u64::from(n),
        }
    }

    /// Apply a plan the way the projection would
    fn apply(entries: &mut [RankEntry], plan: &RankPlan) {
        for a in plan.assignments() {
            let e = entries
                .iter_mut()
                .find(|e| e.issue_id == a.issue_id)
                .unwrap();
            e.rank = Some(a.rank.clone());
        }
    }

    /// Issue ids in backlog order
    fn order_of(entries: &[RankEntry]) -> Vec<IssueId> {
        let mut v: Vec<&RankEntry> = entries.iter().collect();
        v.sort_by(|a, b| {
            backlog_cmp(
                (a.rank.as_deref(), a.created_ts, &a.issue_id),
                (b.rank.as_deref(), b.created_ts, &b.issue_id),
            )
        });
        v.into_iter().map(|e| e.issue_id).collect()
    }

    fn ids(ns: &[u8]) -> Vec<IssueId> {
        ns.iter().map(|&n| id(n)).collect()
    }

    /// Five issues ranked 1..=5 in order
    fn ranked_five() -> Vec<RankEntry> {
        let keys = keys_between(None, None, 5).unwrap();
        (1..=5).zip(keys).map(|(n, k)| entry(n, Some(&k))).collect()
    }

    // --- key generation ---

    #[test]
    fn test_first_key_is_midpoint() {
        assert_eq!(kb(None, None), "V");
    }

    #[test]
    fn test_before_first_and_after_last() {
        assert_eq!(kb(None, Some("V")), "F");
        assert_eq!(kb(Some("V"), None), "k");
        assert_eq!(kb(None, Some("1")), "0V");
        assert_eq!(kb(Some("z"), None), "zV");
    }

    #[test]
    fn test_between_adjacent_and_prefix_keys() {
        assert_eq!(kb(Some("V"), Some("W")), "VV");
        assert_eq!(kb(Some("V"), Some("k")), "c");
        let k = kb(Some("V"), Some("V1"));
        assert_eq!(k, "V0V");
        kb(Some("Vzzz"), Some("W"));
        kb(Some("0001"), Some("0002"));
        kb(None, Some("0001"));
    }

    #[test]
    fn test_between_long_bounds() {
        // Bounds written by other tools (or by many end-appends) can be long;
        // generation must not depend on fixed-width arithmetic.
        let zs = "z".repeat(40);
        assert_eq!(kb(Some(&zs), None), format!("{}V", zs));
        let lo = format!("V{}", "z".repeat(40));
        kb(Some(&lo), Some("W"));
        let hi = format!("W{}1", "0".repeat(40));
        let keys = keys_between(Some(&lo), Some(&hi), 3).unwrap();
        assert!(keys.windows(2).all(|w| w[0] < w[1]));
        assert!(lo < keys[0] && keys[2] < hi);
    }

    #[test]
    fn test_invalid_bounds_rejected() {
        assert!(key_between(Some("V"), Some("V")).is_err());
        assert!(key_between(Some("k"), Some("V")).is_err());
        assert!(key_between(Some("V0"), None).is_err());
        assert!(key_between(Some(""), None).is_err());
        assert!(key_between(None, Some("a-b")).is_err());
    }

    #[test]
    fn test_key_validity() {
        assert!(is_valid_key("V"));
        assert!(is_valid_key("0V"));
        assert!(is_valid_key("zzz"));
        assert!(!is_valid_key(""));
        assert!(!is_valid_key("V0"));
        assert!(!is_valid_key("0"));
        assert!(!is_valid_key("a b"));
    }

    #[test]
    fn test_repeated_before_first_stays_ordered() {
        let mut first = kb(None, None);
        for _ in 0..300 {
            let k = kb(None, Some(&first));
            first = k;
        }
        // Pure midpoint keys grow about one digit per log2(62) inserts
        assert!(first.len() <= 300 / 5 + 2, "len {}", first.len());
    }

    #[test]
    fn test_repeated_after_last_stays_ordered() {
        let mut last = kb(None, None);
        for _ in 0..300 {
            last = kb(Some(&last), None);
        }
        assert!(last.len() <= 300 / 5 + 2, "len {}", last.len());
    }

    #[test]
    fn test_keys_between_spreads_evenly_and_short() {
        let keys = keys_between(None, None, 1000).unwrap();
        assert_eq!(keys.len(), 1000);
        assert!(keys.windows(2).all(|w| w[0] < w[1]));
        assert!(keys.iter().all(|k| is_valid_key(k) && k.len() <= 2));

        let keys = keys_between(Some("V"), Some("W"), 100).unwrap();
        assert!(keys.windows(2).all(|w| w[0] < w[1]));
        assert!(keys.iter().all(|k| "V" < k.as_str() && k.as_str() < "W"));
        assert!(keys.iter().all(|k| k.len() <= 3));
    }

    #[test]
    fn test_random_bounds_always_have_a_key_between() {
        let mut rng = StdRng::seed_from_u64(7);
        let random_key = |rng: &mut StdRng| -> String {
            let len = rng.gen_range(1..8);
            let mut k: Vec<u8> = (0..len).map(|_| DIGITS[rng.gen_range(0..62)]).collect();
            *k.last_mut().unwrap() = DIGITS[rng.gen_range(1..62)];
            String::from_utf8(k).unwrap()
        };
        for _ in 0..2000 {
            let a = random_key(&mut rng);
            let b = random_key(&mut rng);
            if a == b {
                continue;
            }
            let (lo, hi) = if a < b { (a, b) } else { (b, a) };
            kb(Some(&lo), Some(&hi));
            let n = rng.gen_range(1..50);
            let keys = keys_between(Some(&lo), Some(&hi), n).unwrap();
            assert_eq!(keys.len(), n);
            assert!(keys.iter().all(|k| is_valid_key(k)));
            assert!(lo < keys[0] && keys[n - 1] < hi);
            assert!(keys.windows(2).all(|w| w[0] < w[1]));
        }
    }

    // --- single moves ---

    #[test]
    fn test_move_writes_one_key() {
        let mut entries = ranked_five();
        let before = entries.clone();

        let plan = plan_move(&entries, id(5), RankTarget::Before(id(2))).unwrap();
        assert_eq!(plan.moved.len(), 1);
        assert!(plan.rebalanced.is_empty());
        apply(&mut entries, &plan);
        assert_eq!(order_of(&entries), ids(&[1, 5, 2, 3, 4]));
        // nobody else changed
        for (a, b) in entries
            .iter()
            .zip(before.iter())
            .filter(|(a, _)| a.issue_id != id(5))
        {
            assert_eq!(a.rank, b.rank);
        }

        let plan = plan_move(&entries, id(1), RankTarget::After(id(3))).unwrap();
        apply(&mut entries, &plan);
        assert_eq!(order_of(&entries), ids(&[5, 2, 3, 1, 4]));

        let plan = plan_move(&entries, id(4), RankTarget::Top).unwrap();
        apply(&mut entries, &plan);
        assert_eq!(order_of(&entries), ids(&[4, 5, 2, 3, 1]));

        let plan = plan_move(&entries, id(4), RankTarget::Bottom).unwrap();
        apply(&mut entries, &plan);
        assert_eq!(order_of(&entries), ids(&[5, 2, 3, 1, 4]));
    }

    #[test]
    fn test_move_noops_write_nothing() {
        let entries = ranked_five();
        for (issue, target) in [
            (1, RankTarget::Top),
            (5, RankTarget::Bottom),
            (2, RankTarget::Before(id(3))),
            (3, RankTarget::After(id(2))),
        ] {
            let plan = plan_move(&entries, id(issue), target).unwrap();
            assert!(plan.is_empty(), "{} {:?}", issue, target);
        }
    }

    #[test]
    fn test_move_relative_to_self_is_an_error() {
        let entries = ranked_five();
        assert!(plan_move(&entries, id(1), RankTarget::Before(id(1))).is_err());
        assert!(plan_move(&entries, id(9), RankTarget::Top).is_err());
    }

    #[test]
    fn test_unranked_issue_moves_into_ranked_list() {
        let mut entries = ranked_five();
        entries.push(entry(6, None));
        let plan = plan_move(&entries, id(6), RankTarget::After(id(1))).unwrap();
        apply(&mut entries, &plan);
        assert_eq!(order_of(&entries), ids(&[1, 6, 2, 3, 4, 5]));

        // An unranked issue at the very end is not "already at the bottom"
        entries.push(entry(7, None));
        let plan = plan_move(&entries, id(7), RankTarget::Bottom).unwrap();
        assert_eq!(plan.moved.len(), 1);
    }

    #[test]
    fn test_move_relative_to_unranked_target_ranks_target_first() {
        let mut entries = ranked_five();
        entries.push(entry(6, None));
        entries.push(entry(7, None));
        let plan = plan_move(&entries, id(1), RankTarget::Before(id(7))).unwrap();
        let moved: Vec<IssueId> = plan.moved.iter().map(|a| a.issue_id).collect();
        assert_eq!(moved, ids(&[1, 7]));
        apply(&mut entries, &plan);
        assert_eq!(order_of(&entries), ids(&[2, 3, 4, 5, 1, 7, 6]));
    }

    #[test]
    fn test_unranked_issues_sort_after_ranked_by_creation() {
        let entries = vec![
            entry(3, None),
            entry(1, None),
            entry(9, Some("k")),
            entry(2, Some("F")),
        ];
        assert_eq!(order_of(&entries), ids(&[2, 9, 1, 3]));
    }

    #[test]
    fn test_many_inserts_at_same_spot_keep_keys_bounded() {
        // Always insert right after issue 1, so every insert lands in the
        // same, ever-shrinking gap.
        let mut entries = ranked_five();
        let mut events = 0;
        let mut expected = ids(&[1, 2, 3, 4, 5]);
        for n in 10..=250u8 {
            entries.push(entry(n, None));
            let plan = plan_move(&entries, id(n), RankTarget::After(id(1))).unwrap();
            events += plan.moved.len() + plan.rebalanced.len();
            apply(&mut entries, &plan);
            expected.insert(1, id(n));
            assert_eq!(order_of(&entries), expected);
            let longest = entries
                .iter()
                .filter_map(|e| e.rank.as_ref())
                .map(String::len)
                .max();
            assert!(longest.unwrap() <= MAX_KEY_LEN, "key too long after {}", n);
        }
        // Rebalancing is occasional: on average a handful of events per insert
        assert!(events < 241 * 4, "{} events", events);
    }

    #[test]
    fn test_many_inserts_at_top_keep_keys_bounded() {
        let mut entries = vec![entry(1, Some("V"))];
        let mut expected = ids(&[1]);
        for n in 2..=250u8 {
            entries.push(entry(n, None));
            let plan = plan_move(&entries, id(n), RankTarget::Top).unwrap();
            apply(&mut entries, &plan);
            expected.insert(0, id(n));
            assert_eq!(order_of(&entries), expected);
        }
        let longest = entries
            .iter()
            .filter_map(|e| e.rank.as_ref())
            .map(String::len)
            .max();
        assert!(longest.unwrap() <= MAX_KEY_LEN);
    }

    #[test]
    fn test_tied_keys_are_rebalanced_apart() {
        // Two actors inserted into the same gap concurrently and got the same key
        let mut entries = vec![
            entry(1, Some("F")),
            entry(2, Some("V")),
            entry(3, Some("V")),
            entry(4, Some("k")),
            entry(5, None),
        ];
        assert_eq!(order_of(&entries), ids(&[1, 2, 3, 4, 5]));
        let plan = plan_move(&entries, id(5), RankTarget::After(id(2))).unwrap();
        assert!(!plan.rebalanced.is_empty());
        apply(&mut entries, &plan);
        assert_eq!(order_of(&entries), ids(&[1, 2, 5, 3, 4]));
        let mut keys: Vec<&String> = entries.iter().filter_map(|e| e.rank.as_ref()).collect();
        keys.dedup();
        assert_eq!(keys.len(), 5, "all keys distinct");
    }

    #[test]
    fn test_malformed_neighbour_keys_are_rebalanced() {
        let mut entries = vec![
            entry(1, Some("F")),
            entry(2, Some("V0")), // trailing zero, written by another tool
            entry(3, Some("k")),
            entry(4, None),
        ];
        let plan = plan_move(&entries, id(4), RankTarget::After(id(2))).unwrap();
        apply(&mut entries, &plan);
        assert_eq!(order_of(&entries), ids(&[1, 2, 4, 3]));
        assert!(entries
            .iter()
            .all(|e| e.rank.as_deref().is_some_and(is_valid_key)));
    }

    // --- applying an order ---

    #[test]
    fn test_order_ranks_a_fresh_backlog() {
        let mut entries: Vec<RankEntry> = (1..=6).map(|n| entry(n, None)).collect();
        let order = ids(&[4, 2, 6, 1, 5, 3]);
        let plan = plan_order(&entries, &order).unwrap();
        assert_eq!(plan.moved.len(), 6);
        let moved: Vec<IssueId> = plan.moved.iter().map(|a| a.issue_id).collect();
        assert_eq!(moved, order);
        apply(&mut entries, &plan);
        assert_eq!(order_of(&entries), order);
        assert!(entries.iter().all(|e| e.rank.as_ref().unwrap().len() == 1));
    }

    #[test]
    fn test_order_moves_minimal_number_of_issues() {
        let mut entries = ranked_five();
        // Already in order: nothing to do
        let plan = plan_order(&entries, &ids(&[1, 2, 3, 4, 5])).unwrap();
        assert!(plan.is_empty());

        // One issue out of place: one move
        let plan = plan_order(&entries, &ids(&[1, 4, 2, 3, 5])).unwrap();
        assert_eq!(plan.moved.len(), 1);
        assert_eq!(plan.moved[0].issue_id, id(4));
        apply(&mut entries, &plan);
        assert_eq!(order_of(&entries), ids(&[1, 4, 2, 3, 5]));

        // Full reversal: LIS is 1, so four moves
        let plan = plan_order(&entries, &ids(&[5, 3, 2, 4, 1])).unwrap();
        assert_eq!(plan.moved.len(), 4);
        apply(&mut entries, &plan);
        assert_eq!(order_of(&entries), ids(&[5, 3, 2, 4, 1]));
    }

    #[test]
    fn test_order_only_moves_issues_in_the_set() {
        let mut entries = ranked_five();
        entries.push(entry(6, None));
        let before = entries.clone();

        // Swap 2 and 4 relative to each other; 1, 3, 5 must not move
        let plan = plan_order(&entries, &ids(&[4, 2])).unwrap();
        assert_eq!(plan.moved.len(), 1);
        assert!(plan.rebalanced.is_empty());
        apply(&mut entries, &plan);
        let order = order_of(&entries);
        let pos = |n: u8| order.iter().position(|x| *x == id(n)).unwrap();
        assert!(pos(4) < pos(2));
        for n in [1, 3, 5, 6] {
            let a = entries.iter().find(|e| e.issue_id == id(n)).unwrap();
            let b = before.iter().find(|e| e.issue_id == id(n)).unwrap();
            assert_eq!(a.rank, b.rank, "issue {} changed", n);
        }
        // The others keep their relative order
        let others: Vec<IssueId> = order
            .iter()
            .copied()
            .filter(|x| ![id(2), id(4)].contains(x))
            .collect();
        assert_eq!(others, ids(&[1, 3, 5, 6]));
    }

    #[test]
    fn test_order_with_unranked_members() {
        let mut entries = ranked_five();
        entries.push(entry(6, None));
        entries.push(entry(7, None));
        // 7 goes first, 6 between 3 and 5
        let order = ids(&[7, 1, 3, 6, 5]);
        let plan = plan_order(&entries, &order).unwrap();
        let moved: Vec<IssueId> = plan.moved.iter().map(|a| a.issue_id).collect();
        assert_eq!(moved, ids(&[7, 6]));
        apply(&mut entries, &plan);
        let full = order_of(&entries);
        let filtered: Vec<IssueId> = full.iter().copied().filter(|x| order.contains(x)).collect();
        assert_eq!(filtered, order);
    }

    #[test]
    fn test_order_rejects_duplicates_and_unknown_issues() {
        let entries = ranked_five();
        assert!(plan_order(&entries, &ids(&[1, 2, 1])).is_err());
        assert!(plan_order(&entries, &ids(&[1, 42])).is_err());
        assert!(plan_order(&entries, &[]).is_err());
    }

    #[test]
    fn test_order_random_permutations() {
        let mut rng = StdRng::seed_from_u64(42);
        let mut entries: Vec<RankEntry> = (1..=40).map(|n| entry(n, None)).collect();
        for round in 0..50 {
            let mut subset: Vec<IssueId> = entries
                .iter()
                .map(|e| e.issue_id)
                .filter(|_| rng.gen_bool(0.5))
                .collect();
            if subset.is_empty() {
                continue;
            }
            // shuffle
            for i in (1..subset.len()).rev() {
                subset.swap(i, rng.gen_range(0..=i));
            }
            let before = order_of(&entries);
            let plan = plan_order(&entries, &subset).unwrap();
            apply(&mut entries, &plan);
            let after = order_of(&entries);
            let filtered: Vec<IssueId> = after
                .iter()
                .copied()
                .filter(|x| subset.contains(x))
                .collect();
            assert_eq!(filtered, subset, "round {}", round);
            let rest = |v: &[IssueId]| -> Vec<IssueId> {
                v.iter().copied().filter(|x| !subset.contains(x)).collect()
            };
            // Ranked outsiders keep their relative order
            let ranked_rest = |v: &[IssueId]| -> Vec<IssueId> {
                rest(v)
                    .into_iter()
                    .filter(|x| entries.iter().any(|e| e.issue_id == *x && e.rank.is_some()))
                    .collect()
            };
            assert_eq!(ranked_rest(&before), ranked_rest(&after), "round {}", round);
            assert!(entries
                .iter()
                .filter_map(|e| e.rank.as_ref())
                .all(|k| k.len() <= MAX_KEY_LEN));
        }
    }

    #[test]
    fn test_plan_request_clear_and_positions() {
        let entries = ranked_five();
        let clear = plan_request(&entries, &RankRequest::Clear { issue: id(2) }).unwrap();
        assert_eq!(
            clear,
            vec![RankChange {
                issue_id: id(2),
                rank: None,
                rebalanced: false
            }]
        );
        let mut with_unranked = entries.clone();
        with_unranked.push(entry(6, None));
        let noop = plan_request(&with_unranked, &RankRequest::Clear { issue: id(6) }).unwrap();
        assert!(noop.is_empty());

        assert!(RankRequest::from_position(id(1), "before", None).is_err());
        assert!(RankRequest::from_position(id(1), "sideways", None).is_err());
        assert_eq!(
            RankRequest::from_position(id(1), "after", Some(id(2))).unwrap(),
            RankRequest::Move {
                issue: id(1),
                target: RankTarget::After(id(2))
            }
        );
    }

    #[test]
    fn test_validate_score() {
        assert_eq!(validate_score(1.5).unwrap(), 1.5);
        assert!(validate_score(-0.0).unwrap().is_sign_positive());
        assert!(validate_score(f64::NAN).is_err());
        assert!(validate_score(f64::INFINITY).is_err());
    }

    #[test]
    fn test_longest_increasing() {
        let v = [Some(3), None, Some(1), Some(2), Some(5), Some(4)];
        let lis = longest_increasing(&v);
        assert_eq!(lis.len(), 3);
        let vals: Vec<usize> = lis.iter().map(|&i| v[i].unwrap()).collect();
        assert!(vals.windows(2).all(|w| w[0] < w[1]));
        assert!(longest_increasing(&[None, None]).is_empty());
    }
}
