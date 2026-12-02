//! The explorer's table (`views.explore`): the API row plus the page's
//! fields, blocked rows on the route, off-tree moves, SAN, the header.

use av2_model::record::F_EXPANDED;
use av2_model::{GraphRead, PosId};
use av2_rules::testkit::{Fixture, after};
use av2_view::explorer::{explorer_table, route_from};
use av2_view::lines::LineBudget;
use av2_view::source::{Bare, ClaimKind, Pending, PendingSet, ViewSource};

/// The loop of `tests/lines.rs`: R -a1a2-> A -a2a1-> R, A's way out h7h6.
fn loop_graph() -> (Fixture, PosId, PosId) {
    let mut f = Fixture::new();
    let r = f.pos("R w - - 0 1");
    let a = f.pos("A b - - 0 1");
    let x = f.pos("X w - - 0 1");
    let b = f.pos("B b - - 0 1");
    f.edge(r, "a1a2", a);
    f.edge(r, "b1b2", b);
    f.edge(a, "a2a1", r);
    f.edge(a, "h7h6", x);
    f.set(r, |c| {
        c.set_flag(F_EXPANDED, true);
        c.eval_cp = 10;
    });
    f.set_ext(r, |e| e.nodes_invested = 1_000_000);
    f.set(a, |c| {
        c.set_flag(F_EXPANDED, true);
        c.eval_cp = 40;
        c.backed_eval = 300;
        c.backed_move = av2_model::Move::parse("a2a1").unwrap();
        c.backed_plies = 3;
    });
    f.set_ext(a, |e| {
        e.nodes_invested = 1_000_000;
        e.backed_nodes = 1_000_000;
    });
    f.set(x, |c| c.eval_cp = -50);
    f.set_ext(x, |e| e.nodes_invested = 1_000_000);
    f.set(b, |c| c.eval_cp = 20);
    (f, r, a)
}

struct Marks<'a> {
    g: &'a dyn GraphRead,
    pn: Option<(PosId, (u64, u64))>,
    pending: Option<(PosId, PendingSet)>,
    claim: Option<(PosId, ClaimKind)>,
}

impl ViewSource for Marks<'_> {
    fn graph(&self) -> &dyn GraphRead {
        self.g
    }
    fn proof_numbers(&self, id: PosId) -> Option<(u64, u64)> {
        self.pn.filter(|p| p.0 == id).map(|p| p.1)
    }
    fn pending(&self, id: PosId) -> PendingSet {
        self.pending.filter(|p| p.0 == id).map(|p| p.1).unwrap_or_default()
    }
    fn open_claim(&self, id: PosId) -> Option<ClaimKind> {
        self.claim.filter(|p| p.0 == id).map(|p| p.1)
    }
}

#[test]
fn the_page_row_carries_the_api_row_and_its_words() {
    let (f, r, a) = loop_graph();
    let b = f.edge_child(r, "b1b2");
    let src = Marks {
        g: &f.g,
        pn: Some((a, (3, 1u64 << 62))),
        pending: Some((b, PendingSet { queued: true, running: true, writing: false })),
        claim: Some((b, ClaimKind::Mate)),
    };
    let t = explorer_table(&src, r, None, Some(vec![]), &mut LineBudget::per_table());
    let ucis: Vec<&str> = t.rows.iter().map(|x| x.row.uci.as_str()).collect();
    assert_eq!(ucis, ["b1b2", "a1a2"]);
    // b1b2: seeded (no search), and R has no line giving it +20: the number is foreign (v1 passes `foreign`).
    let rb = &t.rows[0];
    assert!(rb.row.walked && !rb.row.searched && rb.row.unexplored);
    assert!(rb.claim.as_deref().unwrap().starts_with("no engine line of this node's analysis"));
    assert_eq!(rb.css, "cold");
    assert_eq!(rb.pending_state, Some(Pending::Running));
    assert_eq!(rb.pending.unwrap().0, "running");
    assert!(rb.in_flight);
    assert_eq!(rb.claim_mark.unwrap().0, "unconfirmed mate");
    assert_eq!(rb.own_search, "+20 from an engine line (passes seed their top moves over time), no direct search yet");
    // a1a2: the returning row, its words, its proof numbers.
    let ra = &t.rows[1];
    assert!(ra.row.returns);
    let w = ra.returning.as_ref().unwrap();
    assert_eq!((w.ucis.clone(), w.plies, w.lead), (vec!["a2a1".to_string()], 1, "\u{2026}"));
    let exit = w.exit.as_ref().unwrap();
    assert_eq!((exit.uci.as_str(), exit.side, exit.pawns.as_str()), ("h7h6", "Black", "+0.50"));
    assert_eq!((ra.pn, ra.pn_h.as_deref(), ra.dn_h.as_deref()), (Some(3), Some("3"), Some("\u{221e}")));
    assert!(ra.claim.is_none(), "a searched row has no claim note");
    assert_eq!(t.arrow.as_deref(), Some("b1b2"));
    assert_eq!(t.moves_summary, "Moves here: 1 searched \u{b7} 1 from lines only \u{b7} 1 queued");
    assert_eq!(t.node_story, "This position: analysed (1.0M nodes)");
    assert!(!t.line_note, "no route");
}

