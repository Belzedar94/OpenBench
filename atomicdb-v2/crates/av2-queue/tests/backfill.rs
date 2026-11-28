//! Q-3.25 `absorb_shadowed_tasks`: `test_ingest_queue.py::ShadowBackfillTests`
//! (rule parts) and the retention guard that keeps the pass exact.

mod common;
use av2_model::Status;
use av2_queue::consts::*;
use av2_queue::*;
use common::*;

fn backfill(h: &mut H) -> (usize, usize) {
    match h.apply(Input::Backfill { now: h.now }).output {
        Output::Backfill { closed, shadowed } => (closed, shadowed),
        o => panic!("{o:?}"),
    }
}

/// A COMPLETED row on `pos` with `budget`, completed now.
fn done(h: &mut H, pos: u64, budget: u64) -> u64 {
    let now = h.now;
    h.row(budget, |t| {
        t.pos = pos;
        t.generation = -1;
        t.state = TState::Completed;
        t.completed = Some(now);
    })
}

/// `test_the_pass_absorbs_the_pending_on_a_closed_position` and
/// `test_a_leased_row_on_a_closed_position_keeps_running`.
#[test]
fn closed_positions() {
    let mut h = H::new();
    let waiting = h.auto(B128);
    let p = h.t(waiting).pos;
    let running = h.user("bob", B128);
    h.lease("bob", "box");
    let q = h.t(running).pos;
    h.env.close(p, Status::WhiteWin);
    h.env.close(q, Status::BlackWin);
    assert_eq!(backfill(&mut h), (1, 0));
    assert_eq!(h.t(waiting).state, TState::Completed);
    assert_eq!(h.t(running).state, TState::Leased);
}

/// `test_the_pass_absorbs_the_shadowed_and_leaves_the_deeper_alone`,
/// `test_a_task_made_after_the_search_is_not_a_duplicate` and
/// `test_a_second_pass_finds_nothing_left`.
#[test]
fn shadowed_requests() {
    let mut h = H::new();
    let shallow = h.user("ann", B128);
    let p = h.t(shallow).pos;
    let deeper = h.row(B2, |t| {
        t.pos = p;
        t.generation = 1;
    });
    h.advance(HOUR);
    done(&mut h, p, B512);
    h.advance(MINUTE);
    // 512M: the absorbed 128M row of the first pass does not cover it either
    // (an absorbed row is a cover, as in v1, so a cheaper re-request made
    // before the pass would go on the second pass).
    let after = h.row(B512, |t| {
        t.pos = p;
        t.generation = 7;
    });
    assert_eq!(backfill(&mut h), (0, 1));
    assert_eq!(h.t(shallow).state, TState::Completed);
    assert_eq!(h.t(deeper).state, TState::Pending, "a deeper request is not covered");
    assert_eq!(h.t(after).state, TState::Pending, "made after the search: a deliberate re-request");
    assert_eq!(backfill(&mut h), (0, 0));
}

/// `test_a_tombstoned_position_is_not_a_zombie_and_is_still_served`: the
/// pass does not look at tombstones.
#[test]
fn tombstones_are_not_zombies() {
    let mut h = H::new();
    let id = h.auto(B128);
    let p = h.t(id).pos;
    h.q.import_dead(p);
    assert_eq!(backfill(&mut h), (0, 0));
    assert_eq!(h.t(id).state, TState::Pending);
}

/// v2: retention keeps a COMPLETED row while it shadows a PENDING row of its
/// position, so a pass run hours later still finds the cover v1 would.
#[test]
fn retention_keeps_the_cover_until_the_pass() {
    let mut h = H::new();
    let req = h.user("ann", B128);
    let p = h.t(req).pos;
    h.env.add(p).visits = 1;
    h.advance(MINUTE);
    let cover = done(&mut h, p, B128);
    h.advance(3 * HOUR);
    h.apply(Input::Tick { now: h.now });
    assert!(h.q.task(cover).is_some(), "still shadows a waiting request");
    assert_eq!(backfill(&mut h), (0, 1));
    h.apply(Input::Tick { now: h.now });
    assert!(h.q.task(cover).is_none(), "folded out once nothing waits on it");
}
