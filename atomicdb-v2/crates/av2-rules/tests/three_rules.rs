//! The three simple rules (`config::three_rules`, off by default): its own
//! test binary, because the switch is process-wide.

use av2_model::PosId;
use av2_model::record::F_EXPANDED;
use av2_model::{Closure, Proof, Status};
use av2_rules::testkit::Fixture;

const M: u64 = 1_000_000;

fn pos(f: &mut Fixture, name: &str, stm: char, eval: Option<i16>, nodes: u64, expanded: bool) -> PosId {
    av2_rules::config::set_three_rules(true);
    let id = f.named(name, stm == 'b');
    if let Some(e) = eval {
        f.set(id, |c| c.eval_cp = e);
    }
    f.set(id, |c| c.set_flag(F_EXPANDED, expanded));
    f.set_ext(id, |e| e.nodes_invested = nodes);
    id
}

fn value(f: &Fixture, id: PosId) -> (Option<i32>, String) {
    let b = f.stored(id);
    (b.value, b.mv.to_uci())
}

#[test]
fn black_needs_a_number_on_every_reply() {
    let mut f = Fixture::new();
    let p = pos(&mut f, "P", 'b', Some(1200), 128 * M, true);
    f.set_analysis(p, r#"[{"move":"a7a6","eval_cp":1200},{"move":"b7b6","eval_cp":1240}]"#);
    let a = pos(&mut f, "A", 'w', Some(1400), 128 * M, true);
    let b = pos(&mut f, "B", 'w', Some(1350), 128 * M, true);
    let c = pos(&mut f, "C", 'w', None, 0, false);
    f.edge(p, "a7a6", a);
    f.edge(p, "b7b6", b);
    f.edge(p, "c7c6", c);
    f.ascent(&[p]);
    assert_eq!(value(&f, p).0, Some(1200), "its own search: c6 has no number");
    // The number a search of the position gives the reply is enough.
    f.set(c, |x| x.eval_cp = 1500);
    f.ascent(&[p]);
    assert_eq!(value(&f, p), (Some(1350), "b7b6".into()));
}

#[test]
fn an_unsearched_position_passes_nothing_up() {
    let mut f = Fixture::new();
    let root = pos(&mut f, "R", 'w', Some(1000), 128 * M, true);
    let known = pos(&mut f, "K", 'b', Some(1050), 128 * M, true);
    let walked = pos(&mut f, "W", 'b', None, 0, true);
    f.edge(root, "e2e4", known);
    f.edge(root, "d2d4", walked);
    let good = pos(&mut f, "G", 'w', Some(1900), 128 * M, true);
    let other = pos(&mut f, "O", 'w', None, 0, false);
    f.edge(walked, "a7a6", good);
    f.edge(walked, "b7b6", other);
    f.ascent(&[walked]);
    f.ascent(&[root]);
    assert_eq!(value(&f, walked).0, None);
    assert_eq!(value(&f, root).0, Some(1000), "its own search: d4 has no number");
    // Its last reply gets a number: now it counts, searched or not.
    f.set(other, |x| x.eval_cp = 1700);
    f.set_ext(other, |e| e.nodes_invested = 128 * M);
    f.ascent(&[walked]);
    assert_eq!(value(&f, walked), (Some(1700), "b7b6".into()));
    assert_eq!(value(&f, root), (Some(1700), "d2d4".into()));
}

#[test]
fn white_needs_a_number_on_every_move_too() {
    let mut f = Fixture::new();
    let p = pos(&mut f, "P", 'w', Some(1200), 512 * M, true);
    let a = pos(&mut f, "A", 'b', Some(900), 128 * M, true);
    let b = pos(&mut f, "B", 'b', None, 0, false);
    f.edge(p, "e2e4", a);
    f.edge(p, "d2d4", b);
    f.ascent(&[p]);
    assert_eq!(value(&f, p).0, Some(1200), "its own search: d4 has no number");
    f.set(b, |x| x.eval_cp = 800);
    f.ascent(&[p]);
    assert_eq!(value(&f, p), (Some(900), "e2e4".into()), "the best move, even below its own search");
    // A proven win decides at once.
    f.close(b, Status::WhiteWin, Closure::None, Proof::None);
    f.ascent(&[p]);
    let s = f.stored(p);
    assert_eq!((s.value, s.mv.to_uci()), (Some(10_000), "d2d4".into()));
}
