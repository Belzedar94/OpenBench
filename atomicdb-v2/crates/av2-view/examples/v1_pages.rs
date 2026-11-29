//! Live v1 explorer pages against av2-view, row by row.
//!
//! Input: the JSON lines `tools/view/sample_v1_pages.py` writes on
//! production: for each sampled position, the parsed rows of its v1 explorer
//! page and, read right after, the rows that page was drawn from (the
//! position, its children, the reverse walk to the start position, the
//! children's backed_move chains, searched budgets, work in flight, open
//! claims, pn/dn).  They are loaded into a real av2-store; for every page
//! the explorer table is computed on v1's route (the canonical line from
//! the start position) and compared field by field.  Also times the
//! canonical-line walk of `?opening=1` (96 plies) on each position.
//!
//! ```text
//! cargo run --release -p av2-view --example v1_pages -- <sample.jsonl>
//! ```

#[path = "../tests/common/mod.rs"]
mod common;

use av2_model::key::Key;
use av2_model::{GraphRead, PosId};
use av2_shim::{EdgeRow, ShimGraph};
use av2_view::explorer::{ExplorerRow, explorer_table};
use av2_view::lineage::{EXPLORER_LINE_PLIES, LINEAGE_SEARCH_MAX_PLIES, line_to_root};
use av2_view::lines::LineBudget;
use av2_view::source::{ClaimKind, PendingSet, ViewSource};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::BufRead;
use std::time::Instant;

struct Src<'a> {
    g: &'a dyn GraphRead,
    searched: &'a HashMap<PosId, u64>,
    pending: &'a HashMap<PosId, PendingSet>,
    claims: &'a HashMap<PosId, ClaimKind>,
    proofs: &'a HashMap<PosId, (u64, u64)>,
}

impl ViewSource for Src<'_> {
    fn graph(&self) -> &dyn GraphRead {
        self.g
    }
    fn searched_budget(&self, id: PosId) -> Option<u64> {
        self.searched.get(&id).copied()
    }
    fn pending(&self, id: PosId) -> PendingSet {
        self.pending.get(&id).copied().unwrap_or_default()
    }
    fn open_claim(&self, id: PosId) -> Option<ClaimKind> {
        self.claims.get(&id).copied()
    }
    fn proof_numbers(&self, id: PosId) -> Option<(u64, u64)> {
        self.proofs.get(&id).copied()
    }
}

/// What one v1 row says, in the words the page prints.
#[derive(Debug, PartialEq, Clone, Default)]
struct Shown {
    uci: String,
    chip: String,
    state: String,
    value: String,
    marks: Vec<String>,
    claim_note: Option<String>,
    proof: String,
    depth: String,
    linked: bool,
}

fn from_v1(r: &Value) -> Shown {
    let cells: Vec<String> = r["cells"].as_array().unwrap().iter().map(|c| c.as_str().unwrap_or("").trim().to_string()).collect();
    let marks: Vec<String> = r["marks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            let cls = m[0].as_str().unwrap_or("");
            let text = m[2].as_str().unwrap_or("").replace('\u{a0}', " ");
            let kind = if cls.contains("pending-mark") {
                "pending"
            } else if cls.contains("claim-mark") {
                "claim"
            } else if cls.contains("line-returns") {
                "returns"
            } else if cls.contains("repeat-draw") {
                "repeat-draw"
            } else if cls.contains("eval-borrowed") {
                "borrowed"
            } else {
                "chip"
            };
            format!("{kind}:{}", text.split_whitespace().collect::<Vec<_>>().join(" "))
        })
        .collect();
    // The state cell's text carries the pending and claim words after it.
    let mut state = cells.get(2).cloned().unwrap_or_default();
    for m in &marks {
        if let Some(t) = m.strip_prefix("pending:").or_else(|| m.strip_prefix("claim:"))
            && let Some(s) = state.strip_suffix(t)
        {
            state = s.trim().to_string();
        }
    }
    let value = match r.get("cp").and_then(Value::as_str) {
        Some(cp) => cp.to_string(),
        None => {
            let c = cells.get(3).cloned().unwrap_or_default();
            if c.starts_with('M') || c.starts_with("-M") {
                c.split(|ch: char| !(ch == '-' || ch == 'M' || ch.is_ascii_digit())).next().unwrap_or("").to_string()
            } else if c.starts_with("not analysed") {
                "-".into()
            } else {
                c
            }
        }
    };
    Shown {
        uci: r["uci"].as_str().unwrap_or("").to_string(),
        chip: r.get("chip").and_then(Value::as_str).unwrap_or("").to_string(),
        state: state.split_whitespace().collect::<Vec<_>>().join(" "),
        value,
        marks,
        claim_note: r.get("claim").and_then(Value::as_str).map(str::to_string),
        proof: cells.get(4).cloned().unwrap_or_default(),
        depth: cells.get(5).cloned().unwrap_or_default(),
        linked: r["linked"].as_bool().unwrap_or(false),
    }
}

