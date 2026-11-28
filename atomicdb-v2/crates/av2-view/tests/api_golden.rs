//! v1's recorded answers against av2-view, on the api-golden fixture of
//! 28-Nov-2026 (`tests/golden/v1-20261128/`, `docs/api-contract.md` 6).
//!
//! The fixture holds, for 200 positions, the position row, its edges, its
//! children's rows and their deepest COMPLETED budgets, read on production
//! right after the recording; 196 of them still answered `api/query` exactly
//! as recorded (`consistent`).  This loads those rows into a graph, answers
//! every recorded request whose position is one of them (and every refusal)
//! and compares the body text byte for byte.
//!
//! `AV2_VIEW_ACTUAL=<path>` also writes the answers as a recording, for
//! `av2-compat compare --expected <path>.expected.jsonl --actual <path>
//! --mode snapshot --strict-order --bytes`.

use av2_model::{GraphRead, GraphWrite, PosId};
use av2_shim::{EdgeRow, ShimGraph};
use av2_view::json::{self, Json};
use av2_view::source::ViewSource;
use flate2::read::GzDecoder;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;

fn golden_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/golden/v1-20261128")
}

fn gz_lines(name: &str) -> Vec<String> {
    let f = std::fs::File::open(golden_dir().join(name)).unwrap();
    BufReader::new(GzDecoder::new(f)).lines().map(|l| l.unwrap()).filter(|l| !l.trim().is_empty()).collect()
}

struct Fixture {
    g: ShimGraph,
    searched: HashMap<PosId, u64>,
    /// Fixture positions (kind `position`) by key, and whether consistent.
    positions: BTreeMap<String, bool>,
}

impl ViewSource for Fixture {
    fn graph(&self) -> &dyn GraphRead {
        &self.g
    }
    fn searched_budget(&self, id: PosId) -> Option<u64> {
        self.searched.get(&id).copied()
    }
}

