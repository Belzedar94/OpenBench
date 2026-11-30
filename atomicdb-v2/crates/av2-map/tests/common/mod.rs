//! Shared by the av2-map tests: rows into a real av2-store, a map source
//! over it, the golden files.

#![allow(dead_code)]

use av2_map::build::{MapSource, PositionRow};
use av2_map::snapshot::Key32;
use av2_model::record::{F_BLACK_TO_MOVE, F_EXPANDED};
use av2_model::{Core, Edge, Ext, GraphRead, GraphWrite, Move, PosId};
use flate2::read::GzDecoder;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;

pub fn golden_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/golden/v1-20261128")
}

pub fn catalog_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../atomicdb/data/atomic_openings_v1.json")
}

pub fn gz_text(name: &str) -> String {
    let f = std::fs::File::open(golden_dir().join(name)).unwrap();
    let mut s = String::new();
    GzDecoder::new(f).read_to_string(&mut s).unwrap();
    s
}

pub fn gz_lines(name: &str) -> Vec<String> {
    let f = std::fs::File::open(golden_dir().join(name)).unwrap();
    BufReader::new(GzDecoder::new(f)).lines().map(|l| l.unwrap()).filter(|l| !l.trim().is_empty()).collect()
}

pub fn hexkey(s: &str) -> Key32 {
    av2_map::snapshot::parse_key(s).unwrap()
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

pub fn tmp(name: &str) -> PathBuf {
    // Unique per call: several tests share a fixture name ("api") and run in
    // parallel; with one directory per name, the first to finish deleted the
    // others' store under them (flaky NotFound on close in CI).
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let d = std::env::temp_dir().join(format!("av2-map-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

/// A row's record and extension as the store keeps them.
pub fn core_ext(r: &PositionRow) -> (Core, Ext) {
    let mut core = Core::default();
    core.set_status(r.status, r.closure, r.proof);
    core.eval_cp = r.eval_cp.map(|v| v as i16).unwrap_or(av2_model::record::NO_CP);
    core.backed_eval = r.backed_eval.map(|v| v as i16).unwrap_or(av2_model::record::NO_CP);
    core.best_move = r.best_move.as_deref().map(|m| Move::parse(m).unwrap()).unwrap_or(Move::NONE);
    core.set_flag(F_EXPANDED, r.expanded);
    core.set_flag(F_BLACK_TO_MOVE, r.fen.split_whitespace().nth(1) == Some("b"));
    let ext = Ext {
        nodes_invested: r.nodes_invested,
        time_invested: r.time_invested,
        depth_invested: r.depth_invested as i32,
        visits: r.visits as i32,
        ..Ext::default()
    };
    (core, ext)
}

/// Rows (real keys: sha256 of their FEN) and edges copied into a store in
/// one commit; returns the store and the ids by key.
pub fn to_store(
    dir: &std::path::Path,
    rows: &[PositionRow],
    edges: &[(Key32, Key32, String)],
) -> (av2_store::Store, HashMap<Key32, PosId>) {
    let mut store = av2_store::Store::create(dir, test_config()).unwrap();
    let mut b = store.batch();
    let mut ids = HashMap::new();
    for r in rows {
        let key = av2_model::Key(r.key);
        assert_eq!(av2_model::Key::of_canonical_fen(&r.fen), key, "row key is the FEN's");
        let (core, ext) = core_ext(r);
        let id = b.create(key.fingerprint(), Some(&r.fen), core).unwrap();
        if !ext.is_default() {
            b.put_ext(id, ext).unwrap();
        }
        ids.insert(r.key, id);
    }
    let mut out: HashMap<Key32, Vec<Edge>> = HashMap::new();
    let mut order: Vec<Key32> = Vec::new();
    for (p, c, uci) in edges {
        if !out.contains_key(p) {
            order.push(*p);
        }
        out.entry(*p).or_default().push(Edge { child: ids[c], mv: Move::parse(uci).unwrap() });
    }
    for p in order {
        b.set_children(ids[&p], &out[&p]).unwrap();
    }
    store.commit(b, b"av2-map test rows").unwrap();
    (store, ids)
}

/// A map source over any graph, with v1's priorities and open tasks.
pub struct Source<'a> {
    pub g: &'a dyn GraphRead,
    pub priority: &'a HashMap<PosId, f64>,
    pub tasks: &'a HashMap<PosId, (u64, u64)>,
}

impl MapSource for Source<'_> {
    fn graph(&self) -> &dyn GraphRead {
        self.g
    }
    fn priority(&self, id: PosId) -> f64 {
        self.priority.get(&id).copied().unwrap_or(0.0)
    }
    fn open_tasks(&self, id: PosId) -> (u64, u64) {
        self.tasks.get(&id).copied().unwrap_or((0, 0))
    }
}

/// A v1 position row from its JSON (the export's `row`).
pub fn row_from_json(v: &serde_json::Value) -> PositionRow {
    let s = |k: &str| v[k].as_str().map(str::to_string);
    let i = |k: &str| v[k].as_i64();
    PositionRow {
        key: hexkey(v["key"].as_str().unwrap()),
        fen: s("fen").unwrap(),
        eval_cp: i("eval_cp"),
        backed_eval: i("backed_eval"),
        status: av2_model::Status::from_v1(v["status"].as_str().unwrap_or("UNKNOWN")).unwrap(),
        closure: s("closure").map(|c| av2_model::Closure::from_v1(&c).unwrap()).unwrap_or_default(),
        proof: s("proof").map(|c| av2_model::Proof::from_v1(&c).unwrap()).unwrap_or_default(),
        best_move: s("best_move"),
        depth_invested: i("depth_invested").unwrap_or(0),
        nodes_invested: v["nodes_invested"].as_u64().unwrap_or(0),
        time_invested: v["time_invested"].as_f64().unwrap_or(0.0),
        visits: i("visits").unwrap_or(0),
        priority: v["priority"].as_f64().unwrap_or(0.0),
        expanded: v["expanded"].as_bool().unwrap_or(false),
    }
}
