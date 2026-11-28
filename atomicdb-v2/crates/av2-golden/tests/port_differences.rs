//! Port differences the golden replay found, reduced to a few positions.
//!
//! Each fixture is a production climb (`tests/fixtures/*.json`, exported
//! with `AV2_GOLDEN_EXPORT` and shrunk by `examples/minimize.rs`) on which
//! v2 does not do what v1 does on the same rows (the v1 oracle,
//! `atomicdb/v2shim/test_golden_v1.py`, ran the full case under three hash
//! seeds).  A case stays `#[ignore]`d until the rules port fixes it (run them
//! with `cargo test -p av2-golden --test port_differences -- --ignored`).

use av2_shim::registry::{self, Extra};
use av2_shim::{EdgeRow, ShimGraph};
use serde_json::{Value, json};

fn load(name: &str) -> (Value, ShimGraph) {
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name);
    let case: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let rows = case["positions"].as_array().unwrap().iter().map(|r| r.as_object().unwrap().clone()).collect();
    let edges = case["edges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| EdgeRow {
            id: None,
            parent: e["parent"].as_str().unwrap().into(),
            mv: e["move"].as_str().unwrap().into(),
            child: e["child"].as_str().unwrap().into(),
        })
        .collect();
    let mut g = ShimGraph::load(rows, edges);
    assert!(g.issues.is_empty(), "{:?}", g.issues);
    g.issues.clear();
    (case, g)
}

fn climb(case: &Value, g: &mut ShimGraph) {
    let args = json!({"args": [case["inputs"]], "kwargs": {"seed_rows": case["seed_rows"]}});
    registry::call("propagation_queue.drain_batch", g, &args, &Extra::default()).unwrap();
}

/// Case `belzedar-3628836-1795856833442-37e361` (fresh sample, 28-Nov):
/// the parent (White to move) closes MINIMAX with `mate_in` 19, which is
/// 1 + the mate of its child through `c1e3` (18), but v2 writes `best_move`
/// `f1d1`, whose child is a mate in 20.  v1 (the oracle on the full case,
/// any hash seed) writes `c1e3`: `mate_distance_refresh` returns the move of
/// the child its distance comes from (DTM-1.1).  Fixed by the port's DTM-1.1
/// deviation: the stored move stays only while its child gives the distance.
/// The transient: f1d1's line read a39947 at its own 8-ply line before the
/// raise to 10 and fell to 18 for a few pops.
#[test]
fn the_witness_move_is_the_child_the_mate_distance_comes_from() {
    let (case, mut g) = load("mate-witness-6833442.json");
    climb(&case, &mut g);
    let key = case["key"].as_str().unwrap();
    let row = g.row(g.id(key).unwrap());
    let mate = row["mate_in"].as_i64().expect("closed with a distance");
    let best = row["best_move"].as_str().expect("a best move");
    let child = g.edge_child(key, best).unwrap();
    let child_mate = g.row(g.id(&child).unwrap())["mate_in"].as_i64();
    assert_eq!(child_mate, Some(mate - 1), "best_move {best} leads to a mate in {child_mate:?}, the node says {mate}");
    assert_eq!(best, "c1e3");
}

/// Case `belzedar-3628836-1795854247874-4856c4` (fresh sample): 38e14269
/// (White to move) is a MATE_PV closure whose own line starts b2c1 and gives
/// 15 plies.  In the batch its child through b2c1 rises from 14 to 16 while
/// the one through b2b1 stays at 14, so the distance stays 15 (own line,
/// and 1 + 14).  v1 keeps `best_move` b2c1 (`mate_distance_refresh`: the
/// distance did not change and the child is not verified, so the stored
/// move stays; the v1 oracle on the full case, any seed).  Since the DTM-1.1
/// deviation above, v2 switches to b2b1.  One of 14 climbs of the fresh
/// sample that the deviation made differ (each confirmed by the oracle).
#[test]
#[ignore = "regression of the DTM-1.1 deviation, sent to rules-core"]
fn a_stored_move_backed_by_the_own_line_stays_when_the_distance_does_not_change() {
    let (case, mut g) = load("own-witness-4247874.json");
    let extra = Extra { constants: case["constants"].as_object().cloned().unwrap_or_default(), ..Extra::default() };
    let args = json!({"args": [case["inputs"]], "kwargs": {"seed_rows": case["seed_rows"]}});
    registry::call("propagation_queue.drain_batch", &mut g, &args, &extra).unwrap();
    let key = case["key"].as_str().unwrap();
    let row = g.row(g.id(key).unwrap());
    assert_eq!(row["mate_in"].as_i64(), Some(15));
    assert_eq!(row["best_move"].as_str(), Some("b2c1"));
}
