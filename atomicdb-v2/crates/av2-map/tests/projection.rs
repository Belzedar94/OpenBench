//! Ports of v1's portable map tests: `test_conquest_map.py`
//! (`DisplayTreeProjectionTests`, `SnapshotArtifactTests`, the API half of
//! `ConquestMapCommandAndApiTests`), `test_conquest_map_cache.py`
//! (`BoundedBuildTests`) and `test_headline_value.py`
//! (`MapInspectorPrecedenceTests`, and the map line of
//! `test_one_node_quotes_one_number_on_every_surface`).  Each test names
//! its v1 original.

mod common;

use av2_map::api::{MAX_API_BYTES, map_api};
use av2_map::build::{BuildOptions, EdgeRow, PositionRow, TaskState, build_from_source, build_snapshot_data, position_utility};
use av2_map::render::{MAX_DEPTH, MAX_WORK_ITEMS, MapCatalog, MapOpenings, Weight, render_map};
use av2_map::snapshot::*;
use av2_model::{Closure, Proof, Status};
use av2_view::json::Json;
use av2_view::openings::Catalog;
use common::{Source, catalog_path, tmp, to_store};
use flate2::read::GzDecoder;
use std::collections::HashMap;
use std::io::Read;

const CLOCK: &str = "2026-11-28T12:00:00.000000Z";

fn key(n: u64) -> Key32 {
    parse_key(&format!("{n:064x}")).unwrap()
}

fn hx(k: &Key32) -> String {
    key_hex(k)
}

fn start_fen() -> String {
    av2_chess::start_fen()
}

/// `_row(key, ...)`.
fn row(k: Key32) -> PositionRow {
    PositionRow::new(k, &start_fen())
}

fn row_eval(k: Key32, eval: i64, nodes: u64) -> PositionRow {
    PositionRow { eval_cp: Some(eval), nodes_invested: nodes, ..row(k) }
}

fn e(p: Key32, c: Key32, uci: &str) -> EdgeRow {
    EdgeRow { parent: p, child: c, uci: uci.into() }
}

fn san_marker(_fen: &str, uci: &str) -> String {
    format!("SAN-{uci}")
}

fn build(
    rows: &[PositionRow],
    edges: &[EdgeRow],
    tasks: &[(Key32, TaskState)],
    root: Key32,
    prior: Option<&Snapshot>,
) -> Result<Snapshot, SnapshotError> {
    build_snapshot_data(
        rows,
        edges,
        tasks,
        &BuildOptions { prior, root_key: root, generated_at: CLOCK.into(), projection: None, san: &san_marker },
    )
}

fn node<'a>(s: &'a Snapshot, k: &Key32) -> &'a Node {
    s.node(s.find(k).unwrap())
}

fn parent_key(s: &Snapshot, k: &Key32) -> Option<Key32> {
    node(s, k).parent.map(|p| s.node(p).key)
}

/// An empty catalogue (no names) with the committed catalogue's identity.
fn no_names() -> (Catalog, String) {
    let sha = MapCatalog::load(&catalog_path()).map(|c| c.sha256).unwrap_or_default();
    (Catalog::default(), sha)
}

fn render(s: &Snapshot, root: &Key32, weight: Weight, limit: usize, depth: u32, names: &Catalog, sha: &str) -> Json {
    let o = MapOpenings { names, catalog_sha256: sha };
    render_map(s, s.find(root).unwrap(), weight, limit, depth, &o).unwrap()
}

fn get<'a>(j: &'a Json, path: &[&str]) -> &'a Json {
    path.iter().fold(j, |j, p| j.get(p).unwrap_or_else(|| panic!("no {p}")))
}

fn keys_of(j: &Json) -> Vec<String> {
    j.as_array().unwrap().iter().map(|x| x.get("key").unwrap().as_str().unwrap().to_string()).collect()
}

// ------------------------------------------------- DisplayTreeProjectionTests

fn diamond(prior: Option<&Snapshot>, reverse: bool) -> (Snapshot, [Key32; 4]) {
    let (root, left, right, joined) = (key(1), key(2), key(3), key(4));
    let mut rows = vec![row_eval(root, 0, 10), row_eval(left, 20, 20), row_eval(right, -20, 30), row_eval(joined, 10, 40)];
    let mut edges =
        vec![e(root, left, "a1a2"), e(root, right, "b1b2"), e(left, joined, "a2a3"), e(right, joined, "c2c3"), e(joined, root, "d2d3")];
    if reverse {
        rows.reverse();
        edges.reverse();
    }
    (build(&rows, &edges, &[], root, prior).unwrap(), [root, left, right, joined])
}

