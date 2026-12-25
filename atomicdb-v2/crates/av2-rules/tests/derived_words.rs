//! The rule diet (docs/rule-diet.md, `derived.rs`): the climb reads the
//! showcase bound and the witness length from the ext record's derived words
//! instead of parsing the text, and reads the text only in rare branches.
//! The result must be the same as reading the text everywhere.
//!
//! Each property builds a random graph with showcases (current and prior
//! lines, bounds that are ints, floats or missing, line heads on the row's
//! moves or elsewhere), floors and witness lines, and runs the same rules on
//! two copies: one whose graph derives the words as the store does, one that
//! does not (every word 0: the text is read, as before the diet).

use av2_model::record::derived::{NOT_DERIVED, bound_of, witness_of};
use av2_model::record::{F_BLACK_TO_MOVE, F_EXPANDED, NO_CP};
use av2_model::{Closure, Core, Edge, Ext, GraphRead, GraphWrite, Key, Move, PosId, Proof, Status};
use av2_rules::backed::showcase_from_graph;
use av2_rules::derived::{derive_words, showcase_word_of, witness_word_of};
use av2_rules::distance::{DtmOpts, mate_distance_refresh};
use av2_rules::read::{kids_by_move, own_witness, won_line};
use av2_rules::testkit::Fixture;
use proptest::prelude::*;

#[derive(Clone, Debug)]
struct Line {
    head: usize,
    elsewhere: bool,
    eval: u8,
    cp: i16,
    prior: bool,
    by_pv: bool,
}

#[derive(Clone, Debug)]
struct NodeSpec {
    black: bool,
    expanded: bool,
    state: u8,
    eval: Option<i16>,
    nodes: u8,
    backed: Option<i16>,
    edges: Vec<usize>,
    lines: Vec<Line>,
}

fn line() -> impl Strategy<Value = Line> {
    (0usize..6, prop::bool::weighted(0.2), 0u8..10, -400i16..400, prop::bool::weighted(0.2), any::<bool>())
        .prop_map(|(head, elsewhere, eval, cp, prior, by_pv)| Line { head, elsewhere, eval, cp, prior, by_pv })
}

fn graph_spec() -> impl Strategy<Value = Vec<NodeSpec>> {
    (3usize..24).prop_flat_map(|n| {
        proptest::collection::vec(
            (
                any::<bool>(),
                any::<bool>(),
                0u8..12,
                proptest::option::of(-400i16..400),
                0u8..4,
                proptest::option::weighted(0.4, -400i16..400),
                proptest::collection::vec(0..n, 0..5),
                proptest::collection::vec(line(), 0..5),
            )
                .prop_map(|(black, expanded, state, eval, nodes, backed, edges, lines)| NodeSpec {
                    black,
                    expanded,
                    state,
                    eval,
                    nodes,
                    backed,
                    edges,
                    lines,
                }),
            n,
        )
    })
}

fn mv_of(j: usize) -> Move {
    Move::new((j % 8) as u8, (16 + j) as u8, 0)
}

fn build(spec: &[NodeSpec], acyclic: bool) -> Fixture {
    let mut f = Fixture::new();
    for (i, s) in spec.iter().enumerate() {
        let mut c = Core::default();
        if s.black {
            c.flags |= F_BLACK_TO_MOVE;
        }
        c.set_flag(F_EXPANDED, s.expanded);
        match s.state {
            9 => c.set_status(Status::WhiteWin, Closure::Terminal, Proof::None),
            10 => c.set_status(Status::BlackWin, Closure::Tb, Proof::None),
            11 => c.set_status(Status::Draw, Closure::Tb, Proof::None),
            _ => {}
        }
        c.eval_cp = s.eval.unwrap_or(NO_CP);
        c.backed_eval = s.backed.unwrap_or(NO_CP);
        let id = f.g.create(Key::of_canonical_fen(&format!("d{i}")).fingerprint(), None, c).unwrap();
        let nodes = [0u64, 8_000_000, 128_000_000, 2_000_000_000][s.nodes as usize];
        if nodes > 0 {
            f.g.put_ext(id, Ext { nodes_invested: nodes, visits: 1, ..Ext::default() }).unwrap();
        }
    }
    for (i, s) in spec.iter().enumerate() {
        let mut es: Vec<Edge> = Vec::new();
        for (j, &t) in s.edges.iter().enumerate() {
            if t == i || (acyclic && t < i) || s.state == 9 || es.iter().any(|e| e.child.0 == t as u64) {
                continue;
            }
            es.push(Edge { child: PosId(t as u64), mv: mv_of(j) });
        }
        if !es.is_empty() {
            f.g.set_children(PosId(i as u64), &es).unwrap();
        }
        if !s.lines.is_empty() {
            let lines: Vec<serde_json::Value> = s
                .lines
                .iter()
                .map(|l| {
                    let head = if l.elsewhere || es.is_empty() { Move::new(7, 63, 0) } else { es[l.head % es.len()].mv };
                    let mut o = serde_json::Map::new();
                    match l.eval {
                        0 => {}
                        1 => {
                            o.insert("eval_cp".into(), serde_json::json!(l.cp as f64 + 0.5));
                        }
                        2 => {
                            o.insert("eval_cp".into(), serde_json::Value::Null);
                            o.insert("mate".into(), serde_json::json!(3));
                        }
                        _ => {
                            o.insert("eval_cp".into(), serde_json::json!(l.cp));
                        }
                    }
                    if l.by_pv {
                        o.insert("pv".into(), serde_json::json!([head.to_uci(), "a7a6"]));
                    } else {
                        o.insert("move".into(), serde_json::json!(head.to_uci()));
                    }
                    if l.prior {
                        o.insert("prior_pass".into(), serde_json::json!(true));
                    }
                    serde_json::Value::Object(o)
                })
                .collect();
            f.set_analysis(PosId(i as u64), &serde_json::Value::Array(lines).to_string());
        }
    }
    f
}

