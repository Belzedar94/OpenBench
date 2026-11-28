//! The api-golden fixture of 28-Nov-2026 (`tests/golden/v1-20261128/`) as
//! both sides of a shadow: v1 is the fixture's rows and recorded answers
//! ([`crate::v1::Fixed`]), v2 a real av2-store built from the same rows
//! ([`build_store`]).  With nothing changed, every comparison is equal;
//! [`perturb`] then changes v2 in the shapes the classes describe, which is
//! what the sample report and the end-to-end test run on.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use av2_model::record::NO_CP;
use av2_model::{Edge, GraphRead, GraphWrite, Move, PosId, Proof, key::Key};
use av2_store::{Archive, Config, Store};
use av2_view::source::ViewSource;
use flate2::read::GzDecoder;
use serde_json::Value;

use crate::compare::{Edges, id_of};
use crate::obs::Row;
use crate::v1::Fixed;

pub fn golden_dir() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/golden/v1-20261128"))
}

fn gz_lines(path: &Path) -> Result<Vec<String>, String> {
    let f = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut out = Vec::new();
    for l in BufReader::new(GzDecoder::new(f)).lines() {
        let l = l.map_err(|e| format!("{}: {e}", path.display()))?;
        if !l.trim().is_empty() {
            out.push(l);
        }
    }
    Ok(out)
}

/// One fixture position with its two JSON columns as v1's exact text.
#[derive(Clone, Debug)]
pub struct FixRow {
    pub row: Row,
    pub analysis: Option<String>,
    pub passes: Option<String>,
    pub time_invested: Option<f64>,
}

#[derive(Clone, Debug, Default)]
pub struct Golden {
    /// Every row (fixture positions and their children), by key.
    pub rows: BTreeMap<String, FixRow>,
    /// The fixture positions (whose edges and answers were recorded).
    pub positions: Vec<String>,
    /// Positions still answering as recorded when the rows were read.
    pub consistent: HashSet<String>,
    pub edges: BTreeMap<String, Edges>,
    /// Edges in fixture order: (edge id, parent, move, child).
    pub edge_list: Vec<(i64, String, String, String)>,
    /// Deepest COMPLETED budget by key.
    pub searched: HashMap<String, u64>,
    /// Plain `api/query` answers (status 200) of consistent positions, by
    /// canonical FEN.
    pub bodies: HashMap<String, String>,
}

impl Golden {
    pub fn load(dir: &Path) -> Result<Golden, String> {
        let mut g = Golden::default();
        for line in gz_lines(&dir.join("fixture-rows.jsonl.gz"))? {
            let v: Value = serde_json::from_str(&line).map_err(|e| e.to_string())?;
            match v["kind"].as_str().unwrap_or("") {
                "position" | "child" => {
                    let row = v["row"].as_object().cloned().ok_or("row")?;
                    let key = row["key"].as_str().ok_or("key")?.to_string();
                    if v["kind"] == "position" {
                        g.positions.push(key.clone());
                    }
                    if g.rows.contains_key(&key) {
                        continue;
                    }
                    // The exact text of the JSON columns (key order and number
                    // text go back out verbatim in the answers).
                    let ordered = av2_view::json::parse(&line)?;
                    let r = ordered.get("row").ok_or("row")?;
                    let take = |name: &str| r.get(name).filter(|j| !matches!(j, av2_view::json::Json::Null)).map(|j| j.dumps());
                    let time_invested = match r.get("time_invested") {
                        Some(av2_view::json::Json::Num(t)) => t.parse::<f64>().ok(),
                        _ => None,
                    };
                    let mut row = row;
                    if let Some(n) = time_invested.and_then(serde_json::Number::from_f64) {
                        // serde_json's default float parser can be one ulp off.
                        row.insert("time_invested".into(), Value::Number(n));
                    }
                    let fr = FixRow { row, analysis: take("last_analysis"), passes: take("analysis_passes"), time_invested };
                    g.rows.insert(key, fr);
                }
                "edge" => {
                    let r = &v["row"];
                    let (p, m, c) = (
                        r["parent_id"].as_str().unwrap_or("").to_string(),
                        r["move_uci"].as_str().unwrap_or("").to_string(),
                        r["child_id"].as_str().unwrap_or("").to_string(),
                    );
                    g.edges.entry(p.clone()).or_default().insert(m.clone(), c.clone());
                    g.edge_list.push((r["id"].as_i64().unwrap_or(0), p, m, c));
                }
                "searched" => {
                    let (Some(k), Some(b)) = (v["key"].as_str(), v["budget_nodes"].as_u64()) else { continue };
                    let slot = g.searched.entry(k.to_string()).or_insert(b);
                    *slot = (*slot).max(b);
                }
                "consistency" if v["consistent"].as_bool() == Some(true) => {
                    g.consistent.insert(v["key"].as_str().unwrap_or("").to_string());
                }
                _ => {}
            }
        }
        g.positions.dedup();
        for line in gz_lines(&dir.join("responses.jsonl.gz"))? {
            let r: av2_compat::golden::Record = serde_json::from_str(&line).map_err(|e| e.to_string())?;
            if r.endpoint != "query" || r.method != "GET" || r.status != 200 || r.query.iter().any(|(k, _)| k == "opening") {
                continue;
            }
            let Some(fen) = r.query.iter().rev().find(|(k, _)| k == "fen").map(|(_, v)| v.clone()) else { continue };
            let Ok(canonical) = av2_view::fen::parse_public_fen(&fen) else { continue };
            let key = Key::of_canonical_fen(&canonical).to_hex();
            if g.consistent.contains(&key) {
                g.bodies.insert(canonical, r.body);
            }
        }
        Ok(g)
    }

