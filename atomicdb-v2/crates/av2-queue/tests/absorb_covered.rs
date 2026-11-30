//! `Input::AbsorbCovered`, the operator repair of 30-Nov-2026: PENDING
//! USER/AUTO rows that a search of their position already covers are
//! absorbed; anything else on the list is left alone.

mod common;
use av2_queue::*;
use common::*;

fn searched(h: &mut H, pos: u64, nodes: u64) {
    h.env.ladders.insert(pos, Ladder { bought: Some(nodes), searched: Some(nodes) });
}

#[test]
fn only_covered_pending_user_and_auto_rows_are_absorbed() {
    let mut h = H::new();
    // The leased row is running: it stays, whatever the ladder says.
    let leased = h.user("carol", B128);
    assert_eq!(h.lease("w", "m"), Some(leased));
    let covered = h.user("alice", B128);
    let deeper = h.user("bob", B512);
    let auto = h.auto(B128);
    let fill = h.row(B128, |t| t.source = Source::Fill);
    let never = h.user("dave", B128);
    for id in [covered, deeper, auto, fill, leased] {
        let p = h.t(id).pos;
        searched(&mut h, p, B128);
    }
    let out = h.apply(Input::AbsorbCovered { now: h.now, tasks: vec![covered, deeper, auto, fill, leased, never, 999_999] });
    assert_eq!(out.output, Output::Absorbed { count: 2 });
    assert_eq!((h.t(covered).state, h.t(covered).nodes_searched), (TState::Completed, 0));
    assert_eq!(h.t(auto).state, TState::Completed);
    assert_eq!(h.t(deeper).state, TState::Pending, "512M is not covered by a 128M search");
    assert_eq!(h.t(fill).state, TState::Pending, "FILL rows are not on the list's sources");
    assert_eq!(h.t(leased).state, TState::Leased);
    assert_eq!(h.t(never).state, TState::Pending, "no search, nothing to absorb");
    // A second pass finds nothing left.
    let out = h.apply(Input::AbsorbCovered { now: h.now, tasks: vec![covered, auto] });
    assert_eq!(out.output, Output::Absorbed { count: 0 });
}