#[test]
fn test_cycle_terminates_and_transposition_is_attributed_once() {
    let (s, [root, left, _right, joined]) = diamond(None, false);
    assert_eq!(s.nodes.len(), 4);
    assert_eq!(parent_key(&s, &joined), Some(left));
    assert_eq!(node(&s, &joined).incoming, 2);
    assert_eq!(node(&s, &joined).alternate, 1);
    assert_eq!(node(&s, &root).incoming, 1);
    assert_eq!(node(&s, &root).alternate, 1);
    assert_eq!(node(&s, &root).m.get(M_POSITIONS), 4);
    assert_eq!(node(&s, &root).m.get(M_NODES), 100);
    let child_positions: u64 = node(&s, &root).children.iter().map(|&c| s.node(c).m.get(M_POSITIONS)).sum();
    assert_eq!(child_positions + 1, node(&s, &root).m.get(M_POSITIONS));
    s.validate().unwrap();
}

#[test]
fn test_projection_is_deterministic_for_reordered_bulk_reads() {
    let (first, _) = diamond(None, false);
    let (second, _) = diamond(None, true);
    assert_eq!(first.to_canonical_vec(), second.to_canonical_vec());
}

#[test]
fn test_existing_valid_display_parent_remains_stable() {
    let (mut initial, [_root, _left, right, joined]) = diamond(None, false);
    let j = initial.find(&joined).unwrap();
    initial.nodes[j as usize].parent = initial.find(&right);
    let (stable, _) = diamond(Some(&initial), false);
    assert_eq!(parent_key(&stable, &joined), Some(right));
}

#[test]
fn test_invalid_old_parent_is_ignored() {
    let (mut prior, [_root, left, _right, joined]) = diamond(None, false);
    // The prior's parent is a key the rebuild does not have (`_key(99)`).
    let mut stranger = prior.node(0).clone();
    stranger.key = key(99);
    stranger.parent = None;
    stranger.children = vec![];
    prior.nodes.push(stranger);
    let n = prior.nodes.len() as u32 - 1;
    prior.index.insert(key(99), n);
    let j = prior.find(&joined).unwrap();
    prior.nodes[j as usize].parent = Some(n);
    let (rebuilt, _) = diamond(Some(&prior), false);
    assert_eq!(parent_key(&rebuilt, &joined), Some(left));
}

#[test]
fn test_relevant_frontier_excludes_historical_tombstones() {
    let (root, child) = (key(10), key(11));
    let s = build(&[row(root), PositionRow { priority: -1e9, ..row(child) }], &[e(root, child, "a2a3")], &[], root, None).unwrap();
    let m = &node(&s, &root).m;
    assert_eq!(m.get(M_UNKNOWN), 2);
    assert_eq!(m.get(M_FRONTIER), 1);
    assert_eq!(m.get(M_HISTORICAL), 1);
}

#[test]
fn test_non_finite_database_metrics_fail_closed() {
    let k = key(12);
    assert!(build(&[PositionRow { time_invested: f64::NAN, ..row(k) }], &[], &[], k, None).is_err());
    assert!(build(&[PositionRow { priority: f64::INFINITY, ..row(k) }], &[], &[], k, None).is_err());
}

#[test]
fn test_render_is_bounded_and_keeps_full_line_from_start() {
    let (s, [root, left, right, joined]) = diamond(None, false);
    let (names, sha) = no_names();
    let d = render(&s, &left, Weight::Explored, 2, 8, &names, &sha);
    assert_eq!(get(&d, &["schema"]).as_str(), Some("atomicdb.map.v1"));
    assert!(get(&d, &["marks"]).as_int().unwrap() <= 2);
    assert_eq!(get(&d, &["snapshot", "start_key"]).as_str(), Some(hx(&root).as_str()));
    assert_eq!(get(&d, &["request", "root"]).as_str(), Some(hx(&left).as_str()));
    assert_eq!(get(&d, &["root", "line_san"]).as_str(), Some("1. SAN-a1a2"));
    assert_eq!(get(&d, &["root", "line_uci"]), &Json::Arr(vec![Json::str("a1a2")]));
    assert_eq!(keys_of(get(&d, &["lineage", "positions"])), vec![hx(&root), hx(&left)]);
    assert_eq!(get(&d, &["lineage", "line_san"]).as_str(), Some("1. SAN-a1a2"));
    assert_eq!(keys_of(get(&d, &["first_moves"])), vec![hx(&left), hx(&right)]);
    assert!(get(&d, &["first_moves"]).as_array().unwrap()[0].get("children").is_none());
    assert_eq!(get(&d, &["root", "children"]).as_array().unwrap()[0].get("key").unwrap().as_str(), Some(hx(&joined).as_str()));
    assert!(get(&d, &["root"]).get("metrics").is_some());
    assert!(get(&d, &["root"]).get("transpositions").is_some());
}

#[test]
fn test_depth_limit_marks_node_as_zoomable_and_truncated() {
    let (s, [root, ..]) = diamond(None, false);
    let (names, sha) = no_names();
    let d = render(&s, &root, Weight::Frontier, 600, 1, &names, &sha);
    assert_eq!(get(&d, &["marks"]).as_int(), Some(3));
    let mut zoomable = 0;
    for child in get(&d, &["root", "children"]).as_array().unwrap() {
        if child.get("zoomable") == Some(&Json::Bool(true)) {
            zoomable += 1;
            assert_eq!(child.get("truncated"), Some(&Json::Bool(true)));
            assert!(child.get("hidden_children").unwrap().as_int().unwrap() > 0);
        }
    }
    assert_eq!(zoomable, 1);
}