    /// Every key with a row, fixture positions first.
    pub fn keys(&self) -> Vec<String> {
        let mut out = self.positions.clone();
        let have: HashSet<&String> = self.positions.iter().collect();
        out.extend(self.rows.keys().filter(|k| !have.contains(k)).cloned());
        out
    }

    /// The v1 side: the rows, the edges of the fixture positions, the answers.
    pub fn v1(&self) -> Fixed {
        Fixed {
            ids: None,
            rows: self.rows.iter().map(|(k, r)| (k.clone(), r.row.clone())).collect(),
            edges: self.edges.iter().map(|(k, e)| (k.clone(), e.clone())).collect(),
            bodies: self.bodies.clone(),
        }
    }
}

/// A store configuration for small throw-away stores.
pub fn small_config() -> Config {
    Config {
        durable: false,
        seg_bytes: 4 << 20,
        prealloc: false,
        background_checkpoint: false,
        archive: Archive::Delete,
        shard_bits: 4,
        initial_positions: 8192,
        km_compact_min: 1 << 20,
        ..Config::default()
    }
}

/// Build a v2 store in `dir` holding the fixture's rows and edges.
pub fn build_store(dir: &Path, g: &Golden) -> Result<Store, String> {
    let mut store = Store::create(dir, small_config()).map_err(|e| e.to_string())?;
    let mut b = store.batch();
    let mut ids: HashMap<String, PosId> = HashMap::new();
    for (key, fr) in &g.rows {
        let mut row = fr.row.clone();
        row.remove("last_analysis");
        row.remove("analysis_passes");
        let enc = av2_shim::v1::encode(&row).map_err(|e| format!("{key}: {e:?}"))?;
        let fp = Key::from_hex(key).map_err(|e| format!("{key}: {e:?}"))?.fingerprint();
        let id = b.create(fp, enc.fen.as_deref(), enc.core).map_err(|e| e.to_string())?;
        let mut ext = enc.ext;
        if let Some(t) = fr.time_invested {
            ext.time_invested = t;
        }
        if let Some(a) = &fr.analysis {
            ext.analysis = b.put_blob(a.as_bytes()).map_err(|e| e.to_string())?;
        }
        if let Some(p) = fr.passes.as_ref().filter(|p| p.as_str() != "[]") {
            ext.passes = b.put_blob(p.as_bytes()).map_err(|e| e.to_string())?;
        }
        if let Some(w) = &enc.won_line {
            ext.won_line = b.put_blob(w).map_err(|e| e.to_string())?;
        }
        if !ext.is_default() {
            b.put_ext(id, ext).map_err(|e| e.to_string())?;
        }
        ids.insert(key.clone(), id);
    }
    // Edges in v1's id order, as the loader gives them.
    let mut list = g.edge_list.clone();
    list.sort_by_key(|e| e.0);
    let mut blocks: BTreeMap<PosId, Vec<Edge>> = BTreeMap::new();
    for (_, p, m, c) in &list {
        let (Some(&pi), Some(&ci), Ok(mv)) = (ids.get(p), ids.get(c), Move::parse(m)) else { continue };
        blocks.entry(pi).or_default().push(Edge { child: ci, mv });
    }
    for (p, es) in blocks {
        b.set_children(p, &es).map_err(|e| e.to_string())?;
    }
    store.commit(b, &[]).map_err(|e| e.to_string())?;
    Ok(store)
}

