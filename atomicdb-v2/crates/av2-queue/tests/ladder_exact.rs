//! The searched budget survives retention exactly (`Ext::searched_exact`):
//! v1's `searched_nodes` shows the task's `budget_nodes` (e.g. 128,897,612),
//! not the 1000-node units the ladder compares with.

use av2_model::Ext;
use av2_queue::Ladder;

#[test]
fn the_searched_budget_round_trips_exactly_through_the_ext_record() {
    let l = Ladder { bought: Some(128_897_612), searched: Some(128_897_612) };
    let mut e = Ext::default();
    l.store_in(&mut e);
    let e = Ext::decode(&e.to_bytes());
    assert_eq!(e.ladder_searched, 128_897, "the rung field stays in units");
    let back = Ladder::from_ext(&e);
    assert_eq!(back.searched, Some(128_897_612));
    // A record written before the exact field (format 4) reads the units.
    let old = Ext { searched_exact: 0, ..e };
    assert_eq!(Ladder::from_ext(&old).searched, Some(128_897_000));
}