#[test]
fn test_render_inherits_last_exact_opening_until_replaced() {
    let keys: Vec<Key32> = (20..24).map(key).collect();
    let edges = [e(keys[0], keys[1], "a1a2"), e(keys[1], keys[2], "a2a3"), e(keys[2], keys[3], "a3a4")];
    let rows: Vec<PositionRow> = keys.iter().map(|k| row(*k)).collect();
    let s = build(&rows, &edges, &[], keys[0], None).unwrap();
    let mut names = Catalog::default();
    names.names.insert(hx(&keys[1]), "First Opening".into());
    names.names.insert(hx(&keys[3]), "Replacement Opening".into());
    let (_, sha) = no_names();
    let d = render(&s, &keys[0], Weight::Frontier, 10, 8, &names, &sha);
    assert_eq!(get(&d, &["snapshot", "opening_catalog_sha256"]).as_str(), Some(sha.as_str()));
    let opening = |name: &str, exact: bool, ply: i64| {
        Json::Obj(vec![("name".into(), Json::str(name)), ("exact".into(), Json::Bool(exact)), ("matched_ply".into(), Json::Int(ply))])
    };
    let first_move = &get(&d, &["first_moves"]).as_array().unwrap()[0];
    assert_eq!(first_move.get("opening"), Some(&opening("First Opening", true, 1)));
    let first = &get(&d, &["root", "children"]).as_array().unwrap()[0];
    assert_eq!(first.get("opening"), first_move.get("opening"));
    let continuation = &first.get("children").unwrap().as_array().unwrap()[0];
    assert_eq!(continuation.get("opening"), Some(&opening("First Opening", false, 1)));
    let replacement = &continuation.get("children").unwrap().as_array().unwrap()[0];
    assert_eq!(replacement.get("opening"), Some(&opening("Replacement Opening", true, 3)));
    // A hidden name reads as unnamed (`community_names.hidden_keys`).
    names.hidden.insert(hx(&keys[3]));
    let d = render(&s, &keys[0], Weight::Frontier, 10, 8, &names, &sha);
    let r = &get(&d, &["root", "children"]).as_array().unwrap()[0].get("children").unwrap().as_array().unwrap()[0]
        .get("children")
        .unwrap()
        .as_array()
        .unwrap()[0];
    assert_eq!(r.get("opening"), Some(&opening("First Opening", false, 1)));
}

#[test]
fn test_global_work_items_include_exact_tasks_outside_visible_marks() {
    let (root, queued, intermediate, active) = (key(30), key(31), key(32), key(33));
    let rows: Vec<PositionRow> = [root, queued, intermediate, active].iter().map(|k| row(*k)).collect();
    let edges = [e(root, queued, "a1a2"), e(root, intermediate, "b1b2"), e(intermediate, active, "b2b3")];
    let tasks = [(queued, TaskState::Pending), (active, TaskState::Leased)];
    let s = build(&rows, &edges, &tasks, root, None).unwrap();
    let work: Vec<Key32> = s.meta.work.as_ref().unwrap().iter().map(|&i| s.node(i).key).collect();
    assert_eq!(work.len(), 2);
    assert!(work.contains(&queued) && work.contains(&active));
    let (names, sha) = no_names();
    let d = render(&s, &root, Weight::Frontier, 1, 1, &names, &sha);
    assert_eq!(get(&d, &["marks"]).as_int(), Some(1));
    assert_eq!(get(&d, &["root", "children"]), &Json::Arr(vec![]));
    assert_eq!(get(&d, &["work_items_total"]).as_int(), Some(2));
    assert_eq!(get(&d, &["work_items_truncated"]), &Json::Bool(false));
    assert_eq!(keys_of(get(&d, &["work_items"])), vec![hx(&active), hx(&queued)]);
    let item = &get(&d, &["work_items"]).as_array().unwrap()[0];
    assert_eq!(get(item, &["line_san"]).as_str(), Some("1. SAN-b1b2 SAN-b2b3"));
    assert_eq!(get(item, &["line_uci"]), &Json::Arr(vec![Json::str("b1b2"), Json::str("b2b3")]));
    assert_eq!(get(item, &["work", "exact_state"]).as_str(), Some("active"));
    assert_eq!(get(item, &["work", "own_active"]).as_int(), Some(1));
    assert_eq!(get(item, &["work", "descendant_active"]).as_int(), Some(0));
    assert_eq!(get(&d, &["root", "work", "exact_state"]).as_str(), Some("idle"));
    for (f, v) in [("subtree_active", 1), ("subtree_queued", 1), ("descendant_active", 1), ("descendant_queued", 1)] {
        assert_eq!(get(&d, &["root", "work", f]).as_int(), Some(v), "{f}");
    }
    // A pre-index artifact (no `work_keys`) validates and renders the same.
    let mut legacy = s.clone();
    legacy.meta.raw.retain(|(k, _)| k != "work_keys");
    legacy.meta.work = None;
    legacy.seal();
    legacy.validate().unwrap();
    let d = render(&legacy, &root, Weight::Frontier, 1, 1, &names, &sha);
    assert_eq!(keys_of(get(&d, &["work_items"])), vec![hx(&active), hx(&queued)]);
}

