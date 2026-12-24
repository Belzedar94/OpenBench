//! "Replies down the line" (seaside_cliff, 24-Dec-2026): the positions with
//! Black to move down a backed line, and which replies nobody has searched.

use av2_model::{Move, PosId, Status};
use av2_rules::testkit::Fixture;
use av2_view::query::black_stops;

fn node(f: &mut Fixture, name: &str, black: bool, eval: Option<i16>, backed: Option<(&str, i16)>) -> PosId {
    let id = f.named(name, black);
    f.set(id, |c| {
        if let Some(e) = eval {
            c.eval_cp = e;
        }
        if let Some((mv, v)) = backed {
            c.backed_move = Move::parse(mv).unwrap();
            c.backed_eval = v;
        }
    });
    if eval.is_some() {
        f.set_ext(id, |e| e.nodes_invested = 128_000_000);
    }
    id
}

#[test]
fn the_stops_are_black_to_move_and_end_before_the_source() {
    let mut f = Fixture::new();
    // b1 (Black) -> w1 (White) -> b2 (Black) -> w2, the source of the value.
    let b1 = node(&mut f, "b1", true, Some(300), Some(("e7e5", 200)));
    let w1 = node(&mut f, "w1", false, Some(310), Some(("g1f3", 200)));
    let b2 = node(&mut f, "b2", true, Some(320), Some(("b8c6", 200)));
    let w2 = node(&mut f, "w2", false, Some(200), None);
    f.edge(b1, "e7e5", w1);
    f.edge(w1, "g1f3", b2);
    f.edge(b2, "b8c6", w2);
    // Other replies: one never searched, one searched, one solved.
    let new = node(&mut f, "new", false, None, None);
    let old = node(&mut f, "old", false, Some(500), None);
    let won = node(&mut f, "won", false, None, None);
    f.set(won, |c| c.set_status(Status::WhiteWin, av2_model::Closure::Terminal, av2_model::Proof::Engine));
    f.edge(b1, "a7a6", new);
    f.edge(b1, "d7d5", old);
    f.edge(b1, "h7h6", won);
    // White's other move is nobody's business here.
    let white = node(&mut f, "white", true, None, None);
    f.edge(w1, "a2a3", white);

    let stops = black_stops(&f.g, b1);
    assert_eq!(stops.iter().map(|s| s.id).collect::<Vec<_>>(), [b1, b2]);
    assert!(stops[0].path.is_empty());
    assert_eq!(stops[1].path, ["e7e5", "g1f3"]);
    let mut open: Vec<&str> = stops[0].replies.iter().filter(|r| r.2).map(|r| r.0.as_str()).collect();
    open.sort();
    assert_eq!(open, ["a7a6"]);
    assert_eq!(stops[0].replies.len(), 4);
    assert!(stops[1].replies.iter().all(|r| !r.2));
    // From a White position the same line has only the Black one below it.
    assert_eq!(black_stops(&f.g, w1).iter().map(|s| (s.id, s.path.clone())).collect::<Vec<_>>(), [(b2, vec!["g1f3".to_string()])]);
    // A position whose value is its own search has no line to go down.
    assert!(black_stops(&f.g, w2).is_empty());
}
