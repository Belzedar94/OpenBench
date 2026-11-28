//! The api-golden fixture of 28-Nov-2026 (`tests/golden/v1-20261128/`,
//! `docs/api-contract.md` 6), loaded into a graph: the in-memory shim graph,
//! and from it a real av2-store, so the same recorded answers check both.
//! Shared by `tests/api_golden.rs` and `examples/latency.rs`.

#![allow(dead_code)]

use av2_model::key::Key;
use av2_model::{Edge, GraphRead, GraphWrite, PosId};
use av2_shim::{EdgeRow, ShimGraph};
use av2_view::json::{self, Json};
use av2_view::source::ViewSource;
use flate2::read::GzDecoder;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

pub fn golden_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/golden/v1-20261128")
}

pub fn gz_lines(name: &str) -> Vec<String> {
    let f = std::fs::File::open(golden_dir().join(name)).unwrap();
    BufReader::new(GzDecoder::new(f)).lines().map(|l| l.unwrap()).filter(|l| !l.trim().is_empty()).collect()
}

/// The fixture in the shim graph.
pub struct Fixture {
    pub g: ShimGraph,
    pub searched: HashMap<PosId, u64>,
    /// Fixture positions (kind `position`) by key, and whether consistent.
    pub positions: BTreeMap<String, bool>,
}

/// Any graph with the fixture's searched budgets: what the views read.
pub struct Source<'a> {
    pub g: &'a dyn GraphRead,
    pub searched: &'a HashMap<PosId, u64>,
}

impl ViewSource for Source<'_> {
    fn graph(&self) -> &dyn GraphRead {
        self.g
    }
    fn searched_budget(&self, id: PosId) -> Option<u64> {
        self.searched.get(&id).copied()
    }
}

impl Fixture {
    pub fn source(&self) -> Source<'_> {
        Source { g: &self.g, searched: &self.searched }
    }
}

pub fn load_fixture() -> Fixture {
    let mut rows: Vec<serde_json::Map<String, Value>> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut edges: Vec<EdgeRow> = Vec::new();
    let mut budgets: Vec<(String, u64)> = Vec::new();
    let mut consistent: HashMap<String, bool> = HashMap::new();
    let mut position_keys: Vec<String> = Vec::new();
    // Ordered JSON of the two JSON columns, as v1 holds them (key order and
    // number text): the shim's loader re-encodes them through serde.
    let mut blobs: HashMap<String, (Option<Json>, Option<Json>)> = HashMap::new();
    let mut times: HashMap<String, f64> = HashMap::new();
    for line in gz_lines("fixture-rows.jsonl.gz") {
        let v: Value = serde_json::from_str(&line).unwrap();
        match v["kind"].as_str().unwrap() {
            "position" | "child" => {
                let row = v["row"].as_object().unwrap().clone();
                let key = row["key"].as_str().unwrap().to_string();
                if v["kind"] == "position" {
                    position_keys.push(key.clone());
                }
                if seen.insert(key.clone()) {
                    let ordered = json::parse(&line).unwrap();
                    let r = ordered.get("row").unwrap();
                    let take = |name: &str| r.get(name).filter(|j| !matches!(j, Json::Null)).cloned();
                    // serde_json (without `float_roundtrip`) can read a float
                    // one ulp off (221.45999999999998): the exact text is
                    // parsed again with Rust's correctly rounded parser.
                    if let Some(Json::Num(t)) = r.get("time_invested") {
                        times.insert(key.clone(), t.parse::<f64>().unwrap());
                    }
                    blobs.insert(key, (take("last_analysis"), take("analysis_passes")));
                    rows.push(row);
                }
            }
            "edge" => {
                let r = &v["row"];
                edges.push(EdgeRow {
                    id: r["id"].as_i64(),
                    parent: r["parent_id"].as_str().unwrap().into(),
                    mv: r["move_uci"].as_str().unwrap().into(),
                    child: r["child_id"].as_str().unwrap().into(),
                });
            }
            "searched" => budgets.push((v["key"].as_str().unwrap().into(), v["budget_nodes"].as_u64().unwrap())),
            "consistency" => {
                consistent.insert(v["key"].as_str().unwrap().into(), v["consistent"].as_bool().unwrap());
            }
            _ => {}
        }
    }
    let mut g = ShimGraph::load(rows, edges);
    assert!(g.issues.is_empty(), "{:?}", g.issues);
    for (key, (analysis, passes)) in &blobs {
        let id = g.id(key).unwrap();
        let mut ext = g.ext(id).unwrap_or_default();
        if let Some(a) = analysis {
            ext.analysis = g.put_blob(a.dumps().as_bytes()).unwrap();
        }
        if let Some(p) = passes {
            ext.passes = g.put_blob(p.dumps().as_bytes()).unwrap();
        }
        if let Some(&t) = times.get(key) {
            ext.time_invested = t;
        }
        g.put_ext(id, ext).unwrap();
    }
    let mut searched = HashMap::new();
    for (key, budget) in budgets {
        if let Some(id) = g.id(&key) {
            let slot = searched.entry(id).or_insert(budget);
            *slot = (*slot).max(budget);
        }
    }
    let positions = position_keys.into_iter().map(|k| {
        let c = consistent.get(&k).copied().unwrap_or(false);
        (k, c)
    });
    Fixture { g, searched, positions: positions.collect() }
}