#[test]
fn test_work_index_is_validated_and_work_items_are_bounded() {
    let root = key(40);
    let children: Vec<Key32> = (41..41 + MAX_WORK_ITEMS as u64 + 2).map(key).collect();
    let mut rows = vec![row(root)];
    rows.extend(children.iter().map(|k| row(*k)));
    let edges: Vec<EdgeRow> = children.iter().enumerate().map(|(i, k)| e(root, *k, &format!("a1a{}", i % 8 + 1))).collect();
    let tasks: Vec<(Key32, TaskState)> =
        children.iter().enumerate().map(|(i, k)| (*k, if i % 2 == 0 { TaskState::Leased } else { TaskState::Pending })).collect();
    let s = build(&rows, &edges, &tasks, root, None).unwrap();
    let (names, sha) = no_names();
    let d = render(&s, &root, Weight::Frontier, 1, 16, &names, &sha);
    assert_eq!(get(&d, &["work_items"]).as_array().unwrap().len(), MAX_WORK_ITEMS);
    assert_eq!(get(&d, &["work_items_total"]).as_int(), Some(children.len() as i64));
    assert_eq!(get(&d, &["work_items_truncated"]), &Json::Bool(true));

    let mut mismatched = s.clone();
    let short: Vec<Json> = children[..children.len() - 1].iter().map(|k| Json::str(hx(k))).collect();
    for (k, v) in mismatched.meta.raw.iter_mut() {
        if k == "work_keys" {
            *v = Json::Arr(short.clone());
        }
    }
    mismatched.meta.work = Some(children[..children.len() - 1].iter().map(|k| s.find(k).unwrap()).collect());
    mismatched.seal();
    assert_eq!(mismatched.validate(), Err(SnapshotError("exact work index mismatch".into())));
}

#[test]
fn test_direct_10k_deep_root_materialises_line_once() {
    let count = 10_000u64;
    let rows: Vec<PositionRow> = (1..=count).map(|i| row(key(i))).collect();
    let edges: Vec<EdgeRow> = (1..count).map(|i| e(key(i), key(i + 1), "a1a2")).collect();
    let s = build_snapshot_data(
        &rows,
        &edges,
        &[],
        &BuildOptions { prior: None, root_key: key(1), generated_at: CLOCK.into(), projection: None, san: &|_, _| "a2".into() },
    )
    .unwrap();
    let (names, sha) = no_names();
    let started = std::time::Instant::now();
    let d = render(&s, &key(count), Weight::Frontier, 1, 1, &names, &sha);
    let elapsed = started.elapsed();
    assert_eq!(get(&d, &["marks"]).as_int(), Some(1));
    assert_eq!(get(&d, &["root", "line_uci"]).as_array().unwrap().len() as u64, count - 1);
    assert_eq!(get(&d, &["lineage", "positions"]).as_array().unwrap().len() as u64, count);
    assert!(get(&d, &["root", "line_san"]).as_str().unwrap().starts_with("1. a2 a2"));
    assert!(elapsed.as_secs_f64() < 1.0, "{elapsed:?}");
}

#[test]
fn chains_of_100k_build_and_render_bounded() {
    // ConquestMapScaleGateTests.test_synthetic_100k_chain_build_and_bounded_render
    let count = 100_000u64;
    let rows: Vec<PositionRow> = (1..=count).map(|i| row(key(i))).collect();
    let edges: Vec<EdgeRow> = (1..count).map(|i| e(key(i), key(i + 1), "a1a2")).collect();
    let s = build_snapshot_data(
        &rows,
        &edges,
        &[],
        &BuildOptions { prior: None, root_key: key(1), generated_at: CLOCK.into(), projection: None, san: &|_, _| "a2".into() },
    )
    .unwrap();
    assert_eq!(s.meta.positions, count);
    s.validate().unwrap();
    let (names, sha) = no_names();
    let d = render(&s, &key(1), Weight::Frontier, 600, MAX_DEPTH, &names, &sha);
    assert!(get(&d, &["marks"]).as_int().unwrap() <= 600);
}

// ------------------------------------------------- SnapshotArtifactTests

fn one_node() -> Snapshot {
    build(&[row(key(20))], &[], &[], key(20), None).unwrap()
}

