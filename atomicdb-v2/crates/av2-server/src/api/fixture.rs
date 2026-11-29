//! A store loaded from the api-golden fixture (`tests/golden/v1-20261128/
//! fixture-rows.jsonl.gz`): the rows v1 answered the recorded requests from,
//! so `av2-compat replay --mode snapshot` can compare v2's answers with v1's
//! over HTTP.  The same loading as `av2-view/tests/api_golden.rs` (the
//! shim's v1-row loader), then copied into a fresh `av2_store::Store`, with
//! the deepest COMPLETED budget of every fixture child imported as a queue
//! row (`import_searched`).

use av2_model::{Edge, GraphRead, GraphWrite, PosId};
use av2_shim::{EdgeRow, ShimGraph};
use av2_view::json::{self, Json};
use flate2::read::GzDecoder;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::Path;

/// What was loaded.
pub struct Loaded {
    pub positions: u64,
    pub edges: usize,
    /// Keys of the fixture's own positions and whether v1 still answered
    /// them as recorded (`consistent`).
    pub fixture_keys: Vec<(String, bool)>,
    /// The deepest COMPLETED budget of the fixture's children (`searched`).
    pub searched: HashMap<PosId, u64>,
}

/// The shim graph, the searched budgets and the fixture keys.
pub type FixtureGraph = (ShimGraph, HashMap<PosId, u64>, Vec<(String, bool)>);

/// Read the fixture rows into the shim's in-memory graph.
pub fn load_graph(dir: &Path) -> Result<FixtureGraph, String> {
    let f = std::fs::File::open(dir.join("fixture-rows.jsonl.gz")).map_err(|e| format!("fixture: {e}"))?;
    let mut rows: Vec<serde_json::Map<String, Value>> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut edges: Vec<EdgeRow> = Vec::new();
    let mut budgets: Vec<(String, u64)> = Vec::new();
    let mut consistent: HashMap<String, bool> = HashMap::new();
    let mut position_keys: Vec<String> = Vec::new();
    let mut blobs: HashMap<String, (Option<Json>, Option<Json>)> = HashMap::new();
    let mut times: HashMap<String, f64> = HashMap::new();
    for line in BufReader::new(GzDecoder::new(f)).lines() {
        let line = line.map_err(|e| e.to_string())?;
        if line.trim().is_empty() {
            continue;
        }
        let v: Value = serde_json::from_str(&line).map_err(|e| e.to_string())?;
        match v["kind"].as_str().unwrap_or("") {
            "position" | "child" => {
                let row = v["row"].as_object().cloned().unwrap_or_default();
                let key = row.get("key").and_then(|k| k.as_str()).unwrap_or("").to_string();
                if v["kind"] == "position" {
                    position_keys.push(key.clone());
                }
                if seen.insert(key.clone()) {
                    let ordered = json::parse(&line).map_err(|e| e.to_string())?;
                    let r = ordered.get("row").cloned().unwrap_or(Json::Null);
                    let take = |name: &str| r.get(name).filter(|j| !matches!(j, Json::Null)).cloned();
                    if let Some(Json::Num(t)) = r.get("time_invested") {
                        times.insert(key.clone(), t.parse::<f64>().unwrap_or(0.0));
                    }
                    blobs.insert(key, (take("last_analysis"), take("analysis_passes")));
                    rows.push(row);
                }
            }
            "edge" => {
                let r = &v["row"];
                edges.push(EdgeRow {
                    id: r["id"].as_i64(),
                    parent: r["parent_id"].as_str().unwrap_or("").into(),
                    mv: r["move_uci"].as_str().unwrap_or("").into(),
                    child: r["child_id"].as_str().unwrap_or("").into(),
                });
            }
            "searched" => budgets.push((v["key"].as_str().unwrap_or("").into(), v["budget_nodes"].as_u64().unwrap_or(0))),
            "consistency" => {
                consistent.insert(v["key"].as_str().unwrap_or("").into(), v["consistent"].as_bool().unwrap_or(false));
            }
            _ => {}
        }
    }
    let mut g = ShimGraph::load(rows, edges);
    if !g.issues.is_empty() {
        return Err(format!("fixture rows: {:?}", g.issues));
    }
    for (key, (analysis, passes)) in &blobs {
        let Some(id) = g.id(key) else { continue };
        let mut ext = g.ext(id).unwrap_or_default();
        if let Some(a) = analysis {
            ext.analysis = g.put_blob(a.dumps().as_bytes()).map_err(|e| e.to_string())?;
        }
        if let Some(p) = passes {
            ext.passes = g.put_blob(p.dumps().as_bytes()).map_err(|e| e.to_string())?;
        }
        if let Some(&t) = times.get(key) {
            ext.time_invested = t;
        }
        g.put_ext(id, ext).map_err(|e| e.to_string())?;
    }
    let mut searched = HashMap::new();
    for (key, budget) in budgets {
        if let Some(id) = g.id(&key) {
            let slot = searched.entry(id).or_insert(budget);
            *slot = (*slot).max(budget);
        }
    }
    let keys = position_keys
        .into_iter()
        .map(|k| {
            let c = consistent.get(&k).copied().unwrap_or(false);
            (k, c)
        })
        .collect();
    Ok((g, searched, keys))
}