fn backed_cols(f: &Fixture) -> Vec<(i16, Move, u16, u64)> {
    (0..f.g.len())
        .map(|i| {
            let c = f.g.core(PosId(i));
            (c.backed_eval, c.backed_move, c.backed_plies, f.ext(PosId(i)).backed_nodes)
        })
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 400, .. ProptestConfig::default() })]

    /// The word holds what the text says (BKD-4.1), for every showcase.
    #[test]
    fn the_showcase_word_is_the_bound_of_the_text(spec in graph_spec()) {
        let f = build(&spec, true);
        for i in 0..f.g.len() {
            let id = PosId(i);
            let e = f.ext(id);
            if e.analysis.is_none() {
                prop_assert_eq!(e.showcase_word, NOT_DERIVED);
                continue;
            }
            let text = showcase_from_graph(&f.g, id);
            prop_assert_eq!(bound_of(e.showcase_word), Some(text.bound));
        }
    }

    /// The ascent ends in the same state, with the same purchases and
    /// events, whether it reads the words or the text (DAGs, no loop rules).
    #[test]
    fn the_ascent_is_the_same_with_the_words(spec in graph_spec()) {
        let words = build(&spec, true);
        let mut text = words.clone();
        text.forget_derived_words();
        let mut words = words;
        let all: Vec<PosId> = (0..words.g.len()).map(PosId).collect();
        let (rw, ew, tw) = words.ascent(&all);
        let (rt, et, tt) = text.ascent(&all);
        prop_assert_eq!(backed_cols(&words), backed_cols(&text));
        prop_assert_eq!(format!("{rw:?}"), format!("{rt:?}"));
        prop_assert_eq!(format!("{:?}", ew.events), format!("{:?}", et.events));
        prop_assert_eq!(format!("{:?}", tw.log), format!("{:?}", tt.log));
    }

    /// The same with cycles and v1's loop rules (LOOP-2.2 values a row on a
    /// line with the same showcase).
    #[test]
    fn the_ascent_with_the_loop_rules_is_the_same_with_the_words(spec in graph_spec()) {
        let words = build(&spec, false);
        let mut text = words.clone();
        text.forget_derived_words();
        let mut words = words;
        let all: Vec<PosId> = (0..words.g.len()).map(PosId).collect();
        let (rw, ew, tw) = words.ascent_loops(&all);
        let (rt, et, tt) = text.ascent_loops(&all);
        prop_assert_eq!(backed_cols(&words), backed_cols(&text));
        prop_assert_eq!(format!("{rw:?}"), format!("{rt:?}"));
        prop_assert_eq!(format!("{:?}", ew.events), format!("{:?}", et.events));
        prop_assert_eq!(format!("{:?}", tw.log), format!("{:?}", tt.log));
    }

    /// DTM-4.1 and the distance refresh (DTM-1.1, DTM-2.1) read the witness
    /// length from the word and its first move from the text: the same
    /// `(mate_in, best_move)` as reading the text everywhere.
    #[test]
    fn the_mate_distance_is_the_same_with_the_words(
        winner in any::<bool>(),
        black in any::<bool>(),
        line_len in 0usize..6,
        garbage in any::<bool>(),
        stored in proptest::option::of(1u16..12),
        best in 0usize..4,
        kids in proptest::collection::vec((0u8..4, proptest::option::of(0u16..12)), 0..4),
    ) {
        let mut f = Fixture::new();
        let mut c = Core::default();
        if black {
            c.flags |= F_BLACK_TO_MOVE;
        }
        let mover_wins = if black { Status::BlackWin } else { Status::WhiteWin };
        let status = if winner { mover_wins } else if black { Status::WhiteWin } else { Status::BlackWin };
        c.set_status(status, Closure::MatePv, Proof::Engine);
        c.mate_in = stored.unwrap_or(av2_model::record::NO_MATE);
        c.best_move = mv_of(best);
        let node = f.g.create(Key::of_canonical_fen("w0").fingerprint(), None, c).unwrap();
        let mut es = Vec::new();
        for (j, (st, m)) in kids.iter().enumerate() {
            let mut k = Core::default();
            if !black {
                k.flags |= F_BLACK_TO_MOVE;
            }
            let s = [Status::WhiteWin, Status::BlackWin, Status::Draw, Status::Unknown][*st as usize];
            if s != Status::Unknown {
                k.set_status(s, Closure::Minimax, Proof::Engine);
                k.mate_in = m.unwrap_or(av2_model::record::NO_MATE);
            }
            let id = f.g.create(Key::of_canonical_fen(&format!("w{}", j + 1)).fingerprint(), None, k).unwrap();
            es.push(Edge { child: id, mv: mv_of(j) });
        }
        if !es.is_empty() {
            f.g.set_children(node, &es).unwrap();
        }
        if line_len > 0 || garbage {
            let mut words: Vec<String> = (0..line_len).map(|j| mv_of(j + 1).to_uci()).collect();
            if garbage {
                words.insert(0, "zz".into());
            }
            f.set_won_line(node, &words.join(" "));
        }
        let mut text = f.clone();
        text.forget_derived_words();
        let e = f.ext(node);
        if !e.won_line.is_none() {
            prop_assert_eq!(witness_of(e.witness_word), Some(won_line(&f.g, node).plies));
        }
        let core = f.g.core(node);
        prop_assert_eq!(own_witness(&f.g, node, &core), own_witness(&text.g, node, &core));
        let kw = kids_by_move(&f.g, node, &mut Vec::new());
        let kt = kids_by_move(&text.g, node, &mut Vec::new());
        prop_assert_eq!(
            mate_distance_refresh(&f.g, node, &core, &kw, DtmOpts::default()),
            mate_distance_refresh(&text.g, node, &core, &kt, DtmOpts::default())
        );
    }
}