#[test]
fn test_atomic_publication_and_content_authentication() {
    let dir = tmp("publish");
    let path = dir.join("map.json.gz");
    let s = one_node();
    s.publish(&path).unwrap();
    assert_eq!(Snapshot::read_artifact(&path).unwrap().to_canonical_vec(), s.to_canonical_vec());
    assert!(!std::fs::read_dir(&dir).unwrap().any(|e| e.unwrap().path().extension().is_some_and(|x| x == "tmp")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_failed_replace_preserves_previous_snapshot() {
    let dir = tmp("replace");
    let path = dir.join("map.json.gz");
    let s = one_node();
    s.publish(&path).unwrap();
    let previous = std::fs::read(&path).unwrap();
    // A rename onto a directory fails: the published file is untouched.
    let blocked = dir.join("blocked.json.gz");
    std::fs::create_dir_all(blocked.join("x")).unwrap();
    assert!(s.publish(&blocked).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), previous);
    assert!(!std::fs::read_dir(&dir).unwrap().any(|e| e.unwrap().path().extension().is_some_and(|x| x == "tmp")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_corrupt_or_tampered_artifact_fails_closed() {
    let dir = tmp("tamper");
    let path = dir.join("map.json.gz");
    one_node().publish(&path).unwrap();
    let mut text = String::new();
    GzDecoder::new(&std::fs::read(&path).unwrap()[..]).read_to_string(&mut text).unwrap();
    let tampered = text.replace("\"s\":\"UNKNOWN\"", "\"s\":\"WHITE_WIN\"");
    assert_ne!(tampered, text);
    std::fs::write(&path, av2_map::api::gzip(tampered.as_bytes())).unwrap();
    assert!(Snapshot::read_artifact(&path).is_err());
    std::fs::write(&path, b"not gzip").unwrap();
    assert_eq!(Snapshot::read_artifact(&path), Err(SnapshotError("cannot read snapshot".into())));
    assert!(Snapshot::read_artifact(&dir.join("missing.json.gz")).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_rehashed_non_additive_aggregate_still_fails_closed() {
    let mut s = one_node();
    s.nodes[0].m.c[M_POSITIONS] += 1;
    s.seal();
    assert!(s.validate().is_err());
}

#[test]
fn test_rehashed_non_additive_work_aggregates_fail_closed() {
    for (index, label) in [(M_ACTIVE, "active"), (M_QUEUED, "queued")] {
        let mut s = one_node();
        s.nodes[0].m.c[index] += 1;
        s.seal();
        assert_eq!(s.validate(), Err(SnapshotError(format!("{label} work aggregate is not additive"))));
    }
}

#[test]
fn test_rehashed_orphan_node_still_fails_closed() {
    let (root, child) = (key(30), key(31));
    let mut s = build(&[row(root), row(child)], &[e(root, child, "a2a3")], &[], root, None).unwrap();
    let r = s.find(&root).unwrap();
    s.nodes[r as usize].children.clear();
    s.seal();
    assert!(s.validate().is_err());
}

#[test]
fn test_artifacts_from_before_solve_still_validate() {
    // BoundedBuildTests: a 23-column artifact keeps its identity and reads
    // as having no SOLVE closures.
    let (s, [root, ..]) = diamond(None, false);
    let mut legacy = s.clone();
    for n in &mut legacy.nodes {
        n.m.cols = LEGACY_METRIC_COLUMNS as u8;
        n.m.c[M_SOLVE] = 0;
    }
    legacy.seal();
    let back = Snapshot::parse(&legacy.to_canonical_vec()).unwrap();
    assert_eq!(back.id(), legacy.id());
    let (names, sha) = no_names();
    let d = render(&back, &root, Weight::Frontier, 600, 16, &names, &sha);
    assert_eq!(get(&d, &["root", "metrics", "closure", "SOLVE"]).as_int(), Some(0));
}

#[test]
fn test_solve_closures_are_published_and_counted() {
    let (root, child) = (key(50), key(51));
    let rows = [row(root), PositionRow { status: Status::WhiteWin, closure: Closure::Solve, proof: Proof::AndOr, ..row(child) }];
    let s = build(&rows, &[e(root, child, "d2d4")], &[], root, None).unwrap();
    assert_eq!(node(&s, &child).closure, Closure::Solve);
    assert_eq!(node(&s, &root).m.cols as usize, METRIC_COLUMNS);
    assert_eq!(node(&s, &root).m.get(M_SOLVE), 1);
    let (names, sha) = no_names();
    let d = render(&s, &root, Weight::Frontier, 600, 16, &names, &sha);
    assert_eq!(get(&d, &["root", "metrics", "closure", "SOLVE"]).as_int(), Some(1));
}

// ------------------------------------------- MapInspectorPrecedenceTests

#[test]
fn test_the_display_field_walks_the_three_rungs() {
    let (root, proven, drifted, plain) = (key(1), key(2), key(3), key(4));
    let rows = [
        PositionRow { eval_cp: Some(10), backed_eval: Some(25), ..row(root) },
        PositionRow { eval_cp: Some(370), backed_eval: Some(420), status: Status::WhiteWin, ..row(proven) },
        PositionRow { eval_cp: Some(370), backed_eval: Some(436), ..row(drifted) },
        PositionRow { eval_cp: Some(30), ..row(plain) },
    ];
    let edges = [e(root, proven, "a1a2"), e(root, drifted, "b1b2"), e(root, plain, "c1c2")];
    let s = build(&rows, &edges, &[], root, None).unwrap();
    assert_eq!(node(&s, &proven).eval, Some(10_000));
    assert_eq!(node(&s, &drifted).eval, Some(436));
    assert_eq!(node(&s, &plain).eval, Some(30));
    assert_eq!(node(&s, &root).eval, Some(25));
}

#[test]
fn test_the_regret_arithmetic_still_measures_with_the_raw_eval() {
    // `_position_utility({'status': 'UNKNOWN', 'eval_cp': 370, 'backed_eval': 436})`
    assert_eq!(position_utility(Status::Unknown, Some(370)), Some(370));
}

// --------------------------------------------- built from a real store

/// root -> {d2d4, e2e3, g1f3}; e2e3 -> {d7d5, e7e5}; g1f3 -> {e7e6, g8f6}
/// (`test_conquest_map_cache._MapFixture`), searched 100 / 0, 80, 50.
struct Fixture {
    store: av2_store::Store,
    ids: HashMap<Key32, av2_model::PosId>,
    keys: HashMap<&'static str, Key32>,
    dir: std::path::PathBuf,
}

fn store_fixture(name: &str, tweak: &dyn Fn(&str, &mut PositionRow)) -> Fixture {
    let start = start_fen();
    let mk = |fen: &str, nodes: u64, label: &str| {
        let mut r = PositionRow { nodes_invested: nodes, ..PositionRow::new(av2_model::Key::of_canonical_fen(fen).0, fen) };
        tweak(label, &mut r);
        r
    };
    let mut rows = vec![mk(&start, 100, "root")];
    let mut edges = Vec::new();
    let mut keys = HashMap::new();
    keys.insert("root", rows[0].key);
    for (mv, nodes) in [("d2d4", 0), ("e2e3", 80), ("g1f3", 50)] {
        let fen = av2_chess::apply_move(&start, mv).unwrap();
        let r = mk(&fen, nodes, mv);
        edges.push((rows[0].key, r.key, mv.to_string()));
        keys.insert(mv, r.key);
        for (p, kids) in [("e2e3", ["d7d5", "e7e5"]), ("g1f3", ["e7e6", "g8f6"])] {
            if p != mv {
                continue;
            }
            for k in kids {
                let gfen = av2_chess::apply_move(&fen, k).unwrap();
                let g = mk(&gfen, 0, k);
                edges.push((r.key, g.key, k.to_string()));
                keys.insert(k, g.key);
                rows.push(g);
            }
        }
        rows.push(r);
    }
    let dir = tmp(name);
    let (store, ids) = to_store(&dir, &rows, &edges);
    Fixture { store, ids, keys, dir }
}

impl Fixture {
    fn build(&self, budget: u64, tasks: &HashMap<av2_model::PosId, (u64, u64)>, prior: Option<&Snapshot>) -> Snapshot {
        let priority = HashMap::new();
        self.store.reader().read(|g| build_from_source(&Source { g, priority: &priority, tasks }, prior, CLOCK, budget).unwrap())
    }
    fn close(self) {
        self.store.close().unwrap();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn test_unbounded_budget_reads_the_whole_reachable_tree() {
    let f = store_fixture("unbounded", &|_, _| {});
    let s = f.build(600_000, &HashMap::new(), None);
    assert_eq!(s.meta.positions, 8);
    assert_eq!(s.meta.get("projection").unwrap().get("complete"), Some(&Json::Bool(true)));
    s.validate().unwrap();
    f.close();
}

#[test]
fn test_budget_reads_heaviest_parent_first_and_children_all_or_none() {
    let f = store_fixture("budget", &|_, _| {});
    let s = f.build(6, &HashMap::new(), None);
    assert_eq!(s.meta.positions, 6);
    let p = s.meta.get("projection").unwrap();
    assert_eq!(av2_map::canon::to_vec(p), br#"{"complete":false,"max_positions":6,"parents_read":2}"#);
    for k in ["d7d5", "e7e5"] {
        assert!(s.find(&f.keys[k]).is_some(), "{k}");
    }
    for k in ["e7e6", "g8f6"] {
        assert!(s.find(&f.keys[k]).is_none(), "{k}");
    }
    assert_eq!(node(&s, &f.keys["root"]).m.get(M_POSITIONS), 6);
    f.close();
}

#[test]
fn test_bounded_build_reads_no_more_rows_than_its_budget() {
    let f = store_fixture("rows", &|_, _| {});
    let root = f.ids[&f.keys["root"]];
    let priority = HashMap::new();
    let tasks = HashMap::new();
    let slice =
        f.store.reader().read(|g| av2_map::build::bounded_rows(&Source { g, priority: &priority, tasks: &tasks }, 4, root).unwrap());
    assert!(slice.rows.len() <= 4);
    f.close();
}

#[test]
fn test_open_tasks_are_counted_only_inside_the_slice() {
    let f = store_fixture("tasks", &|_, _| {});
    let mut tasks = HashMap::new();
    tasks.insert(f.ids[&f.keys["e2e3"]], (0, 1));
    tasks.insert(f.ids[&f.keys["g8f6"]], (1, 0));
    let s = f.build(6, &tasks, None);
    let m = &node(&s, &f.keys["root"]).m;
    assert_eq!(m.get(M_QUEUED), 1);
    assert_eq!(m.get(M_ACTIVE), 0);
    f.close();
}

#[test]
fn test_rebuild_reuses_the_san_of_unchanged_display_edges() {
    let f = store_fixture("san", &|_, _| {});
    let first = f.build(600_000, &HashMap::new(), None);
    assert_eq!(node(&first, &f.keys["g1f3"]).san.as_deref(), Some("Nf3"));
    // A prior whose SAN of the g1f3 edge is a marker: the rebuild takes it.
    // (The marker carries a check mark: a prior with none anywhere predates
    // check marks and is not reused, see the next test.)
    let mut prior = first.clone();
    let i = prior.find(&f.keys["g1f3"]).unwrap();
    prior.nodes[i as usize].san = Some("PRIOR+".into());
    let second = f.build(600_000, &HashMap::new(), Some(&prior));
    assert_eq!(node(&second, &f.keys["g1f3"]).san.as_deref(), Some("PRIOR+"));
    assert_eq!(node(&second, &f.keys["e2e3"]).san.as_deref(), Some("e3"));
    f.close();
}

#[test]
fn test_a_prior_without_check_marks_is_not_reused() {
    let f = store_fixture("san-old", &|_, _| {});
    let first = f.build(600_000, &HashMap::new(), None);
    // A snapshot written before SAN carried check marks: its SAN is ignored.
    let mut prior = first.clone();
    let i = prior.find(&f.keys["g1f3"]).unwrap();
    prior.nodes[i as usize].san = Some("PRIOR".into());
    assert!(!av2_map::build::prior_has_check_marks(&prior));
    let second = f.build(600_000, &HashMap::new(), Some(&prior));
    assert_eq!(node(&second, &f.keys["g1f3"]).san.as_deref(), Some("Nf3"));
    f.close();
}

#[test]
fn test_one_node_quotes_one_number_on_every_surface_map_line() {
    // test_headline_value: own -120 @ 640M, backed -180 @ 2G on e2e4; the
    // map's display field (White's side) quotes the backed value.
    let start = start_fen();
    let mut rows = vec![PositionRow { expanded: true, ..PositionRow::new(av2_model::Key::of_canonical_fen(&start).0, &start) }];
    let mut edges = Vec::new();
    let mut node_key = [0u8; 32];
    for mv in av2_chess::legal_moves(&start).unwrap() {
        let fen = av2_chess::apply_move(&start, &mv).unwrap();
        let mut r = PositionRow::new(av2_model::Key::of_canonical_fen(&fen).0, &fen);
        if mv == "e2e4" {
            r.eval_cp = Some(-120);
            r.nodes_invested = 640_000_000;
            r.backed_eval = Some(-180);
            node_key = r.key;
        }
        edges.push((rows[0].key, r.key, mv));
        rows.push(r);
    }
    let dir = tmp("one-number");
    let (store, _) = to_store(&dir, &rows, &edges);
    let (p, t) = (HashMap::new(), HashMap::new());
    let s = store.reader().read(|g| build_from_source(&Source { g, priority: &p, tasks: &t }, None, CLOCK, 600_000).unwrap());
    assert_eq!(node(&s, &node_key).eval, Some(-180));
    assert_eq!(node(&s, &node_key).san.as_deref(), Some("e4"));
    store.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

// ------------------------------------- ConquestMapCommandAndApiTests (API)

fn api_fixture() -> (Snapshot, Fixture) {
    let f = store_fixture("api", &|_, _| {});
    let mut tasks = HashMap::new();
    tasks.insert(f.ids[&f.keys["root"]], (1, 0));
    tasks.insert(f.ids[&f.keys["g1f3"]], (0, 1));
    (f.build(600_000, &tasks, None), f)
}

fn q(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

#[test]
fn test_api_is_hierarchical_bounded_gzipped() {
    let (s, f) = api_fixture();
    let (names, sha) = no_names();
    let o = MapOpenings { names: &names, catalog_sha256: &sha };
    assert_eq!(node(&s, &f.keys["root"]).m.get(M_ACTIVE), 1);
    assert_eq!(node(&s, &f.keys["root"]).m.get(M_QUEUED), 1);
    let r = map_api(Some(&s), &o, "GET", &q(&[("weight", "frontier"), ("limit", "600")]), None, Some("gzip"));
    assert_eq!(r.status, 200);
    assert_eq!(r.header("Content-Encoding"), Some("gzip"));
    let mut text = String::new();
    GzDecoder::new(&r.body[..]).read_to_string(&mut text).unwrap();
    assert!(text.len() <= MAX_API_BYTES);
    let d = av2_view::json::parse(&text).unwrap();
    assert_eq!(get(&d, &["schema"]).as_str(), Some("atomicdb.map.v1"));
    assert_eq!(get(&d, &["root", "key"]).as_str(), Some(hx(&f.keys["root"]).as_str()));
    let nf3 = get(&d, &["root", "children"])
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c.get("key").unwrap().as_str() == Some(&hx(&f.keys["g1f3"])))
        .unwrap();
    assert_eq!(get(nf3, &["move", "san"]).as_str(), Some("Nf3"));
    assert_eq!(get(nf3, &["line_san"]).as_str(), Some("1. Nf3"));
    f.close();
}

#[test]
fn test_etag_304_is_stable_across_content_codings() {
    let (s, f) = api_fixture();
    let (names, sha) = no_names();
    let o = MapOpenings { names: &names, catalog_sha256: &sha };
    let first = map_api(Some(&s), &o, "GET", &[], None, None);
    let etag = first.header("ETag").unwrap().to_string();
    let second = map_api(Some(&s), &o, "GET", &[], Some(&etag), Some("gzip"));
    assert_eq!(second.status, 304);
    assert!(second.body.is_empty());
    assert_eq!(second.header("ETag"), Some(etag.as_str()));
    assert!(second.header("Vary").unwrap().contains("Accept-Encoding"));
    for method in ["GET", "HEAD"] {
        let strong = map_api(Some(&s), &o, method, &[], Some(etag.trim_start_matches("W/")), None);
        assert_eq!(strong.status, 304, "{method}");
        assert!(strong.body.is_empty());
    }
    f.close();
}

#[test]
fn test_head_matches_get_representation_headers_without_a_body() {
    let (s, f) = api_fixture();
    let (names, sha) = no_names();
    let o = MapOpenings { names: &names, catalog_sha256: &sha };
    let get_r = map_api(Some(&s), &o, "GET", &[], None, Some("gzip"));
    let head = map_api(Some(&s), &o, "HEAD", &[], None, Some("gzip"));
    assert_eq!(head.status, 200);
    assert!(head.body.is_empty());
    assert_eq!(head.header("ETag"), get_r.header("ETag"));
    assert_eq!(head.header("Content-Encoding"), Some("gzip"));
    assert_eq!(head.header("Content-Length").unwrap().parse::<usize>().unwrap(), get_r.body.len());
    f.close();
}

#[test]
fn test_query_limits_and_unknown_roots_fail_explicitly() {
    let (s, f) = api_fixture();
    let (names, sha) = no_names();
    let o = MapOpenings { names: &names, catalog_sha256: &sha };
    let k999 = format!("{:064x}", 999);
    for (query, status, code) in [
        (q(&[("weight", "regret")]), 400, "invalid_weight"),
        (q(&[("limit", "601")]), 400, "invalid_query"),
        (q(&[("depth", "0")]), 400, "invalid_query"),
        (q(&[("surprise", "1")]), 400, "invalid_query"),
        (q(&[("root", "not-a-key")]), 400, "invalid_root"),
        (q(&[("root", &k999)]), 404, "root_not_found"),
        // v1's order: the weight is checked before the integers.
        (q(&[("limit", "0"), ("weight", "x")]), 400, "invalid_weight"),
    ] {
        let r = map_api(Some(&s), &o, "GET", &query, None, None);
        assert_eq!(r.status, status, "{query:?}");
        let body = av2_view::json::parse(std::str::from_utf8(&r.body).unwrap()).unwrap();
        assert_eq!(get(&body, &["error", "code"]).as_str(), Some(code), "{query:?}");
    }
    // An empty integer is the default, as `_query_integer` reads it.
    assert_eq!(map_api(Some(&s), &o, "GET", &q(&[("limit", "")]), None, None).status, 200);
    assert_eq!(map_api(Some(&s), &o, "DELETE", &[], None, None).status, 405);
    f.close();
}

#[test]
fn test_missing_and_corrupt_snapshot_return_503() {
    let (names, sha) = no_names();
    let o = MapOpenings { names: &names, catalog_sha256: &sha };
    let r = map_api(None, &o, "GET", &[], None, None);
    assert_eq!(r.status, 503);
    assert_eq!(r.header("Cache-Control"), Some("no-store"));
    assert_eq!(
        String::from_utf8(r.body).unwrap(),
        r#"{"schema": "atomicdb.map.error.v1", "error": {"code": "snapshot_unavailable", "message": "Atomic move-tree snapshot is temporarily unavailable"}}"#
    );
}