fn load_fixture() -> Fixture {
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

struct Record {
    raw: Value,
    endpoint: String,
    method: String,
    path: String,
    query: Vec<(String, String)>,
    status: u16,
    body: String,
}

fn records() -> Vec<Record> {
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
fn subject(fx: &Fixture, r: &Record) -> Option<String> {
    let fen = r.query.iter().rev().find(|(k, _)| k == "fen")?.1.clone();
    let canonical = av2_view::fen::parse_public_fen(&fen).ok()?;
    let key = av2_model::key::Key::of_canonical_fen(&canonical).to_hex();
    fx.positions.contains_key(&key).then_some(key)
}

/// Whether everything v1's answer read is in the fixture: for
/// `principal-variations`, every position its lines reach has its own rows
/// (edges and children); for `backed-source`, v1's walk can be replayed on
/// the fixture's edges and ends on its origin.
fn covered(fx: &Fixture, r: &Record, key: &str) -> bool {
    let Ok(body) = json::parse(&r.body) else { return false };
    match r.endpoint.as_str() {
        "principal-variations" => match body.get("positions") {
            Some(Json::Obj(ps)) => {
                ps.iter().all(|(_, p)| p.get("key").and_then(Json::as_str).is_some_and(|k| fx.positions.contains_key(k)))
            }
            _ => false,
        },
        "backed-source" => {
            let Some(mut node) = fx.g.id(key) else { return false };
            let moves = body.get("moves").and_then(Json::as_array).unwrap_or(&[]);
            let mut buf = Vec::new();
            for m in moves {
                let Some(mv) = m.as_str().and_then(|s| av2_model::Move::parse(s).ok()) else { return false };
                buf.clear();
                fx.g.children(node, &mut buf);
                match buf.iter().find(|e| e.mv == mv) {
                    Some(e) => node = e.child,
                    None => return false,
                }
            }
            let origin = body.get("origin").and_then(|o| o.get("key")).and_then(Json::as_str);
            // The origin's stopping test reads only its own row.
            origin == Some(fx.g.key(node))
        }
        _ => false,
    }
}

#[derive(Default, Debug)]
struct Tally {
    compared: usize,
    identical: usize,
    differing: Vec<String>,
}

#[test]
fn v1_answers_on_the_fixture() {
    let fx = load_fixture();
    let all = records();
    let mut tallies: BTreeMap<String, Tally> = BTreeMap::new();
    let mut identical_query_keys: HashSet<String> = HashSet::new();
    let mut actual_out = Vec::new();
    let mut expected_out = Vec::new();
    for r in &all {
        if r.method != "GET" || !matches!(r.endpoint.as_str(), "query" | "principal-variations" | "backed-source") {
            continue;
        }
        let key = subject(&fx, r);
        let refusal = r.status == 400 || r.status == 404;
        if key.is_none() && !refusal {
            continue;
        }
        let Some(answer) = av2_view::api::get(&fx, &r.path, &r.query) else { continue };
        let opening = r.query.iter().any(|(k, _)| k == "opening");
        let class = match (&key, refusal) {
            (Some(k), _) if !fx.positions[k] => format!("{} (moved since)", r.endpoint),
            (Some(_), _) if r.endpoint == "query" && opening => "query (opening=1: no catalog in the fixture)".to_string(),
            (Some(_), _) if r.endpoint == "query" => "query (consistent, plain)".to_string(),
            (Some(k), _) if covered(&fx, r, k) => format!("{} (consistent, inside the fixture)", r.endpoint),
            (Some(_), _) => format!("{} (consistent, walks below the fixture)", r.endpoint),
            (None, _) => format!("{} refusals", r.endpoint),
        };
        let t = tallies.entry(class).or_default();
        t.compared += 1;
        if answer.status == r.status && answer.body == r.body {
            t.identical += 1;
            if let Some(k) = &key
                && r.endpoint == "query"
                && !opening
            {
                identical_query_keys.insert(k.clone());
            }
        } else if t.differing.len() < 3 {
            t.differing.push(format!("record {}: status {} vs {}", r.raw["id"], answer.status, r.status));
            if std::env::var("AV2_VIEW_SHOW").is_ok() {
                let (a, b) = (&answer.body, &r.body);
                let at = a.bytes().zip(b.bytes()).position(|(x, y)| x != y).unwrap_or(a.len().min(b.len()));
                let from = at.saturating_sub(120);
                eprintln!("--- record {} ({}) first difference at byte {at}", r.raw["id"], r.endpoint);
                eprintln!("  v2: {}", &a[from..(at + 160).min(a.len())]);
                eprintln!("  v1: {}", &b[from..(at + 160).min(b.len())]);
            }
        }
        let mut rec = r.raw.clone();
        expected_out.push(rec.to_string());
        rec["status"] = Value::from(answer.status);
        rec["body"] = Value::from(answer.body.clone());
        actual_out.push(rec.to_string());
    }
    if let Ok(path) = std::env::var("AV2_VIEW_ACTUAL") {
        std::fs::File::create(&path).unwrap().write_all((actual_out.join("\n") + "\n").as_bytes()).unwrap();
        std::fs::File::create(format!("{path}.expected.jsonl")).unwrap().write_all((expected_out.join("\n") + "\n").as_bytes()).unwrap();
    }
    let consistent: Vec<&String> = fx.positions.iter().filter(|(_, c)| **c).map(|(k, _)| k).collect();
    let answered = consistent.iter().filter(|k| identical_query_keys.contains(**k)).count();
    for (class, t) in &tallies {
        eprintln!("{class}: {}/{} identical {:?}", t.identical, t.compared, t.differing);
    }
    eprintln!("consistent fixture positions whose plain api/query is byte-identical: {answered}/{}", consistent.len());
    for (class, t) in &tallies {
        if class.contains("plain") || class.contains("inside the fixture") || class.contains("refusals") {
            assert_eq!(t.identical, t.compared, "{class}: {:?}", t.differing);
        }
    }
    assert_eq!(answered, consistent.len(), "every consistent fixture position answers api/query as v1");
}
