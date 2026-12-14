//! Merge tests for concurrent rank and score changes from two actors.
//!
//! Each actor plans moves against its own replica, then the replicas exchange
//! events (in different orders). Both must converge to the same backlog.

use libgrite_core::hash::compute_event_id;
use libgrite_core::rank::{plan_move, plan_order, RankPlan, RankTarget};
use libgrite_core::store::{GriteStore, IssueFilter, IssueSort};
use libgrite_core::types::event::{Event, EventKind};
use libgrite_core::types::ids::IssueId;
use tempfile::tempdir;

const ALICE: [u8; 16] = [0xA1; 16];
const BOB: [u8; 16] = [0xB0; 16];

fn event(actor: [u8; 16], issue_id: IssueId, ts: u64, kind: EventKind) -> Event {
    let event_id = compute_event_id(&issue_id, &actor, ts, None, &kind);
    Event::new(event_id, issue_id, actor, ts, None, kind)
}

fn plan_events(actor: [u8; 16], ts: u64, plan: &RankPlan) -> Vec<Event> {
    plan.assignments()
        .map(|a| {
            event(
                actor,
                a.issue_id,
                ts,
                EventKind::RankSet {
                    rank: Some(a.rank.clone()),
                },
            )
        })
        .collect()
}

fn insert_all(store: &GriteStore, events: &[Event]) {
    for e in events {
        store.insert_event(e).unwrap();
    }
}

fn backlog(store: &GriteStore) -> Vec<(IssueId, Option<String>, Option<f64>)> {
    store
        .list_issues_sorted(&IssueFilter::default(), IssueSort::Rank)
        .unwrap()
        .into_iter()
        .map(|s| (s.issue_id, s.rank, s.score))
        .collect()
}

fn ids(store: &GriteStore) -> Vec<IssueId> {
    backlog(store).into_iter().map(|(id, _, _)| id).collect()
}

/// Two replicas sharing six ranked issues: [1, 2, 3, 4, 5, 6]
fn setup() -> (
    tempfile::TempDir,
    GriteStore,
    tempfile::TempDir,
    GriteStore,
    Vec<IssueId>,
) {
    let issues: Vec<IssueId> = (1..=6u8).map(|n| [n; 16]).collect();
    let mut shared: Vec<Event> = issues
        .iter()
        .enumerate()
        .map(|(i, id)| {
            event(
                ALICE,
                *id,
                1000 + i as u64,
                EventKind::IssueCreated {
                    title: format!("Issue {}", i + 1),
                    body: String::new(),
                    labels: vec![],
                },
            )
        })
        .collect();

    let dir_a = tempdir().unwrap();
    let store_a = GriteStore::open(dir_a.path()).unwrap();
    insert_all(&store_a, &shared);
    let plan = plan_order(&store_a.rank_entries().unwrap(), &issues).unwrap();
    let initial = plan_events(ALICE, 2000, &plan);
    insert_all(&store_a, &initial);
    shared.extend(initial);

    let dir_b = tempdir().unwrap();
    let store_b = GriteStore::open(dir_b.path()).unwrap();
    insert_all(&store_b, &shared);
    assert_eq!(ids(&store_a), issues);
    assert_eq!(ids(&store_b), issues);
    (dir_a, store_a, dir_b, store_b, issues)
}

#[test]
fn test_concurrent_moves_of_different_issues_both_survive() {
    let (_da, a, _db, b, i) = setup();

    // Alice moves 6 to the top; Bob concurrently moves 1 after 4
    let ea = plan_events(
        ALICE,
        3000,
        &plan_move(&a.rank_entries().unwrap(), i[5], RankTarget::Top).unwrap(),
    );
    let eb = plan_events(
        BOB,
        3000,
        &plan_move(&b.rank_entries().unwrap(), i[0], RankTarget::After(i[3])).unwrap(),
    );
    insert_all(&a, &ea);
    insert_all(&b, &eb);

    // Exchange
    insert_all(&a, &eb);
    insert_all(&b, &ea);

    let expected = vec![i[5], i[1], i[2], i[3], i[0], i[4]];
    assert_eq!(ids(&a), expected);
    assert_eq!(backlog(&a), backlog(&b));
}

