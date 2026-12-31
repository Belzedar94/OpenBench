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
}

/// jean and math_god, 24-Dec-2026: the line the visitor came by changes no
/// value, no order and no arrow.  It only blocks the move back onto it.
#[test]
fn a_route_blocks_the_move_back_and_changes_nothing_else() {
    let (mut f, r, a) = loop_graph();
    let x = f.edge_child(a, "h7h6");
    f.set(x, |c| c.eval_cp = 400);
    let src = Bare(&f.g);
    let table = |route| explorer_table(&src, a, route, Some(vec![]), &mut LineBudget::per_table());
    let (on, alone) = (table(Some(&[r, a][..])), table(None));
    let values = |t: &av2_view::explorer::ExplorerTable| {
        t.rows.iter().map(|x| (x.row.uci.clone(), x.row.score, x.row.line_value)).collect::<Vec<_>>()
    };
    assert_eq!(values(&on), values(&alone));
    assert_eq!(on.arrow, alone.arrow);
    assert_eq!(on.rows.iter().filter(|x| x.blocked).map(|x| x.row.uci.as_str()).collect::<Vec<_>>(), ["a2a1"]);
    assert!(alone.rows.iter().all(|x| !x.blocked));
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

/// jean, 8-Dec-2026: each row carries its child's trust label, the same
/// string the child's own `api/query` serves as `trust`, so the explorer can
/// name a MINIMAX closure ANDOR or show its trust in the tooltip.
#[test]
fn the_page_row_carries_the_child_trust() {
    use av2_model::{Closure, Proof, Status};
    let (mut f, r, a) = loop_graph();
    let b = f.edge_child(r, "b1b2");
    f.set(a, |c| c.set_status(Status::WhiteWin, Closure::Minimax, Proof::Engine));
    f.set(b, |c| c.set_status(Status::WhiteWin, Closure::Minimax, Proof::AndOr));
    let src = Bare(&f.g);
    let t = explorer_table(&src, r, None, Some(vec![]), &mut LineBudget::per_table());
    let trust_of = |uci: &str| t.rows.iter().find(|x| x.row.uci == uci).unwrap().row.trust;
    assert_eq!(trust_of("a1a2"), "ENGINE");
    assert_eq!(trust_of("b1b2"), "ANDOR");
    for (id, want) in [(a, "ENGINE"), (b, "ANDOR")] {
        let body = av2_view::query::query(&src, id, false);
        assert_eq!(body.get("trust").and_then(|j| j.as_str()), Some(want), "the API serves the same label");
    }
    // Without a recorded label a MINIMAX closure is UNCLASSIFIED (v1 `_trust_for`).
    f.set(a, |c| c.set_status(Status::WhiteWin, Closure::Minimax, Proof::None));
    let src = Bare(&f.g);
    let t = explorer_table(&src, r, None, Some(vec![]), &mut LineBudget::per_table());
    assert_eq!(t.rows.iter().find(|x| x.row.uci == "a1a2").unwrap().row.trust, "UNCLASSIFIED");
}

/// The stored leaf (1/32 bit) of an open position at `cp` for the target side.
fn lb(cp: i32) -> f64 {
    use av2_proof::entropy::{decode, encode, leaf_bits};
    decode(encode(leaf_bits(Some(cp), None)))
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
    fn move_entropy(&self, parent: PosId, mv: av2_model::Move, child: PosId) -> Option<f64> {
        self.p.row_entropy(self.g, parent, &av2_model::Edge { child, mv })
    }
    fn shown_move_entropy(&self, parent: PosId, mv: av2_model::Move, child: PosId) -> (Option<f64>, bool) {
        let s = self.p.row_entropy_with_source(self.g, parent, &av2_model::Edge { child, mv });
        (s.map(|x| x.0), s.is_some_and(|x| x.1))
    }
    fn shown_proof_entropy(&self, id: PosId) -> (Option<f64>, bool) {
        let s = self.p.entropy_with_source(self.g, id);
        (s.map(|x| x.0), s.is_some_and(|x| x.1))
    }
    fn serves_entropy(&self) -> bool {
        true
    }
}

/// jean, 3-Dec: a White position's unexplored moves (Black positions none
/// of whose replies has been searched) count at the estimate from their own
/// value (their eval, else the claim on the edge) in White's min; the rows
/// and the blocks of those positions agree and are flagged as estimates.
#[test]
fn unexplored_moves_count_at_their_estimate_and_match_their_blocks() {
    let mut f = Fixture::new();
    let r = f.pos("R w - - 0 1");
    let a = f.pos("A b - - 0 1");
    let b = f.pos("B b - - 0 1");
    let e = f.pos("E b - - 0 1");
    let d = f.pos("D b - - 0 1");
    f.edge(r, "a1a2", a);
    f.edge(r, "b1b2", b);
    f.edge(r, "e1e2", e);
    f.edge(r, "d1d2", d);
    f.set(r, |c| {
        c.set_flag(F_EXPANDED, true);
        c.eval_cp = 900;
    });
    // A: searched itself (+1000), no reply searched: unexplored.
    f.set(a, |c| c.eval_cp = 1_000);
    // B: -50 for White: +inf.
    f.set(b, |c| c.eval_cp = -50);
    for id in [r, a, b] {
        f.set_ext(id, |x| x.nodes_invested = 1_000_000);
    }
    // E: valued only by the claim on its edge (+2000); D: nothing at all.
    {
        use av2_model::GraphWrite;
        f.g.set_claims_on_edges(true).unwrap();
        f.g.put_claim(r, av2_model::Move::parse("e1e2").unwrap(), 2_000).unwrap();
    }
    let campaign = av2_proof::Campaign::default_for(1, r);
    let mut p = av2_proof::Proofs::new(vec![campaign.clone()], av2_proof::RefreshConfig::default());
    let g: &dyn GraphRead = &f.g;
    let (table, _) = av2_proof::rebuild::rebuild(g, &campaign, Default::default(), av2_proof::rebuild::Scope::All, 0);
    p.set_table(1, table);
    let src = WithProofs { g, p };

    let t = explorer_table(&src, r, None, Some(vec![]), &mut LineBudget::per_table());
    let row = |u: &str| t.rows.iter().find(|x| x.row.uci == u).unwrap();
    assert_eq!((row("a1a2").est_bits, row("a1a2").est_estimate), (Some(lb(1_000)), true), "+1000 -> its leaf");
    assert_eq!((row("e1e2").est_bits, row("e1e2").est_estimate), (Some(lb(2_000)), true), "claim +2000 -> its leaf");
    assert_eq!((row("b1b2").est_bits, row("b1b2").est_estimate), (Some(f64::INFINITY), false), "at or below 0: +inf");
    assert_eq!((row("d1d2").est_bits, row("d1d2").est_estimate), (None, false), "no value: left out");

    // White's value is the min over its moves with a value: E's leaf,
    // below its own +900 leaf: no cap by its own estimate.
    assert!(lb(2_000) < lb(1_000) && lb(2_000) < lb(900));
    assert_eq!(src.p.entropy_with_source(g, r), Some((lb(2_000), false)));
    // Each row equals the block of the position after the move.
    assert_eq!(src.p.entropy_with_source(g, a), Some((lb(1_000), true)));
    assert_eq!(src.p.entropy_with_source(g, e), Some((lb(2_000), true)), "E's block takes its parent's row");
    assert_eq!(src.p.entropy_for(g, b), Some(f64::INFINITY));
    assert_eq!(src.p.entropy_for(g, d), None);

    let body = av2_view::query::query(&src, r, false);
    assert_eq!(body.get("entropy_bits").and_then(num), Some(lb(2_000)));
    assert_eq!(body.get("entropy_estimate"), Some(&av2_view::json::Json::Bool(false)));
    let moves = body.get("moves").and_then(av2_view::json::Json::as_array).unwrap();
    let mv = |u: &str| moves.iter().find(|m| m.get("uci").and_then(av2_view::json::Json::as_str) == Some(u)).unwrap();
    let flag = |u: &str| mv(u).get("entropy_estimate").cloned();
    assert_eq!(mv("a1a2").get("entropy_bits").and_then(num), Some(lb(1_000)));
    assert_eq!(flag("a1a2"), Some(av2_view::json::Json::Bool(true)));
    assert_eq!(mv("e1e2").get("entropy_bits").and_then(num), Some(lb(2_000)));
    assert_eq!(flag("e1e2"), Some(av2_view::json::Json::Bool(true)));
    assert_eq!(mv("b1b2").get("entropy_bits"), Some(&av2_view::json::Json::Null));
    assert_eq!(flag("b1b2"), Some(av2_view::json::Json::Bool(false)));
    assert_eq!(mv("d1d2").get("entropy_bits"), Some(&av2_view::json::Json::Null));
    assert_eq!(flag("d1d2"), Some(av2_view::json::Json::Bool(false)));
    let ea = av2_view::query::query(&src, e, false);
    assert_eq!(ea.get("entropy_bits").and_then(num), Some(lb(2_000)), "E's own block, as its row");
    assert_eq!(ea.get("entropy_estimate"), Some(&av2_view::json::Json::Bool(true)));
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
    // A Black position has an entropy once a reply has been searched: A's
    // one reply, +1000 for White.
    let a1 = f.pos("A1 w - - 0 1");
    f.edge(a, "c7c6", a1);
    f.set(a, |c| c.set_flag(F_EXPANDED, true));
    f.set(a1, |c| c.eval_cp = 1_000);
    // Evals from searches of their own (jean: only searched positions count).
    for id in [r, a, b, a1] {
        f.set_ext(id, |e| e.nodes_invested = 1_000_000);
    }
    let campaign = av2_proof::Campaign::default_for(1, r);
    let mut p = av2_proof::Proofs::new(vec![campaign.clone()], av2_proof::RefreshConfig::default());
    let g: &dyn GraphRead = &f.g;
    let (table, _) = av2_proof::rebuild::rebuild(g, &campaign, Default::default(), av2_proof::rebuild::Scope::All, 0);
    p.set_table(1, table);
    let src = WithProofs { g, p };
    let t = explorer_table(&src, r, None, Some(vec![]), &mut LineBudget::per_table());
    let ra = t.rows.iter().find(|x| x.row.uci == "a1a2").unwrap();
    assert_eq!(ra.est_bits, Some(lb(1_000)), "+1000 -> its leaf");
    let rb = t.rows.iter().find(|x| x.row.uci == "b1b2").unwrap();
    assert_eq!(rb.est_bits, Some(f64::INFINITY));
    // Without a campaign: nothing.
    let bare = explorer_table(&Bare(&f.g), r, None, Some(vec![]), &mut LineBudget::per_table());
    assert!(bare.rows.iter().all(|x| x.est_bits.is_none()));

    let body = av2_view::query::query(&src, r, false);
    assert_eq!(body.get("entropy_bits").and_then(num), Some(lb(1_000)), "the attacker's cheapest move");
    let moves = body.get("moves").and_then(av2_view::json::Json::as_array).unwrap();
    let ma = moves.iter().find(|m| m.get("uci").and_then(av2_view::json::Json::as_str) == Some("a1a2")).unwrap();
    assert_eq!(ma.get("entropy_bits").and_then(num), Some(lb(1_000)));
    let mb = moves.iter().find(|m| m.get("uci").and_then(av2_view::json::Json::as_str) == Some("b1b2")).unwrap();
    assert_eq!(mb.get("entropy_bits"), Some(&av2_view::json::Json::Null), "+inf is null");
    assert!(body.get("est_proof_mn").is_none() && ma.get("est_proof_mn").is_none(), "only entropy_bits is served");
    let plain = av2_view::query::query(&Bare(&f.g), r, false);
    assert!(plain.get("entropy_bits").is_none(), "a source without proof tables answers as v1");
}

/// jean, 2-Dec-2026 (1...f5 showed 1.2e26 while the position after it
/// showed 1.4e30 on its best row): through the page's table and the API,
/// a row's entropy is the child's own (its page header / query block), an
/// attacker's is the min of its rows, a defender's the log2-sum of its rows.
#[test]
fn entropy_rows_match_the_child_pages_and_combine_into_the_header() {
    let mut f = Fixture::new();
    let r = f.pos("R w - - 0 1");
    let a = f.pos("A b - - 0 1");
    let b = f.pos("B b - - 0 1");
    let a1 = f.pos("A1 w - - 0 1");
    let a2 = f.pos("A2 w - - 0 1");
    let a3 = f.pos("A3 w - - 0 1");
    let a1x = f.pos("A1X b - - 0 1");
    let a1y = f.pos("A1Y b - - 0 1");
    f.edge(r, "a1a2", a);
    f.edge(r, "b1b2", b);
    f.edge(a, "c1c2", a1);
    f.edge(a, "d1d2", a2);
    f.edge(a, "e1e2", a3);
    f.edge(a1, "f1f2", a1x);
    f.edge(a1, "g1g2", a1y);
    for (id, ev) in [(r, 600), (a, 900), (b, 700), (a1, 1_100), (a2, 300), (a3, 2_000), (a1x, 1_200), (a1y, 2_500)] {
        f.set(id, |c| c.eval_cp = ev);
        f.set_ext(id, |e| e.nodes_invested = 1_000_000);
    }
    for id in [r, a, a1] {
        f.set(id, |c| c.set_flag(F_EXPANDED, true));
    }
    // jean's hint: the mismatches sat under unexplored defender replies.  C
    // has a searched reply, an unexplored one (no eval, no row, never
    // seeded) and one valued only by a claim on its edge.  All three are
    // priced by the one rule, their own eval, on the rows as in C's H.
    let c = f.pos("C b - - 0 1");
    let c1 = f.pos("C1 w - - 0 1");
    let c2 = f.pos("C2 w - - 0 1");
    let c3 = f.pos("C3 w - - 0 1");
    f.edge(r, "h1h2", c);
    f.edge(c, "a7a6", c1);
    f.edge(c, "b7b6", c2);
    f.edge(c, "c7c6", c3);
    f.set(c, |x| {
        x.eval_cp = 650;
        x.set_flag(F_EXPANDED, true);
    });
    f.set(c1, |x| x.eval_cp = 1_600);
    f.set_ext(c, |e| e.nodes_invested = 1_000_000);
    f.set_ext(c1, |e| e.nodes_invested = 1_000_000);
    {
        use av2_model::GraphWrite;
        f.g.set_claims_on_edges(true).unwrap();
        f.g.put_claim(c, av2_model::Move::parse("c7c6").unwrap(), 1_800).unwrap();
    }
    // jean, 2-Dec (1.c3 at 0 with a finite entropy): B's score is its
    // backed value, -20 for White, though its own eval is +700.  A score at
    // or below 0 for the target side reads +inf.
    f.set(b, |x| x.backed_eval = -20);
    // jean, 2-Dec (unexplored White moves picked by the min): an attacker's
    // child nobody has valued is +inf, left out of the min, at R (D) and at
    // A1 (A1Z).  The parent-eval fallback is for a defender's replies only.
    let d = f.pos("D b - - 0 1");
    let a1z = f.pos("A1Z b - - 0 1");
    f.edge(r, "a2a3", d);
    f.edge(a1, "a3a4", a1z);
    let campaign = av2_proof::Campaign::default_for(1, r);
    let mut p = av2_proof::Proofs::new(vec![campaign], av2_proof::RefreshConfig::default());
    p.refresh(&f.g, &[a1x, a1y, a2, a3, b, c1], 1, 0.0);
    // An eval inside its band moves after the first refresh.
    f.set(a1y, |c| c.eval_cp = 1_700);
    p.refresh(&f.g, &[a1y], 2, 0.0);
    let g: &dyn GraphRead = &f.g;
    let src = WithProofs { g, p };
    let bits = |j: Option<&av2_view::json::Json>| j.and_then(num);
    let close = |a: Option<f64>, b: Option<f64>| match (a, b) {
        (Some(x), Some(y)) => (x.is_infinite() && y.is_infinite()) || (x - y).abs() <= 1.0 / 32.0,
        (x, y) => x == y,
    };
    for (id, attacker) in [(r, true), (a, false), (a1, true), (c, false)] {
        let t = explorer_table(&src, id, None, Some(vec![]), &mut LineBudget::per_table());
        let block = av2_view::query::query(&src, id, false);
        let header = src.p.entropy_for(g, id);
        assert_eq!(bits(block.get("entropy_bits")), header.filter(|h| h.is_finite()), "{id:?}: API block");
        let rows: Vec<Option<f64>> = t.rows.iter().map(|x| x.est_bits).collect();
        let moves = block.get("moves").and_then(av2_view::json::Json::as_array).unwrap();
        let white_page = id == r || id == a1;
        for (row, m) in t.rows.iter().zip(moves) {
            assert_eq!(bits(m.get("entropy_bits")), row.est_bits.filter(|h| h.is_finite()), "{}: API row vs page row", row.row.uci);
            let flagged = row.est_estimate && row.est_bits.is_some_and(f64::is_finite);
            assert_eq!(m.get("entropy_estimate"), Some(&av2_view::json::Json::Bool(flagged)), "{}", row.row.uci);
            // The score the row shows, for the target side (White): at or
            // below 0 means no proof expected, +inf, null in the API.
            if let Some(s) = row.row.score {
                let target = if white_page { s } else { -s };
                if target <= 0 {
                    assert_eq!(row.est_bits, Some(f64::INFINITY), "{}: score {s} with a finite entropy", row.row.uci);
                }
            }
            // jean, 3-Dec: H(P, m) == H(P after m), on every row, both sides
            // (a child with no value of its own takes its parent's row).
            assert_eq!(row.est_bits, src.p.entropy_for(g, row.row.id), "{}: row vs the child's own page", row.row.uci);
        }
        let by_uci = |u: &str| t.rows.iter().find(|x| x.row.uci == u).unwrap().est_bits;
        if attacker {
            // jean, 3-Dec: the min over the moves that have a value; its own
            // leaf (its score) only when none has.
            let mut vals: Vec<f64> = rows.iter().flatten().copied().collect();
            if vals.is_empty() {
                let score = block.get("score").and_then(av2_view::json::Json::as_int).map(|s| s as i32);
                vals.push(av2_proof::entropy::decode(av2_proof::entropy::encode(av2_proof::entropy::leaf_bits(score, None))));
            }
            let want = Some(av2_proof::entropy::internal_bits(true, vals));
            assert!(close(header, want), "{id:?}: header {header:?} vs rows {rows:?}");
        } else {
            let vals: Vec<f64> = rows.iter().map(|r| r.unwrap()).collect();
            let want = Some(av2_proof::entropy::internal_bits(false, vals));
            assert!(close(header, want), "{id:?}: header {header:?} vs rows {rows:?}");
        }
        if id == r {
            // The table is ordered by value, not by entropy: the top row (A,
            // +900, a hard reply below it) is not the cheapest; the min is
            // C's (+650).  B (backed -20) is +inf; D, a Black position nobody
            // has explored, has no entropy and is out of the min.
            assert_eq!(t.rows[0].row.uci, "a1a2", "A leads by value");
            assert!(rows[0].unwrap() > header.unwrap(), "{rows:?}");
            assert_eq!(header, by_uci("h1h2"));
            assert_eq!((by_uci("b1b2"), by_uci("a2a3")), (Some(f64::INFINITY), None), "{rows:?}");
        }
        if id == a1 {
            // None of A1's Black replies has been explored: each counts at
            // its own estimate (A1X +1200, A1Y +1700), below A1's own +1100
            // leaf; A1Z has no value and is left out.
            assert_eq!(by_uci("a3a4"), None);
            assert!(close(header, Some(lb(1_700))), "{header:?}");
        }
        if id == c {
            // jean's convention: the unexplored reply and the one valued only
            // by a claim on its edge (no search of its own) take C's value
            // (+650), on C's rows as in C's H.
            assert!(close(by_uci("b7b6"), Some(lb(650))), "{rows:?}");
            assert!(close(by_uci("c7c6"), Some(lb(650))), "{rows:?}");
            assert!(header.is_some_and(f64::is_finite), "{header:?}");
            // Their own pages, nothing searched there: the value C's rows give them.
            assert_eq!((src.p.entropy_for(g, c2), src.p.entropy_for(g, c3)), (by_uci("b7b6"), by_uci("c7c6")));
        }
    }
    // A Black position with no value at all (no eval, no claim) shows none.
    assert_eq!(src.p.entropy_for(g, d), None);
}