#[test]
fn on_a_route_the_move_back_is_blocked_and_valued_0() {
    let (mut f, r, a) = loop_graph();
    let x = f.edge_child(a, "h7h6");
    f.set(x, |c| c.eval_cp = 400);
    let src = Bare(&f.g);
    let t = explorer_table(&src, a, Some(&[r, a]), Some(vec![]), &mut LineBudget::per_table());
    let rep = t.rows.iter().find(|x| x.row.uci == "a2a1").unwrap();
    assert!(rep.blocked && rep.row.repetition);
    assert_eq!(rep.row.score, Some(0));
    assert_eq!(t.arrow.as_deref(), Some("a2a1"), "the draw is Black's best: the arrow may point at the blocked row");
    // The header quotes A's stored 300 (-300 for Black); the best row says 0.
    assert_eq!(t.header.eval_stm, Some(-300));
    assert!(t.header.eval_backed);
    assert!(t.line_note);
}

#[test]
fn real_positions_get_san_off_tree_moves_and_a_route() {
    let mut f = Fixture::new();
    let root = f.pos(&after(&[]));
    let e4 = f.child(root, "e2e4");
    let e5 = f.child(e4, "e7e5");
    f.set(e4, |c| c.eval_cp = 30);
    let route = route_from(&f.g, root, &["e2e4".into(), "e7e5".into()]).unwrap();
    assert_eq!(route, vec![root, e4, e5]);
    assert_eq!(route_from(&f.g, root, &["d2d4".into()]), Err(0));
    let src = Bare(&f.g);
    let t = explorer_table(&src, root, Some(&route[..1]), None, &mut LineBudget::per_table());
    assert_eq!(t.legal.len(), 20);
    assert_eq!(t.rows.len(), 1);
    assert_eq!(t.rows[0].san, "e4");
    assert_eq!(t.offtree.len(), 19);
    let nf3 = t.offtree.iter().find(|o| o.uci == "g1f3").unwrap();
    assert_eq!(nf3.san, "Nf3");
    assert_eq!(nf3.key.len(), 64);
    assert!(t.offtree.iter().all(|o| !o.blocked));
    assert_eq!(t.playable.len(), 20);
    assert_eq!(t.arrow.as_deref(), Some("e2e4"));
}

fn num(j: &av2_view::json::Json) -> Option<f64> {
    match j {
        av2_view::json::Json::Float(f) => Some(*f),
        _ => None,
    }
}

/// The display-only proof entropy (solver PLAN section 3) on the page row
/// and in `api/query`, from a real proof table.
struct WithProofs<'a> {
    g: &'a dyn GraphRead,
    p: av2_proof::Proofs,
}

impl ViewSource for WithProofs<'_> {
    fn graph(&self) -> &dyn GraphRead {
        self.g
    }
    fn proof_entropy(&self, id: PosId) -> Option<f64> {
        self.p.entropy_for(self.g, id)
    }
    fn serves_entropy(&self) -> bool {
        true
    }
}

#[test]
fn the_entropy_column_and_the_api_fields() {
    let mut f = Fixture::new();
    let r = f.pos("R w - - 0 1");
    let a = f.pos("A b - - 0 1");
    let b = f.pos("B b - - 0 1");
    f.edge(r, "a1a2", a);
    f.edge(r, "b1b2", b);
    f.set(r, |c| {
        c.set_flag(F_EXPANDED, true);
        c.eval_cp = 900;
    });
    f.set(a, |c| c.eval_cp = 1_000);
    f.set(b, |c| c.eval_cp = -50);
    let campaign = av2_proof::Campaign::default_for(1, r);
    let mut p = av2_proof::Proofs::new(vec![campaign.clone()], av2_proof::RefreshConfig::default());
    let g: &dyn GraphRead = &f.g;
    let (table, _) = av2_proof::rebuild::rebuild(g, &campaign, Default::default(), av2_proof::rebuild::Scope::All, 0);
    p.set_table(1, table);
    let src = WithProofs { g, p };
    let t = explorer_table(&src, r, None, Some(vec![]), &mut LineBudget::per_table());
    let ra = t.rows.iter().find(|x| x.row.uci == "a1a2").unwrap();
    assert_eq!(ra.est_bits, Some(80.0), "+1000 -> 80 bits");
    let rb = t.rows.iter().find(|x| x.row.uci == "b1b2").unwrap();
    assert_eq!(rb.est_bits, Some(f64::INFINITY));
    // Without a campaign: nothing.
    let bare = explorer_table(&Bare(&f.g), r, None, Some(vec![]), &mut LineBudget::per_table());
    assert!(bare.rows.iter().all(|x| x.est_bits.is_none()));

    let body = av2_view::query::query(&src, r, false);
    assert_eq!(body.get("entropy_bits").and_then(num), Some(80.0), "the attacker's cheapest move");
    let moves = body.get("moves").and_then(av2_view::json::Json::as_array).unwrap();
    let ma = moves.iter().find(|m| m.get("uci").and_then(av2_view::json::Json::as_str) == Some("a1a2")).unwrap();
    assert_eq!(ma.get("entropy_bits").and_then(num), Some(80.0));
    let mb = moves.iter().find(|m| m.get("uci").and_then(av2_view::json::Json::as_str) == Some("b1b2")).unwrap();
    assert_eq!(mb.get("entropy_bits"), Some(&av2_view::json::Json::Null), "+inf is null");
    assert!(body.get("est_proof_mn").is_none() && ma.get("est_proof_mn").is_none(), "only entropy_bits is served");
    let plain = av2_view::query::query(&Bare(&f.g), r, false);
    assert!(plain.get("entropy_bits").is_none(), "a source without proof tables answers as v1");
}
