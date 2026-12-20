//! `AV2_AUTO_REBUY_GUARD=0`: the automatic budget is the visit ladder's
//! alone, as v1 picked it.  A binary of its own, because the switch is
//! process-wide and the other tests run with it on.

use av2_queue::budget::{past_searched, rebuy_guard, set_rebuy_guard};
use av2_queue::env::PosInfo;

#[test]
fn without_the_guard_a_searched_budget_is_bought_again() {
    assert!(rebuy_guard(), "on by default");
    set_rebuy_guard(false);
    let p = PosInfo { exists: true, white_to_move: true, ..Default::default() };
    assert_eq!(past_searched(128_000_000, Some(128_000_000), None, Some(&p), false), Some(128_000_000));
    let interior = PosInfo { backed_move: true, ..p };
    assert_eq!(past_searched(128_000_000, Some(128_000_000), None, Some(&interior), false), Some(128_000_000));
    assert_eq!(past_searched(2_000_000_000, Some(2_000_000_000), None, Some(&p), false), Some(2_000_000_000));
}