/// A view source over a store reader's view with the fixture's searched
/// budgets.
pub struct WithSearched<'a> {
    pub graph: &'a dyn GraphRead,
    pub searched: &'a HashMap<String, u64>,
}

impl ViewSource for WithSearched<'_> {
    fn graph(&self) -> &dyn GraphRead {
        self.graph
    }
    fn searched_budget(&self, id: PosId) -> Option<u64> {
        self.searched.get(&crate::compare::key_of(self.graph, id)).copied()
    }
}

/// The v2 side of the fixture: a store reader plus the searched budgets.
pub struct FixtureV2 {
    pub reader: av2_store::Reader,
    pub searched: HashMap<String, u64>,
}

impl crate::pass::V2Read for FixtureV2 {
    fn read_dyn(&self, f: &mut dyn FnMut(&dyn ViewSource)) {
        self.reader.read(|v| f(&WithSearched { graph: v, searched: &self.searched }));
    }
}

/// What [`perturb`] changed, by the class each change should land in.
#[derive(Clone, Debug, Default)]
pub struct Perturbed {
    pub by_class: BTreeMap<&'static str, String>,
    /// `(key, move)`: the `best_move` to give that position in v1's rows.
    pub v1_best_move: Option<(String, String)>,
}

fn standing(g: &dyn GraphRead, id: PosId) -> (u8, Option<u16>, Option<i32>) {
    let c = g.core(id);
    (c.status() as u8, c.mate(), av2_rules::conv::best_known_eval(&c))
}

