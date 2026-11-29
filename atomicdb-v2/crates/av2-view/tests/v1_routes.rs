//! `test_opening_routes.py` (portable part): reading a line, validating it,
//! and where a link to an opening name goes, ported by rules-core.

use av2_model::key::Key;
use av2_model::{Core, GraphRead, GraphWrite};
use av2_store::mem::MemGraph;
use av2_view::openings::Catalog;
use av2_view::routes::{self, Declared, LineError};

const LESHA_SAN: &str = "1. Nf3 f6 2. Nc3 c6 3. e4 e6 4. Nb5 cxb5 5. Bb5 Nc6 6. d4";
const LESHA_ROUTE: [&str; 11] = ["g1f3", "f7f6", "b1c3", "c7c6", "e2e4", "e7e6", "c3b5", "c6b5", "f1b5", "b8c6", "d2d4"];
const LESHA_KEY: &str = "88c94030124a6276fa62c7266dd3351d9c857a87c7228229d236f53be8dc4e9b";
const OTHER_ROUTE: [&str; 11] = ["e2e4", "e7e6", "g1f3", "f7f6", "b1c3", "c7c6", "c3b5", "c6b5", "f1b5", "b8c6", "d2d4"];
const MODERN: &str = "Modern Defence";
const MODERN_ROUTE: [&str; 4] = ["g1f3", "f7f6", "e2e3", "g7g6"];
const MODERN_OTHER: [&str; 4] = ["e2e3", "g7g6", "g1f3", "f7f6"];

fn v(line: &[&str]) -> Vec<String> {
    line.iter().map(|s| s.to_string()).collect()
}

fn catalog() -> Catalog {
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../atomicdb/data/atomic_openings_v1.json");
    Catalog::load(&path).unwrap()
}

fn fen_of(route: &[&str]) -> String {
    let mut fen = av2_chess::start_fen();
    for u in route {
        fen = av2_chess::apply_move(&fen, u).unwrap();
    }
    av2_chess::canonical_fen(&fen)
}

fn key_of(route: &[&str]) -> String {
    av2_chess::key_of(&fen_of(route)).to_hex()
}

/// `_walk(route)`: every position of the route with its edges.
fn walk(g: &mut MemGraph, route: &[&str]) {
    let mut fen = av2_chess::start_fen();
    let mut node = node_of(g, &fen);
    for u in route {
        fen = av2_chess::canonical_fen(&av2_chess::apply_move(&fen, u).unwrap());
        let c = node_of(g, &fen);
        let mut e = Vec::new();
        g.children(node, &mut e);
        let mv = av2_model::Move::parse(u).unwrap();
        if !e.iter().any(|x| x.mv == mv) {
            e.push(av2_model::Edge { child: c, mv });
            g.set_children(node, &e).unwrap();
        }
        node = c;
    }
}

fn node_of(g: &mut MemGraph, fen: &str) -> av2_model::PosId {
    let fp = Key::of_canonical_fen(fen).fingerprint();
    g.lookup(&fp).unwrap_or_else(|| g.create(fp, Some(fen), Core::default()).unwrap())
}

fn message(r: Result<impl std::fmt::Debug, LineError>) -> String {
    r.expect_err("a refusal").0
}

// ------------------------------------------------------------ ParseAndValidateTests

/// test_opening_routes.py::ParseAndValidateTests::test_san_uci_and_links_read_the_same_line
#[test]
fn san_uci_and_links_read_the_same_line() {
    for raw in [
        LESHA_SAN.to_string(),
        LESHA_ROUTE.join(","),
        LESHA_ROUTE.join(" "),
        "Nf3 f6 Nc3 c6 e4 e6 Nb5 cxb5 Bb5 Nc6 d4".to_string(),
        format!("https://example.org/atomicdb/explore/{LESHA_KEY}/?play={}", LESHA_ROUTE.join(",")),
    ] {
        assert_eq!(routes::parse(&raw).unwrap(), v(&LESHA_ROUTE), "{raw}");
    }
}

/// test_opening_routes.py::ParseAndValidateTests::test_an_empty_text_is_no_line
#[test]
fn an_empty_text_is_no_line() {
    assert_eq!(routes::parse("  ").unwrap(), Vec::<String>::new());
}

