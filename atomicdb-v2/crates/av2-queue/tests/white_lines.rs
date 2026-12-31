//! `AV2_WHITE_LINES=1`: fewer lines for the big searches with White to move.
//! A binary of its own, because the switch is process-wide and the other
//! tests run with it off.

mod common;

use av2_queue::backlog::RELINES_ARM;
use av2_queue::budget::{set_white_lines, white_lines};
use common::*;

#[test]
fn big_searches_with_white_to_move_get_fewer_lines() {
    assert_eq!(white_lines(true, B10, 5), 5, "off by default");
    set_white_lines(true);
    let of = |white, lines| [B64, B128, B512, B2, B10].map(|b| white_lines(white, b, lines));
    assert_eq!(of(true, 5), [5, 2, 2, 1, 1]);
    assert_eq!(of(true, 1), [1; 5], "never more than asked");
    assert_eq!(of(false, 5), [5; 5]);

    // The task keeps the lines it went out with; "Lost lines" gets its five.
    let mut h = H::new();
    for (white, arm, want) in [(true, "", 2), (false, "", 5), (true, RELINES_ARM, 5)] {
        let pos = h.pos();
        h.env.info(pos).white_to_move = white;
        let id = h.row(B128, |t| (t.pos, t.multipv, t.arm) = (pos, 5, arm.into()));
        assert_eq!((h.lease("ana", "box"), h.t(id).multipv), (Some(id), want), "{white} {arm}");
        h.complete(id);
    }
}