/// A store configuration for tests: no fsync, no background threads.
pub fn test_config() -> av2_store::Config {
    av2_store::Config {
        durable: false,
        prealloc: false,
        background_checkpoint: false,
        manifest_every: 0,
        archive: av2_store::Archive::Facts,
        shard_bits: 4,
        initial_positions: 1 << 12,
        ..av2_store::Config::default()
    }
}

/// The fixture copied into a real store at `dir` (one batch, one commit):
/// every position with its FEN, record, extension and blobs, then every
/// edge list.  Returns the store and the searched budgets by store id.
pub fn to_store(fx: &Fixture, dir: &Path) -> (av2_store::Store, HashMap<PosId, u64>) {
    let mut store = av2_store::Store::create(dir, test_config()).unwrap();
    let mut b = store.batch();
    let n = fx.g.len();
    let mut map: HashMap<PosId, PosId> = HashMap::new();
    for i in 0..n {
        let id = PosId(i);
        let Some(fen) = fx.g.fen(id) else { continue };
        let fp = Key::of_canonical_fen(&fen).fingerprint();
        let nid = b.create(fp, Some(&fen), fx.g.core(id)).unwrap();
        map.insert(id, nid);
    }
    for (&old, &new) in &map {
        if let Some(mut ext) = fx.g.ext(old) {
            for r in [&mut ext.analysis, &mut ext.passes, &mut ext.won_line] {
                if !r.is_none() {
                    let bytes = fx.g.blob(*r).unwrap();
                    *r = b.put_blob(&bytes).unwrap();
                }
            }
            b.put_ext(new, ext).unwrap();
        }
        let mut edges: Vec<Edge> = Vec::new();
        fx.g.children(old, &mut edges);
        if !edges.is_empty() {
            let mapped: Vec<Edge> = edges.iter().map(|e| Edge { child: map[&e.child], mv: e.mv }).collect();
            b.set_children(new, &mapped).unwrap();
        }
    }
    store.commit(b, b"api-golden fixture").unwrap();
    let searched = fx.searched.iter().filter_map(|(id, v)| map.get(id).map(|n| (*n, *v))).collect();
    (store, searched)
}

pub struct Record {
    pub raw: Value,
    pub endpoint: String,
    pub method: String,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub status: u16,
    pub body: String,
}