/// test_opening_routes.py::ParseAndValidateTests::test_an_illegal_san_move_is_named
#[test]
fn an_illegal_san_move_is_named() {
    let m = message(routes::parse("1. Nf3 f6 2. Qh5"));
    assert!(m.contains("move 2 for White (\"Qh5\")"), "{m}");
}

/// test_opening_routes.py::ParseAndValidateTests::test_a_fen_header_is_refused
#[test]
fn a_fen_header_is_refused() {
    assert!(routes::parse("[FEN \"8/8/8/8/8/8/8/8 w - - 0 1\"] 1. e4").is_err());
}

/// test_opening_routes.py::ParseAndValidateTests::test_the_line_has_to_end_on_the_position
#[test]
fn the_line_has_to_end_on_the_position() {
    let (_fens, keys) = routes::validate(&v(&LESHA_ROUTE), Some(LESHA_KEY)).unwrap();
    assert_eq!(keys.last().unwrap(), LESHA_KEY);
    assert_eq!(routes::validate(&v(&OTHER_ROUTE), Some(LESHA_KEY)).unwrap().1.last().unwrap(), LESHA_KEY);
    assert!(message(routes::validate(&v(&LESHA_ROUTE[..10]), Some(LESHA_KEY))).contains("does not end"));
}

/// test_opening_routes.py::ParseAndValidateTests::test_illegal_repeating_and_long_lines_are_refused
#[test]
fn illegal_repeating_and_long_lines_are_refused() {
    for (line, why) in [
        (vec!["g1f3", "f7f6", "e2e5"], "not a legal"),
        (vec!["g1f3", "g8f6", "f3g1", "f6g8"], "repeats"),
        (vec!["g1f3", "g8f6", "f3g1", "f6g8", "g1f3"], "repeats"),
        (vec![], "no moves"),
    ] {
        let m = message(routes::validate(&v(&line), None));
        assert!(m.contains(why), "{line:?}: {m}");
    }
    let long = vec!["a2a3".to_string(); routes::MAX_PLIES + 1];
    assert!(message(routes::validate(&long, None)).contains("at most"));
}

// ------------------------------------------------------------ NameLinkTests

/// test_opening_routes.py::NameLinkTests::test_the_default_is_the_catalogue_line_then_nothing
#[test]
fn the_default_is_the_catalogue_line_then_nothing() {
    let cat = catalog();
    let modern_key = key_of(&MODERN_ROUTE);
    let none = Declared::new();
    assert_eq!(routes::name_url(&modern_key, &cat, &none), format!("/atomicdb/explore/{modern_key}/?play={}", MODERN_ROUTE.join(",")));
    assert_eq!(routes::name_url(LESHA_KEY, &cat, &none), format!("/atomicdb/explore/{LESHA_KEY}/"));
}

/// test_opening_routes.py::NameLinkTests::test_the_declared_line_wins
#[test]
fn the_declared_line_wins() {
    let cat = catalog();
    let modern_key = key_of(&MODERN_ROUTE);
    let mut declared = Declared::new();
    assert_eq!(routes::set_route(&mut declared, &modern_key, &v(&MODERN_OTHER)).unwrap(), "set");
    assert_eq!(routes::name_url(&modern_key, &cat, &declared), format!("/atomicdb/explore/{modern_key}/?play={}", MODERN_OTHER.join(",")));
}

/// test_opening_routes.py::NameLinkTests::test_a_catalogue_line_only_where_the_tree_can_open_it
#[test]
fn a_catalogue_line_only_where_the_tree_can_open_it() {
    let cat = catalog();
    let key = key_of(&MODERN_ROUTE);
    assert_eq!(cat.names.get(&key).map(String::as_str), Some(MODERN));
    let pairs = vec![(key.clone(), v(&MODERN_ROUTE))];
    let mut g = MemGraph::new();
    assert!(routes::openable(&g, &pairs).is_empty());
    walk(&mut g, &MODERN_ROUTE);
    assert_eq!(routes::openable(&g, &pairs).into_iter().collect::<Vec<_>>(), vec![(key, v(&MODERN_ROUTE))]);
    // A line that ends elsewhere is never kept.
    assert!(routes::openable(&g, &[(LESHA_KEY.to_string(), v(&MODERN_ROUTE))]).is_empty());
}
