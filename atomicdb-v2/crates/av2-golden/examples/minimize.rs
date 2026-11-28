//! Shrink an exported golden case (`AV2_GOLDEN_EXPORT`) while a v2 climb
//! leaves KEY's `best_move` inconsistent with its `mate_in`: seed rows
//! first, then positions (halving).  Prints the fixture JSON.
//!
//! `cargo run --release -p av2-golden --example minimize -- CASE.json KEY [best=MOVE]`.
//! With `best=MOVE` the predicate is "v2 writes another best_move than MOVE"
//! (the move the v1 oracle keeps).
use av2_shim::registry::{self, Extra};
use av2_shim::{EdgeRow, ShimGraph};
use serde_json::{Value, json};

fn bad(case: &Value, seeds: &[Value], keep: Option<&std::collections::HashSet<String>>, key: &str) -> bool {
    let expect = std::env::args().nth(3);
    let rows: Vec<serde_json::Map<String, Value>> = case["positions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| keep.is_none_or(|k| k.contains(r["key"].as_str().unwrap())))
        .map(|r| r.as_object().unwrap().clone())
        .collect();
    let edges: Vec<EdgeRow> = case["edges"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| keep.is_none_or(|k| k.contains(e["parent"].as_str().unwrap()) && k.contains(e["child"].as_str().unwrap())))
        .map(|e| EdgeRow {
            id: None,
            parent: e["parent"].as_str().unwrap().into(),
            mv: e["move"].as_str().unwrap().into(),
            child: e["child"].as_str().unwrap().into(),
        })
        .collect();
    let mut g = ShimGraph::load(rows, edges);
    g.issues.clear();
    let extra = Extra {
        settings: case["settings"].as_object().cloned().unwrap_or_default(),
        constants: case["constants"].as_object().cloned().unwrap_or_default(),
        ..Extra::default()
    };
    let args = json!({"args": [case["inputs"]], "kwargs": {"seed_rows": seeds}});
    if let Err(e) = registry::call("propagation_queue.drain_batch", &mut g, &args, &extra) {
        eprintln!("v2 error: {e}");
        return false;
    }
    let Some(id) = g.id(key) else { return false };
    let row = g.row(id);
    if let Some(want) = expect.as_deref() {
        // `best=MOVE`: the v1 oracle keeps MOVE; failing while v2 writes another.
        return row["best_move"].as_str() != Some(want.trim_start_matches("best="));
    }
    let (Some(mate), Some(best)) = (row["mate_in"].as_i64(), row["best_move"].as_str()) else { return false };
    let Some(child) = g.edge_child(key, best) else { return false };
    let cm = g.row(g.id(&child).unwrap())["mate_in"].as_i64();
    cm != Some(mate - 1)
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let case: Value = serde_json::from_str(&std::fs::read_to_string(&a[1]).unwrap()).unwrap();
    let key = &a[2];
    let mut seeds: Vec<Value> = case["seed_rows"].as_array().unwrap().clone();
    assert!(bad(&case, &seeds, None, key), "not failing to start with");
    // drop seeds one by one
    let mut i = 0;
    while i < seeds.len() {
        let mut t = seeds.clone();
        t.remove(i);
        if bad(&case, &t, None, key) { seeds = t } else { i += 1 }
    }
    eprintln!("seeds left: {}", seeds.len());
    // drop positions one by one (keep the key)
    let mut keep: Vec<String> = case["positions"].as_array().unwrap().iter().map(|r| r["key"].as_str().unwrap().to_string()).collect();
    let mut step = keep.len() / 2;
    while step >= 1 {
        let mut j = 0;
        while j < keep.len() {
            let mut t = keep.clone();
            let end = (j + step).min(t.len());
            let removed: Vec<String> = t.drain(j..end).collect();
            if removed.iter().any(|k| k == key) {
                j += step;
                continue;
            }
            let set: std::collections::HashSet<String> = t.iter().cloned().collect();
            if bad(&case, &seeds, Some(&set), key) { keep = t } else { j += step }
        }
        eprintln!("step {step}: {} positions", keep.len());
        step /= 2;
    }
    let set: std::collections::HashSet<String> = keep.iter().cloned().collect();
    let positions: Vec<&Value> =
        case["positions"].as_array().unwrap().iter().filter(|r| set.contains(r["key"].as_str().unwrap())).collect();
    let edges: Vec<&Value> = case["edges"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| set.contains(e["parent"].as_str().unwrap()) && set.contains(e["child"].as_str().unwrap()))
        .collect();
    let out = json!({"id": case["id"], "kind": case["kind"], "inputs": case["inputs"], "settings": {}, "constants": case["constants"], "seed_rows": seeds, "positions": positions, "edges": edges, "key": key});
    println!("{}", serde_json::to_string_pretty(&out).unwrap());
}