/// Change v2 in the shapes of the classes, one position each (positions
/// chosen deterministically):
/// - `D1-mate-proof`: a decisive ENGINE proof becomes ANDOR;
/// - `D3-tie-order`: `best_move` (and `backed_move` if equal) moves to a
///   child that stands equal;
/// - `DEV-DTM-1`: on **v1's** side, `best_move` of a decisive position moves
///   to a child of the same status whose `mate_in` is not `mate_in - 1`
///   (a v1 row that contradicts itself; v2 keeps the move the distance
///   comes from): returned in [`Perturbed::v1_best_move`] for the caller's
///   v1 rows;
/// - `D4-claim-on-edge`: an unsearched child's claimed `eval_cp` is dropped;
/// - `unexplained`: a `backed_eval` moves by 37 cp.
pub fn perturb(store: &mut Store, g: &Golden) -> Result<Perturbed, String> {
    let reader = store.reader();
    let plan: Vec<(&'static str, String, Change)> = reader.read(|v| plan(v, g));
    let mut b = store.batch();
    let mut out = Perturbed::default();
    for (class, key, change) in plan {
        match change {
            Change::V2(core) => {
                let id = id_of(&b, &key).ok_or("planned key not in the store")?;
                b.put_core(id, core).map_err(|e| e.to_string())?;
            }
            Change::V1BestMove(mv) => out.v1_best_move = Some((key.clone(), mv.to_uci())),
        }
        out.by_class.insert(class, key);
    }
    store.commit(b, &[]).map_err(|e| e.to_string())?;
    Ok(out)
}

/// One planned change.
#[derive(Clone, Copy, Debug)]
enum Change {
    V2(av2_model::Core),
    V1BestMove(Move),
}

/// What [`demo`] did and found.
pub struct Demo {
    pub perturbed: Perturbed,
    /// Changed in v2 for the first pass only (v2 behind, then caught up).
    pub caught_up: String,
    /// Changed in v1 between the passes (never holds still).
    pub moving: String,
    pub passes: Vec<crate::pass::PassSummary>,
    pub report: crate::report::DayReport,
    pub gate: crate::report::Gate,
}

/// Two passes over the fixture with v2 perturbed (see [`perturb`]), 700 s
/// apart on the UTC day of `t0`, then the day's report, written under `out`.
pub fn demo(out: &Path, store_dir: &Path, t0: u64, exp: &crate::classify::Expectations) -> Result<Demo, String> {
    let g = Golden::load(&golden_dir())?;
    let mut store = build_store(store_dir, &g)?;
    let perturbed = perturb(&mut store, &g)?;
    let used: HashSet<&String> = perturbed.by_class.values().collect();
    // Two quiet children (no recorded answer of a parent shows them).
    let mut parents_with_body: HashSet<&String> = HashSet::new();
    let with_body: HashSet<String> = g.bodies.keys().map(|f| Key::of_canonical_fen(f).to_hex()).collect();
    for (p, es) in &g.edges {
        if with_body.contains(p) {
            parents_with_body.extend(es.values());
        }
    }
    let mut quiet = g.rows.keys().filter(|k| !used.contains(k) && !parents_with_body.contains(k) && !g.positions.contains(k));
    let caught_up = quiet.next().ok_or("no quiet child")?.clone();
    let moving = quiet.next().ok_or("no second quiet child")?.clone();
    let shift = |store: &mut Store, key: &str, by: i16| -> Result<(), String> {
        let mut b = store.batch();
        let id = id_of(&b, key).ok_or("key not in the store")?;
        let mut c = b.core(id);
        c.eval_cp = if c.eval_cp == NO_CP { by } else { c.eval_cp.saturating_add(by) };
        b.put_core(id, c).map_err(|e| e.to_string())?;
        store.commit(b, &[]).map_err(|e| e.to_string())?;
        Ok(())
    };
    shift(&mut store, &caught_up, 5)?;
    let mut v1 = g.v1();
    if let Some((key, mv)) = &perturbed.v1_best_move {
        v1.rows.get_mut(key).ok_or("DEV-DTM-1 key")?.insert("best_move".into(), Value::String(mv.clone()));
    }
    let v2 = FixtureV2 { reader: store.reader(), searched: g.searched.clone() };
    let rules = crate::compare::BodyRules::default_rules()?;
    let mut cfg = crate::pass::Config {
        out: out.to_path_buf(),
        fixed: g.keys(),
        random: 0,
        touched: 0,
        parents: 0,
        roots: vec![g.positions[0].clone()],
        main_line_plies: 4,
        bodies: usize::MAX,
        seed: 7,
        settle_secs: 600,
        max_attempts: 4,
    };
    let mut passes = Vec::new();
    for (i, t) in [t0, t0 + 700].into_iter().enumerate() {
        if i == 1 {
            // v2 caught up on one position; v1 moved on another.
            shift(&mut store, &caught_up, -5)?;
            let r = v1.rows.get_mut(&moving).ok_or("moving key")?;
            let e = r.get("eval_cp").and_then(Value::as_i64).unwrap_or(0);
            r.insert("eval_cp".into(), Value::from(e + 9));
            cfg.fixed.clear();
        } else {
            let r = v1.rows.get_mut(&moving).ok_or("moving key")?;
            let e = r.get("eval_cp").and_then(Value::as_i64).unwrap_or(0);
            r.insert("eval_cp".into(), Value::from(e + 3));
        }
        let mut no_ids = || -> Option<crate::obs::Ids> { None };
        let mut bodies = v1.clone();
        let mut inp = crate::pass::Inputs {
            v1_rows: &mut v1,
            v1_bodies: Some(&mut bodies),
            v2: &v2,
            v2_ids: &mut no_ids,
            touched: Vec::new(),
            body_rules: Some(&rules),
        };
        passes.push(crate::pass::run(&cfg, &mut inp, t)?);
    }
    let th = crate::report::Thresholds { min_positions: 100, min_passes: 2, settle_secs: 600 };
    let day = crate::obs::day_of(t0);
    let report = crate::report::build(out, &day, exp, &th, t0 + 800);
    let gate = crate::report::write(out, &report, None)?;
    drop(v2);
    drop(store);
    Ok(Demo { perturbed, caught_up, moving, passes, report, gate })
}

fn plan(v: &dyn GraphRead, g: &Golden) -> Vec<(&'static str, String, Change)> {
    let mut out = Vec::new();
    let mut used: HashSet<String> = HashSet::new();
    let mut buf = Vec::new();
    let with_body: HashSet<String> = g.bodies.keys().map(|f| Key::of_canonical_fen(f).to_hex()).collect();
    let mut sorted = g.positions.clone();
    sorted.sort();
    // D1
    for k in &sorted {
        let Some(id) = id_of(v, k) else { continue };
        let mut c = v.core(id);
        if c.proof() == Proof::Engine && !c.is_open() {
            c.set_status(c.status(), c.closure(), Proof::AndOr);
            out.push((crate::classify::D1_MATE_PROOF, k.clone(), Change::V2(c)));
            used.insert(k.clone());
            break;
        }
    }
    // D3 and DEV-DTM-1
    let mut tie_done = false;
    let mut own_done = false;
    for k in &sorted {
        if used.contains(k) || (tie_done && own_done) {
            continue;
        }
        let Some(id) = id_of(v, k) else { continue };
        let c = v.core(id);
        if c.best_move.is_none() {
            continue;
        }
        buf.clear();
        v.children(id, &mut buf);
        let Some(best) = buf.iter().find(|e| e.mv == c.best_move).copied() else { continue };
        let want = standing(v, best.child);
        if !tie_done
            && want.2.is_some()
            && let Some(alt) = buf.iter().find(|e| e.mv != best.mv && standing(v, e.child) == want)
        {
            let mut n = c;
            if n.backed_move == n.best_move {
                n.backed_move = alt.mv;
            }
            n.best_move = alt.mv;
            out.push((crate::classify::D3_TIE_ORDER, k.clone(), Change::V2(n)));
            used.insert(k.clone());
            tie_done = true;
            continue;
        }
        // DEV-DTM-1 is a v1 row whose move contradicts its distance: made on
        // v1's side (v2 keeps the move the distance comes from).
        let m = c.mate();
        let gives = |e: &Edge| {
            let cc = v.core(e.child);
            cc.status() == c.status() && m.is_some_and(|m| cc.mate() == Some(m.wrapping_sub(1)))
        };
        if !own_done
            && !c.is_open()
            && gives(&best)
            && let Some(alt) = buf.iter().find(|e| {
                let cc = v.core(e.child);
                e.mv != best.mv && cc.status() == c.status() && cc.mate().is_some() && !gives(e)
            })
        {
            out.push((crate::classify::DEV_DTM_1, k.clone(), Change::V1BestMove(alt.mv)));
            used.insert(k.clone());
            own_done = true;
        }
    }
    // D4: a claim whose parents answer no recorded body (their move rows
    // would show the change, which the classes do not follow into parents).
    let mut parents: HashMap<&String, Vec<&String>> = HashMap::new();
    for (p, es) in &g.edges {
        for c in es.values() {
            parents.entry(c).or_default().push(p);
        }
    }
    for (k, fr) in &g.rows {
        let r = &fr.row;
        let claim = r["status"] == "UNKNOWN" && !r["eval_cp"].is_null() && r["nodes_invested"] == 0 && r["backed_nodes"] == 0;
        let quiet = parents.get(k).is_none_or(|ps| ps.iter().all(|p| !with_body.contains(*p)));
        if claim && quiet && !used.contains(k) {
            let Some(id) = id_of(v, k) else { continue };
            let mut c = v.core(id);
            c.eval_cp = NO_CP;
            out.push((crate::classify::D4_CLAIM, k.clone(), Change::V2(c)));
            used.insert(k.clone());
            break;
        }
    }
    // Unexplained
    for k in &sorted {
        let Some(id) = id_of(v, k) else { continue };
        let mut c = v.core(id);
        if !used.contains(k) && c.backed().is_some() && c.is_open() {
            c.backed_eval = c.backed_eval.saturating_add(37);
            out.push((crate::classify::UNEXPLAINED, k.clone(), Change::V2(c)));
            break;
        }
    }
    out
}