fn from_v2(r: &ExplorerRow, arrow: Option<&str>) -> Shown {
    let m = &r.row;
    let mut marks = Vec::new();
    if let Some((label, _)) = r.pending {
        marks.push(format!("pending:{label}"));
    }
    if let Some((label, _)) = r.claim_mark {
        marks.push(format!("claim:{label}"));
    }
    let has_value = m.mate.is_some() || m.score.is_some();
    if has_value {
        if r.backed {
            marks.push(format!("chip:{} {}", if r.backed_light { "walked" } else { "backed" }, m.backed_plies));
        }
        if m.borrowed {
            marks.push("borrowed:borrowed".into());
        }
        if r.blocked {
            if m.repetition && arrow == Some(m.uci.as_str()) {
                marks.push("repeat-draw:repeat = draw".into());
            }
        } else if m.repetition {
            marks.push("chip:repetition".into());
        } else if m.returns {
            let words = match &r.returning {
                Some(w) => format!("returns after {}{} in {}", w.lead, w.short_san, w.plies),
                None => "returns".into(),
            };
            marks.push(format!("returns:{}", words.split_whitespace().collect::<Vec<_>>().join(" ")));
        }
    }
    let state = match (m.status, m.unexplored) {
        (_, true) => "unexplored".to_string(),
        (av2_model::Status::Unknown, _) => "unsolved".to_string(),
        (s, _) => format!("{} {}", s.v1(), m.closure.v1()).trim().to_string(),
    };
    Shown {
        uci: m.uci.clone(),
        chip: r.css.to_string(),
        state,
        value: match (&r.mate_str, m.score) {
            (Some(s), _) => s.clone(),
            (None, Some(s)) => s.to_string(),
            (None, None) => "-".into(),
        },
        marks,
        claim_note: r.claim.clone(),
        proof: match (&r.pn_h, &r.dn_h) {
            (Some(p), Some(d)) => format!("{p} / {d}"),
            _ => String::new(),
        },
        depth: r.searched_h.clone().unwrap_or_else(|| "-".into()),
        linked: !r.blocked,
    }
}

