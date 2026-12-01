//! v1's own snapshot builds against av2-map's, identity for identity.
//!
//! `tests/golden/v1-20261128/map-build-expected.jsonl.gz` was written by
//! `tools/golden/export_map_build.py` (a throw-away Django test): 1,032 real
//! Atomic positions expanded from the start (every move to ply 2, then the
//! moves of 24 ply-2 and 8 ply-3 positions), each with deterministic values
//! (evals, backed values, proven statuses and closures incl. SOLVE and
//! TB_LINE, tombstoned priorities, float engine times, best moves), open
//! tasks, then v1's `bounded_database_rows` + `build_snapshot_data` at seven
//! budgets with a fixed clock, and one rebuild against a prior whose display
//! parents were flipped.  Here the same rows go into a real av2-store and
//! `build::build_from_source` must publish the same snapshot: the identity
//! (SHA-256 over the canonical JSON) and, for two budgets, the bytes.

mod common;

use av2_map::build::build_from_source;
use av2_map::snapshot::Snapshot;
use common::{Source, hexkey, row_from_json, tmp, to_store};
use serde_json::Value;
use std::collections::HashMap;

#[test]
fn v1_builds_are_reproduced_from_the_store() {
    let mut meta = Value::Null;
    let mut rows = Vec::new();
    let mut edges = Vec::new();
    let mut tasks = Vec::new();
    let mut builds = Vec::new();
    for line in common::gz_lines("map-build-expected.jsonl.gz") {
        let v: Value = serde_json::from_str(&line).unwrap();
        match v["kind"].as_str().unwrap() {
            "meta" => meta = v,
            "position" => rows.push(row_from_json(&v["row"])),
            "edge" => edges.push((
                hexkey(v["parent"].as_str().unwrap()),
                hexkey(v["child"].as_str().unwrap()),
                v["move_uci"].as_str().unwrap().to_string(),
            )),
            "task" => tasks.push((hexkey(v["position"].as_str().unwrap()), v["state"].as_str().unwrap().to_string())),
            _ => builds.push(v),
        }
    }
    assert_eq!(rows.len(), 1032);
    let generated_at = meta["generated_at"].as_str().unwrap();
    assert_eq!(av2_chess::root_key().to_hex(), meta["root_key"].as_str().unwrap());

    let dir = tmp("build-golden");
    let (store, ids) = to_store(&dir, &rows, &edges);
    let priority: HashMap<_, _> = rows.iter().map(|r| (ids[&r.key], r.priority)).collect();
    let mut open: HashMap<_, (u64, u64)> = HashMap::new();
    for (k, state) in &tasks {
        let slot = open.entry(ids[k]).or_default();
        match state.as_str() {
            "LEASED" => slot.0 += 1,
            "PENDING" => slot.1 += 1,
            _ => {}
        }
    }
    let reader = store.reader();
    reader.read(|g| {
        let src = Source { g, priority: &priority, tasks: &open };
        for b in &builds {
            let budget = b["max_positions"].as_u64().unwrap();
            let prior = b["prior_snapshot"].as_str().map(|t| {
                let mut p = Snapshot::parse_unchecked(t.as_bytes()).unwrap();
                // v2 reuses a prior's SAN only when the prior was written with
                // check marks (`build::prior_has_check_marks`); v1's prior
                // predates them.  A mark on the root's SAN (never read: the
                // root has no parent edge) keeps v1's reuse under test.
                let root = p.meta.root as usize;
                p.nodes[root].san = Some("+".into());
                p
            });
            let snap = build_from_source(&src, prior.as_ref(), generated_at, budget).unwrap();
            let label = format!("{} {budget}", b["kind"]);
            assert_eq!(snap.meta.positions, b["positions"].as_u64().unwrap(), "{label}: positions");
            let projection = snap.meta.get("projection").map(av2_map::canon::to_vec).unwrap();
            let expected_projection: Value = b["projection"].clone();
            assert_eq!(serde_json::from_slice::<Value>(&projection).unwrap(), expected_projection, "{label}: projection");
            if let Some(text) = b["snapshot"].as_str() {
                let ours = String::from_utf8(snap.to_canonical_vec()).unwrap();
                if ours != text {
                    let at = ours.bytes().zip(text.bytes()).position(|(x, y)| x != y).unwrap_or(0);
                    let from = at.saturating_sub(200);
                    panic!(
                        "{label}: bytes differ at {at}\n  v2: {}\n  v1: {}",
                        &ours[from..(at + 200).min(ours.len())],
                        &text[from..(at + 200).min(text.len())]
                    );
                }
                // And it is a valid artifact that reads back to itself.
                let back = Snapshot::parse(text.as_bytes()).unwrap();
                assert_eq!(back.id(), snap.id());
            }
            assert_eq!(snap.id(), b["id"].as_str().unwrap(), "{label}: identity");
            eprintln!("{label}: identity {} = v1's", snap.id());
        }
    });
    drop(reader);
    store.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