#[test]
fn test_concurrent_moves_of_same_issue_last_writer_wins() {
    let (_da, a, _db, b, i) = setup();

    // Both move issue 3; Bob's event is later, so Bob wins everywhere
    let ea = plan_events(
        ALICE,
        3000,
        &plan_move(&a.rank_entries().unwrap(), i[2], RankTarget::Top).unwrap(),
    );
    let eb = plan_events(
        BOB,
        3001,
        &plan_move(&b.rank_entries().unwrap(), i[2], RankTarget::Bottom).unwrap(),
    );
    insert_all(&a, &ea);
    insert_all(&b, &eb);
    insert_all(&a, &eb);
    insert_all(&b, &ea);

    let expected = vec![i[0], i[1], i[3], i[4], i[5], i[2]];
    assert_eq!(ids(&a), expected);
    assert_eq!(ids(&b), expected);

    // Same timestamp: the higher actor id wins, which is Bob (0xB0 > 0xA1)
    let ea = plan_events(
        ALICE,
        4000,
        &plan_move(&a.rank_entries().unwrap(), i[0], RankTarget::Bottom).unwrap(),
    );
    let eb = plan_events(
        BOB,
        4000,
        &plan_move(&b.rank_entries().unwrap(), i[0], RankTarget::After(i[1])).unwrap(),
    );
    insert_all(&a, &ea);
    insert_all(&b, &eb);
    insert_all(&a, &eb);
    insert_all(&b, &ea);
    assert!(BOB > ALICE);
    let expected = vec![i[1], i[0], i[3], i[4], i[5], i[2]];
    assert_eq!(ids(&a), expected);
    assert_eq!(ids(&b), expected);
}

#[test]
fn test_concurrent_order_and_score_changes_converge() {
    let (_da, a, _db, b, i) = setup();

    // Alice applies an order to a subset and scores issue 2;
    // Bob reorders an overlapping subset and scores issue 2 later, issue 5 too.
    let mut ea = plan_events(
        ALICE,
        3000,
        &plan_order(&a.rank_entries().unwrap(), &[i[4], i[0], i[2]]).unwrap(),
    );
    ea.push(event(
        ALICE,
        i[1],
        3000,
        EventKind::ScoreSet { score: Some(0.5) },
    ));
    let mut eb = plan_events(
        BOB,
        3005,
        &plan_order(&b.rank_entries().unwrap(), &[i[3], i[2], i[1]]).unwrap(),
    );
    eb.push(event(
        BOB,
        i[1],
        3005,
        EventKind::ScoreSet { score: Some(9.25) },
    ));
    eb.push(event(
        BOB,
        i[4],
        3005,
        EventKind::ScoreSet { score: Some(-1.0) },
    ));

    insert_all(&a, &ea);
    insert_all(&b, &eb);
    // Exchange in reverse order on one side
    let mut eb_rev = eb.clone();
    eb_rev.reverse();
    insert_all(&a, &eb_rev);
    insert_all(&b, &ea);

    assert_eq!(backlog(&a), backlog(&b));
    let scores: Vec<Option<f64>> = i
        .iter()
        .map(|id| a.get_issue(id).unwrap().unwrap().score)
        .collect();
    assert_eq!(scores, vec![None, Some(9.25), None, None, Some(-1.0), None]);

    // A rebuild from the merged log gives the same projection
    a.rebuild().unwrap();
    assert_eq!(backlog(&a), backlog(&b));
}

#[test]
fn test_log_without_rank_events_projects_in_creation_order() {
    let dir = tempdir().unwrap();
    let store = GriteStore::open(dir.path()).unwrap();
    let issues: Vec<IssueId> = (1..=3u8).map(|n| [n; 16]).collect();
    for (k, id) in issues.iter().enumerate().rev() {
        store
            .insert_event(&event(
                ALICE,
                *id,
                1000 + k as u64,
                EventKind::IssueCreated {
                    title: "t".to_string(),
                    body: String::new(),
                    labels: vec![],
                },
            ))
            .unwrap();
    }
    let sorted = backlog(&store);
    assert!(sorted.iter().all(|(_, r, s)| r.is_none() && s.is_none()));
    assert_eq!(ids(&store), issues);
}