fn main() {
    let path = std::env::args().nth(1).expect("sample.jsonl");
    let f = std::io::BufReader::new(std::fs::File::open(&path).unwrap());
    let mut rows: BTreeMap<String, serde_json::Map<String, Value>> = BTreeMap::new();
    let mut edges: BTreeMap<(String, String), EdgeRow> = BTreeMap::new();
    let mut pages: Vec<Value> = Vec::new();
    let mut searched_k: HashMap<String, u64> = HashMap::new();
    let mut pending_k: HashMap<String, PendingSet> = HashMap::new();
    let mut claims_k: HashMap<String, ClaimKind> = HashMap::new();
    let mut proofs_k: HashMap<String, (u64, u64)> = HashMap::new();
    for line in f.lines() {
        let line = line.unwrap();
        if line.trim().is_empty() {
            continue;
        }
        let v: Value = serde_json::from_str(&line).unwrap();
        match v["kind"].as_str().unwrap() {
            "position" => {
                let r = v["row"].as_object().unwrap().clone();
                rows.insert(r["key"].as_str().unwrap().to_string(), r);
            }
            "edge" => {
                let r = &v["row"];
                let p = r["parent_id"].as_str().unwrap().to_string();
                let m = r["move_uci"].as_str().unwrap().to_string();
                edges.insert(
                    (p.clone(), m.clone()),
                    EdgeRow { id: r["id"].as_i64(), parent: p, mv: m, child: r["child_id"].as_str().unwrap().to_string() },
                );
            }
            "page" => pages.push(v),
            "searched" => {
                searched_k.insert(v["key"].as_str().unwrap().into(), v["budget_nodes"].as_u64().unwrap());
            }
            "pending" => {
                let s = pending_k.entry(v["key"].as_str().unwrap().into()).or_default();
                match v["state"].as_str().unwrap() {
                    "PENDING" => s.queued = true,
                    "LEASED" => s.running = true,
                    _ => s.writing = true,
                }
            }
            "claim" => {
                let k = v["key"].as_str().unwrap().to_string();
                let kind = if v["kind"] == "MATE" { ClaimKind::Mate } else { ClaimKind::Tb };
                if claims_k.get(&k) != Some(&ClaimKind::Mate) {
                    claims_k.insert(k, kind);
                }
            }
            "proof" => {
                proofs_k.insert(v["key"].as_str().unwrap().into(), (v["pn"].as_u64().unwrap(), v["dn"].as_u64().unwrap()));
            }
            _ => {}
        }
    }
    let known: HashSet<&String> = rows.keys().collect();
    let edge_rows: Vec<EdgeRow> = edges.into_values().filter(|e| known.contains(&e.parent) && known.contains(&e.child)).collect();
    eprintln!("{} positions, {} edges, {} pages", rows.len(), edge_rows.len(), pages.len());
    let shim = ShimGraph::load(rows.into_values().collect(), edge_rows);
    let fx = common::Fixture { g: shim, searched: HashMap::new(), positions: BTreeMap::new() };
    let dir = std::env::temp_dir().join(format!("av2-view-v1pages-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (store, _) = common::to_store(&fx, &dir);
    let reader = store.reader();
    let id_of = |v: &dyn GraphRead, k: &str| v.lookup(&Key::from_hex(k).ok()?.fingerprint());
    let (mut same_pages, mut rows_total, mut rows_same) = (0usize, 0usize, 0usize);
    let mut diff_kinds: BTreeMap<String, usize> = BTreeMap::new();
    let mut walk_us: Vec<f64> = Vec::new();
    let mut walk_nodes: Vec<usize> = Vec::new();
    let mut from_root = 0usize;
    // Warm-up: the first walk pays the move generator's initialisation.
    reader.read(|v| {
        if let Some(id) = pages.first().and_then(|p| id_of(v, p["key"].as_str().unwrap())) {
            line_to_root(v, id, LINEAGE_SEARCH_MAX_PLIES);
        }
    });
    for page in &pages {
        let key = page["key"].as_str().unwrap();
        reader.read(|v| {
            let map_ids =
                |m: &HashMap<String, u64>| -> HashMap<PosId, u64> { m.iter().filter_map(|(k, b)| id_of(v, k).map(|i| (i, *b))).collect() };
            let searched = map_ids(&searched_k);
            let pending: HashMap<PosId, PendingSet> = pending_k.iter().filter_map(|(k, s)| id_of(v, k).map(|i| (i, *s))).collect();
            let claims: HashMap<PosId, ClaimKind> = claims_k.iter().filter_map(|(k, s)| id_of(v, k).map(|i| (i, *s))).collect();
            let proofs: HashMap<PosId, (u64, u64)> = proofs_k.iter().filter_map(|(k, s)| id_of(v, k).map(|i| (i, *s))).collect();
            let src = Src { g: v, searched: &searched, pending: &pending, claims: &claims, proofs: &proofs };
            let Some(id) = id_of(v, key) else {
                *diff_kinds.entry("position missing".into()).or_default() += 1;
                return;
            };
            // `?opening=1`: the canonical-line walk, 96 plies.
            let t = Instant::now();
            let deep = line_to_root(v, id, LINEAGE_SEARCH_MAX_PLIES);
            walk_us.push(t.elapsed().as_secs_f64() * 1e6);
            walk_nodes.push(deep.as_ref().map(|l| l.steps.len()).unwrap_or(0));
            if deep.as_ref().is_some_and(|l| l.from_root()) {
                from_root += 1;
            } else {
                eprintln!(
                    "[{}] canonical line does not reach the start position in the extract ({} plies)",
                    &key[..12],
                    deep.as_ref().map(|l| l.steps.len()).unwrap_or(0)
                );
            }
            let lin = line_to_root(v, id, EXPLORER_LINE_PLIES);
            let route: Option<Vec<PosId>> =
                lin.as_ref().filter(|l| l.from_root()).map(|l| std::iter::once(l.top).chain(l.steps.iter().map(|s| s.1)).collect());
            let t2 = explorer_table(&src, id, route.as_deref(), None, &mut LineBudget::default());
            let v1_rows: Vec<Shown> = page["rows"].as_array().unwrap().iter().map(from_v1).collect();
            let v2_rows: Vec<Shown> = t2.rows.iter().map(|r| from_v2(r, t2.arrow.as_deref())).collect();
            // v1's table also lists off-tree moves ("not in tree"); compare the tree rows.
            let v1_tree: Vec<&Shown> = v1_rows.iter().filter(|r| r.state != "not in tree").collect();
            let mut page_same = true;
            if v1_tree.iter().map(|r| &r.uci).collect::<Vec<_>>() != v2_rows.iter().map(|r| &r.uci).collect::<Vec<_>>() {
                page_same = false;
                *diff_kinds.entry("order".into()).or_default() += 1;
                eprintln!(
                    "[{}] order v1 {:?}\n            v2 {:?}",
                    &key[..12],
                    v1_tree.iter().map(|r| &r.uci).collect::<Vec<_>>(),
                    v2_rows.iter().map(|r| &r.uci).collect::<Vec<_>>()
                );
            }
            let best = page["best"].as_str().filter(|b| !b.is_empty());
            if best != t2.arrow.as_deref() {
                page_same = false;
                *diff_kinds.entry("arrow".into()).or_default() += 1;
                eprintln!("[{}] arrow v1 {best:?} v2 {:?}", &key[..12], t2.arrow);
            }
            let summary_v1 = page["summary"].as_str().unwrap_or("").trim_start_matches("moves ").to_string();
            let summary_v2 = t2.moves_summary.trim_start_matches("Moves here: ").to_string();
            if summary_v1 != summary_v2 {
                page_same = false;
                *diff_kinds.entry("summary".into()).or_default() += 1;
                eprintln!("[{}] summary v1 {summary_v1:?} v2 {summary_v2:?}", &key[..12]);
            }
            for r2 in &v2_rows {
                rows_total += 1;
                let Some(r1) = v1_tree.iter().find(|r| r.uci == r2.uci) else {
                    *diff_kinds.entry("row missing in v1".into()).or_default() += 1;
                    page_same = false;
                    continue;
                };
                let mut fields = Vec::new();
                if r1.chip != r2.chip {
                    fields.push("css");
                }
                if r1.state != r2.state {
                    fields.push("state");
                }
                if r1.value != r2.value {
                    fields.push("value");
                }
                if r1.marks != r2.marks {
                    fields.push("marks");
                }
                if r1.claim_note != r2.claim_note {
                    fields.push("claim");
                }
                if r1.proof != r2.proof {
                    fields.push("pn/dn");
                }
                if r1.depth != r2.depth {
                    fields.push("depth");
                }
                if r1.linked != r2.linked {
                    fields.push("blocked");
                }
                if fields.is_empty() {
                    rows_same += 1;
                } else {
                    page_same = false;
                    for f in &fields {
                        *diff_kinds.entry(format!("row {f}")).or_default() += 1;
                    }
                    eprintln!("[{}] {} differs in {:?}\n    v1 {:?}\n    v2 {:?}", &key[..12], r2.uci, fields, r1, r2);
                }
            }
            if page_same {
                same_pages += 1;
            }
        });
    }
    println!("pages identical: {same_pages}/{}", pages.len());
    println!("rows identical: {rows_same}/{rows_total}");
    for (k, n) in &diff_kinds {
        println!("  {k}: {n}");
    }
    walk_us.sort_by(|a, b| a.partial_cmp(b).unwrap());
    if !walk_us.is_empty() {
        let q = |p: f64| walk_us[((walk_us.len() - 1) as f64 * p).round() as usize];
        let plies: f64 = walk_nodes.iter().sum::<usize>() as f64 / walk_nodes.len() as f64;
        println!(
            "?opening=1 line walk (96 plies), {} positions ({from_root} reach the start position), mean depth {plies:.1} plies: p50 {:.0} us, p90 {:.0} us, max {:.0} us",
            walk_us.len(),
            q(0.5),
            q(0.9),
            q(1.0)
        );
    }
    drop(reader);
    store.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