/// Copy any graph into `dst` (ids kept: `dst` must be empty).
pub fn copy_into(src: &dyn GraphRead, dst: &mut dyn GraphWrite) -> Result<usize, String> {
    if !dst.is_empty() {
        return Err("the store is not empty".into());
    }
    let n = src.len();
    for i in 0..n {
        let id = PosId(i);
        let fen = src.fen(id).ok_or_else(|| format!("{id} has no FEN"))?;
        let fp = av2_model::Key::of_canonical_fen(&fen).fingerprint();
        let made = dst.create(fp, Some(&fen), src.core(id)).map_err(|e| e.to_string())?;
        if made != id {
            return Err(format!("id {made} for {id}"));
        }
    }
    let mut edges_total = 0;
    let mut es: Vec<Edge> = Vec::new();
    for i in 0..n {
        let id = PosId(i);
        if let Some(mut ext) = src.ext(id) {
            if !ext.analysis.is_none() {
                let b = src.blob(ext.analysis).unwrap_or_default();
                ext.analysis = dst.put_blob(&b).map_err(|e| e.to_string())?;
            }
            if !ext.passes.is_none() {
                let b = src.blob(ext.passes).unwrap_or_default();
                ext.passes = dst.put_blob(&b).map_err(|e| e.to_string())?;
            }
            dst.put_ext(id, ext).map_err(|e| e.to_string())?;
        }
        es.clear();
        src.children(id, &mut es);
        if !es.is_empty() {
            edges_total += es.len();
            dst.set_children(id, &es).map_err(|e| e.to_string())?;
        }
    }
    Ok(edges_total)
}

/// Load the fixture of `golden_dir` into the empty store `store` and commit.
pub fn load_store(store: &mut av2_store::Store, golden_dir: &Path) -> Result<Loaded, String> {
    let (g, searched, fixture_keys) = load_graph(golden_dir)?;
    let mut batch = store.batch();
    let edges = copy_into(&g, &mut batch)?;
    store.commit(batch, &[]).map_err(|e| e.to_string())?;
    Ok(Loaded { positions: g.len(), edges, fixture_keys, searched })
}

/// The fixture's searched budgets as COMPLETED task rows of the queue (what
/// `searched_budget` reads), before the service starts.  Rows, not the ext
/// ladder: the ladder keeps thousands of nodes and v1 shows exact budgets
/// (`searched_nodes` 128897612).
pub fn import_searched(q: &mut av2_queue::QueueState, searched: &HashMap<PosId, u64>) {
    let mut rows: Vec<(&PosId, &u64)> = searched.iter().collect();
    rows.sort();
    for (i, (pos, budget)) in rows.into_iter().enumerate() {
        let mut t = av2_queue::Task::new(i as u64 + 1, pos.0, 0, *budget, 0);
        t.state = av2_queue::TState::Completed;
        t.nodes_searched = *budget;
        t.completed = Some(0);
        q.import_task(t);
    }
}
