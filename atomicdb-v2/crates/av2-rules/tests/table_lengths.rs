//! The mate length of a tablebase closure of at most so many men is the
//! table's (`config::table_length_men`; jean, 27-Dec-2026): a longer mate behind one of
//! its moves does not replace it, and a shorter unproved one neither.  The
//! switch is process-wide, so both settings are checked in one test.

use av2_model::{Closure, Proof, Status::WhiteWin};
use av2_rules::config::set_table_length_men;
use av2_rules::testkit::Fixture;

/// The length of a queen ending closed by the tables with a mate in 7 plies,
/// after one of its moves gets a mate of `child` plies.
fn after_a_child(fen: &str, child: u16) -> Option<u16> {
    let mut f = Fixture::new();
    let top = f.pos(fen);
    f.expand_with(top, &["b1b2".into(), "b1b3".into()]);
    f.closed(top, WhiteWin, Closure::Tb, Proof::None, Some(7), None, "");
    let k = f.edge_child(top, "b1b2");
    f.closed(k, WhiteWin, Closure::MatePv, Proof::Engine, Some(child), None, "");
    f.cascade(&[k]);
    f.core(top).mate()
}

#[test]
fn a_table_length_does_not_follow_the_children() {
    let four = "7k/8/8/8/8/8/N7/KQ6 w - - 0 1";
    let five = "7k/8/8/8/8/8/NN6/KQ6 w - - 0 1";
    let six = "7k/8/8/8/8/8/NNN5/KQ6 w - - 0 1";
    assert_eq!((after_a_child(four, 20), after_a_child(four, 2)), (Some(21), Some(3)), "as before");
    set_table_length_men(5);
    assert_eq!((after_a_child(four, 20), after_a_child(four, 2)), (Some(7), Some(7)));
    assert_eq!((after_a_child(five, 20), after_a_child(six, 20)), (Some(7), Some(21)), "no table of six: from the children");
}