pub fn records() -> Vec<Record> {
    gz_lines("responses.jsonl.gz")
        .into_iter()
        .map(|line| {
            let v: Value = serde_json::from_str(&line).unwrap();
            let query = v["query"]
                .as_array()
                .map(|q| {
                    q.iter()
                        .map(|p| {
                            let text = |x: &Value| x.as_str().map(str::to_string).unwrap_or_else(|| x.to_string());
                            (text(&p[0]), text(&p[1]))
                        })
                        .collect()
                })
                .unwrap_or_default();
            Record {
                endpoint: v["endpoint"].as_str().unwrap().into(),
                method: v["method"].as_str().unwrap().into(),
                path: v["path"].as_str().unwrap().into(),
                query,
                status: v["status"].as_u64().unwrap() as u16,
                body: v["body"].as_str().unwrap_or("").into(),
                raw: v,
            }
        })
        .collect()
}

/// The fixture position a record asks about, if any.
pub fn subject(positions: &BTreeMap<String, bool>, r: &Record) -> Option<String> {
    let fen = r.query.iter().rev().find(|(k, _)| k == "fen")?.1.clone();
    let canonical = av2_view::fen::parse_public_fen(&fen).ok()?;
    let key = Key::of_canonical_fen(&canonical).to_hex();
    positions.contains_key(&key).then_some(key)
}

fn id_of(g: &dyn GraphRead, key: &str) -> Option<PosId> {
    g.lookup(&Key::from_hex(key).ok()?.fingerprint())
}

/// Whether everything v1's answer read is in the fixture: for
/// `principal-variations`, every position its lines reach has its own rows
/// (edges and children); for `backed-source`, v1's walk can be replayed on
/// the fixture's edges and ends on its origin.
pub fn covered(g: &dyn GraphRead, positions: &BTreeMap<String, bool>, r: &Record, key: &str) -> bool {
    let Ok(body) = json::parse(&r.body) else { return false };
    match r.endpoint.as_str() {
        "principal-variations" => match body.get("positions") {
            Some(Json::Obj(ps)) => ps.iter().all(|(_, p)| p.get("key").and_then(Json::as_str).is_some_and(|k| positions.contains_key(k))),
            _ => false,
        },
        "backed-source" => {
            let Some(mut node) = id_of(g, key) else { return false };
            let moves = body.get("moves").and_then(Json::as_array).unwrap_or(&[]);
            let mut buf = Vec::new();
            for m in moves {
                let Some(mv) = m.as_str().and_then(|s| av2_model::Move::parse(s).ok()) else { return false };
                buf.clear();
                g.children(node, &mut buf);
                match buf.iter().find(|e| e.mv == mv) {
                    Some(e) => node = e.child,
                    None => return false,
                }
            }
            let origin = body.get("origin").and_then(|o| o.get("key")).and_then(Json::as_str);
            // The origin's stopping test reads only its own row.
            origin.and_then(|k| id_of(g, k)) == Some(node)
        }
        _ => false,
    }
}

/// The class a record is tallied under.
pub fn class_of(g: &dyn GraphRead, positions: &BTreeMap<String, bool>, r: &Record) -> Option<(String, Option<String>)> {
    if r.method != "GET" || !matches!(r.endpoint.as_str(), "query" | "principal-variations" | "backed-source") {
        return None;
    }
    let key = subject(positions, r);
    let refusal = r.status == 400 || r.status == 404;
    if key.is_none() && !refusal {
        return None;
    }
    let opening = r.query.iter().any(|(k, _)| k == "opening");
    let class = match (&key, refusal) {
        (Some(k), _) if !positions[k] => format!("{} (moved since)", r.endpoint),
        (Some(_), _) if r.endpoint == "query" && opening => "query (opening=1: no catalog in the fixture)".to_string(),
        (Some(_), _) if r.endpoint == "query" => "query (consistent, plain)".to_string(),
        (Some(k), _) if covered(g, positions, r, k) => format!("{} (consistent, inside the fixture)", r.endpoint),
        (Some(_), _) => format!("{} (consistent, walks below the fixture)", r.endpoint),
        (None, _) => format!("{} refusals", r.endpoint),
    };
    Some((class, key))
}