/// The random case that failed on 25-Dec-2026: a loop between a row with a
/// bound (1) and a Black row whose replies are searched (0).  With the word
/// not derived, BKD-3.5 settled floors the bound does not hold back, and the
/// loop rested on another value.
#[test]
fn a_loop_through_settled_floors_reads_the_same_bound() {
    let node = |black, expanded, eval, nodes, backed, edges, lines| NodeSpec { black, expanded, state: 0, eval, nodes, backed, edges, lines };
    let line = |eval, cp| Line { head: 0, elsewhere: false, eval, cp, prior: false, by_pv: false };
    let spec = vec![
        node(true, true, None, 0, None, vec![1, 2], vec![]),
        node(false, false, Some(-2), 2, Some(-64), vec![3, 4, 0], vec![line(0, 0), line(3, -2)]),
        node(false, false, Some(-1), 1, None, vec![5], vec![]),
        node(false, true, None, 0, None, vec![5], vec![]),
        node(false, false, None, 1, Some(0), vec![], vec![]),
        node(false, false, None, 0, None, vec![], vec![]),
    ];
    let mut words = build(&spec, false);
    let mut text = words.clone();
    text.forget_derived_words();
    let all: Vec<PosId> = (0..words.g.len()).map(PosId).collect();
    words.ascent_loops(&all);
    text.ascent_loops(&all);
    assert_eq!(backed_cols(&words), backed_cols(&text));
}

/// When the store derives the words: again when the blob reference changes
/// or the word is not derived, 0 without a blob or when it cannot be read.
#[test]
fn the_words_follow_their_blobs() {
    let blobs = |r: av2_model::BlobRef| match r.0 {
        1 => Some(br#"[{"move": "e2e4", "eval_cp": 30}, {"move": "d2d4", "eval_cp": 12}]"#.to_vec()),
        2 => Some(br#"[{"move": "e2e4", "eval_cp": 30}]"#.to_vec()),
        3 => Some(b"e7e5 d1h5 b8c6".to_vec()),
        _ => None,
    };
    let mut e = Ext { analysis: av2_model::BlobRef(1), won_line: av2_model::BlobRef(3), ..Ext::default() };
    derive_words(&mut e, &Ext::default(), &blobs);
    assert_eq!(bound_of(e.showcase_word), Some(Some(12)));
    assert_eq!(witness_of(e.witness_word), Some(3));
    // A new showcase with the old word copied along: derived again.
    let old = e;
    e.analysis = av2_model::BlobRef(2);
    derive_words(&mut e, &old, &blobs);
    assert_eq!(bound_of(e.showcase_word), Some(None), "one line bounds nothing");
    assert_eq!(witness_of(e.witness_word), Some(3), "the witness did not change");
    // A blob that cannot be read, and no blob.
    let old = e;
    e.analysis = av2_model::BlobRef(9);
    e.won_line = av2_model::BlobRef::NONE;
    derive_words(&mut e, &old, &blobs);
    assert_eq!((e.showcase_word, e.witness_word), (NOT_DERIVED, NOT_DERIVED));
    assert_eq!(showcase_word_of(b"not json"), av2_model::record::derived::NO_BOUND);
    assert_eq!(witness_of(witness_word_of(b"")), Some(0));
    assert_eq!(witness_of(witness_word_of(b"  ")), Some(0));
}
