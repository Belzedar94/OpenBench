//! av2-impact: a read-only estimate of what the current value rules would
//! change on a store, run beside its live writer.
//!
//! ```text
//! av2-impact --db DIR [--every 100] [--offset 0] [--limit 0] [--batch 500]
//!            [--examples 8] [--json OUT]
//! ```
//!
//! It maps the files of `DIR/graph` read-only (`Maps::open_read_only`: no log
//! replay, no checkpoint, no write, no lock) and reads one position in
//! `--every` (from `--offset`; `--limit` caps the ids read, 0 = all).  The
//! graph it sees is the writer's on disk at that moment, so a batch being
//! applied may be half visible: this is an estimate, scaled up by `--every`.
//!
//! Probe `stale`: the rows the stale-backed sweep would look at (open, and
//! expanded or with a backed value: `sweep::rotation_candidate`) that one
//! level of the backed ascent would rewrite now (`stale_backed_rows` with
//! v1's loop rules, in batches of `--batch` ids, as the sweep checks them).
//! With the noise cut gone (D2) this is what the recompute pass rewrites
//! before the climbs above it.  Reported by the kind of change (value, move,
//! plies, support) and by how far the value moves.
//!
//! Probe `diet`: the rules that read text (docs/rule-diet.md), each compared
//! with the number that replaces it, on the same rows.
//!
//! Output: one JSON object per probe on stdout (and `--json`), with counts,
//! the estimate for the whole store (count x every) and examples by key.
//!
//! `AV2_LEFTOVER_CAP=0` switches math_god's leftover-replies rule (BKD-4.4)
//! off, as on the server: the difference between a run with it and one
//! without is what the rule rewrites.  `AV2_WALKED_ONE_PLY=0` does the same
//! for the walked-value rule (BKD-1.4), and `AV2_LINE_STANDS=0` for the
//! parent's line over a shallower child (BKD-1.5).

use av2_model::record::CORE_SIZE;
use av2_model::{Edge, GraphRead, Key, PosId, Status};
use av2_rules::backed::Backed;
use av2_rules::loops::V1Loops;
use av2_store::mapped::Maps;
use av2_store::view::View;
use av2_tools::{Args, die, emit};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Instant;

/// `sweep::rotation_candidate`, which av2-tools cannot import (av2-server).
fn rotation_candidate(g: &dyn GraphRead, id: PosId) -> bool {
    let c = g.core(id);
    c.status() == Status::Unknown && (c.expanded() || c.backed().is_some())
}

fn key_of(g: &dyn GraphRead, id: PosId) -> String {
    g.fen(id).map(|f| Key::of_canonical_fen(&f).to_hex()).unwrap_or_else(|| format!("id:{}", id.0))
}

fn backed_json(b: &Backed) -> Value {
    json!([b.value, if b.mv.is_none() { Value::Null } else { json!(b.mv.to_uci()) }, b.plies, b.quality])
}

/// The bucket of a stale row: what changes first, and by how much.
fn bucket(s: &Backed, d: &Backed) -> &'static str {
    match (s.value, d.value) {
        (Some(_), None) => "value: some -> none",
        (None, Some(_)) => "value: none -> some",
        (Some(a), Some(b)) if a != b => match (a - b).abs() {
            1..=9 => "value: 1-9 cp",
            10..=49 => "value: 10-49 cp",
            50..=299 => "value: 50-299 cp",
            _ => "value: 300+ cp",
        },
        _ if s.mv != d.mv => "move only",
        _ if s.plies != d.plies => "plies only",
        _ => "support only",
    }
}

#[derive(Default)]
struct Tally {
    counts: BTreeMap<String, u64>,
    examples: BTreeMap<String, Vec<Value>>,
}

impl Tally {
    fn add(&mut self, bucket: &str, example: impl FnOnce() -> Value, keep: usize) {
        *self.counts.entry(bucket.to_string()).or_default() += 1;
        let v = self.examples.entry(bucket.to_string()).or_default();
        if v.len() < keep {
            v.push(example());
        }
    }
    fn json(&self, every: u64) -> Value {
        let est: BTreeMap<&String, u64> = self.counts.iter().map(|(k, v)| (k, v * every)).collect();
        json!({"counts": self.counts, "estimate": est, "examples": self.examples})
    }
}

fn main() {
    let a = Args::parse();
    // The server's switch for math_god's leftover-replies rule (BKD-4.4):
    // run once with `AV2_LEFTOVER_CAP=0` and once without to see what it
    // changes on its own.
    av2_rules::config::set_leftover_cap(std::env::var("AV2_LEFTOVER_CAP").map(|v| v.trim() != "0").unwrap_or(true));
    // The same for the walked-value rule (BKD-1.4): `AV2_WALKED_ONE_PLY=0`.
    av2_rules::config::set_walked_one_ply(std::env::var("AV2_WALKED_ONE_PLY").map(|v| v.trim() != "0").unwrap_or(true));
    // And for the line rule (BKD-1.5): `AV2_LINE_STANDS=0`.
    av2_rules::config::set_line_stands(std::env::var("AV2_LINE_STANDS").map(|v| v.trim() != "0").unwrap_or(true));
    let db = a.path("db");
    let every = a.n("every", 100).max(1);
    let offset = a.n("offset", 0);
    let limit = a.n("limit", 0);
    let batch = a.n("batch", 500).max(1) as usize;
    let keep = a.n("examples", 8) as usize;
    let out = a.get("json").map(std::path::PathBuf::from);
    let maps = Maps::open_read_only(&db.join("graph")).unwrap_or_else(|e| die(&e.to_string()));
    let v = View::new(&maps);
    // Ids past the core file this mapping covers read as empty records:
    // leave out the rows that would read one.
    let covered = maps.f(av2_store::layout::F_CORE).len() / CORE_SIZE as u64;
    let n = v.len().min(covered);
    let stop = if limit > 0 { n.min(offset.saturating_add(limit)) } else { n };
    emit(
        &out,
        &format!(
            "{{\"stage\":\"open\",\"positions\":{},\"covered\":{covered},\"every\":{every},\"from\":{offset},\"to\":{stop}}}",
            v.len()
        ),
    );

    let t0 = Instant::now();
    let mut read = 0u64;
    let mut candidates: Vec<PosId> = Vec::new();
    let mut buf: Vec<Edge> = Vec::new();
    let mut i = offset;
    while i < stop {
        let id = PosId(i);
        i += every;
        read += 1;
        if !rotation_candidate(&v, id) {
            continue;
        }
        buf.clear();
        v.children(id, &mut buf);
        if buf.iter().any(|e| e.child.0 >= n) {
            continue;
        }
        candidates.push(id);
    }

    // Probe `stale`.
    let mut stale = Tally::default();
    let mut kinds: BTreeMap<&str, u64> = BTreeMap::new();
    let mut n_stale = 0u64;
    for chunk in candidates.chunks(batch) {
        for (id, s, d) in av2_rules::ascent::stale_backed_rows(&v, chunk, &mut V1Loops::default()) {
            n_stale += 1;
            let k = if s.value != d.value {
                "value"
            } else if s.mv != d.mv {
                "move"
            } else if s.plies != d.plies {
                "plies"
            } else {
                "support"
            };
            *kinds.entry(k).or_default() += 1;
            stale.add(bucket(&s, &d), || json!({"key": key_of(&v, id), "stored": backed_json(&s), "decided": backed_json(&d)}), keep);
        }
    }
    let secs = t0.elapsed().as_secs_f64();
    emit(
        &out,
        &json!({
            "stage": "stale",
            "ids_read": read,
            "candidates": candidates.len(),
            "stale": n_stale,
            "stale_estimate": n_stale * every,
            "candidates_estimate": candidates.len() as u64 * every,
            "kinds": kinds,
            "buckets": stale.json(every),
            "secs": (secs * 10.0).round() / 10.0,
        })
        .to_string(),
    );
    if !a.flag("no-diet") {
        diet(&v, &candidates, offset, stop, every, keep, &out);
    }
    if a.flag("repair") {
        // `--repair-keys FILE`: repair these keys (hex, one per line; e.g. a
        // sweep receipt's `pending`) instead of the sample's stale rows.
        let seeds: Vec<PosId> = match a.get("repair-keys") {
            Some(p) => std::fs::read_to_string(p)
                .unwrap_or_else(|e| die(&e.to_string()))
                .lines()
                .filter_map(|l| Key::from_hex(l.trim()).ok())
                .filter_map(|k| v.lookup(&k.fingerprint()))
                .collect(),
            None => candidates.clone(),
        };
        let from_keys = a.get("repair-keys").is_some();
        repair(
            &v,
            &seeds,
            if from_keys { usize::MAX } else { batch },
            a.n("repair-batch", 50) as usize,
            a.n("repair-rows", 2_000) as usize,
            keep,
            &out,
        );
    }
}

/// An in-memory overlay over the read-only view: the ascent writes into it,
/// nothing reaches the store.  Counts every write and what it changed.
struct Overlay<'a> {
    base: &'a View<'a>,
    cores: std::collections::HashMap<u64, av2_model::Core>,
    exts: std::collections::HashMap<u64, av2_model::Ext>,
    writes: std::collections::HashMap<u64, u32>,
    kinds: BTreeMap<&'static str, u64>,
}

impl av2_model::GraphRead for Overlay<'_> {
    fn len(&self) -> u64 {
        self.base.len()
    }
    fn core(&self, id: PosId) -> av2_model::Core {
        self.cores.get(&id.0).copied().unwrap_or_else(|| self.base.core(id))
    }
    fn ext(&self, id: PosId) -> Option<av2_model::Ext> {
        self.exts.get(&id.0).copied().or_else(|| self.base.ext(id))
    }
    fn children(&self, id: PosId, out: &mut Vec<Edge>) {
        self.base.children(id, out)
    }
    fn parents(&self, id: PosId, out: &mut Vec<PosId>) {
        self.base.parents(id, out)
    }
    fn lookup(&self, fp: &av2_model::Fingerprint) -> Option<PosId> {
        self.base.lookup(fp)
    }
    fn fen(&self, id: PosId) -> Option<String> {
        self.base.fen(id)
    }
    fn blob(&self, r: av2_model::BlobRef) -> Option<Vec<u8>> {
        self.base.blob(r)
    }
    fn claims_on_edges(&self) -> bool {
        self.base.claims_on_edges()
    }
    fn claims(&self, parent: PosId, out: &mut Vec<av2_model::Claim>) {
        self.base.claims(parent, out)
    }
}

impl av2_model::GraphWrite for Overlay<'_> {
    fn create(&mut self, _: av2_model::Fingerprint, _: Option<&str>, _: av2_model::Core) -> Result<PosId, av2_model::graph::GraphError> {
        Err(av2_model::graph::GraphError::Store("read-only overlay".into()))
    }
    fn put_core(&mut self, id: PosId, core: av2_model::Core) -> Result<(), av2_model::graph::GraphError> {
        let old = av2_model::GraphRead::core(self, id);
        let k = if old.backed_eval != core.backed_eval {
            "value"
        } else if old.backed_move != core.backed_move {
            "move"
        } else if old.backed_plies != core.backed_plies {
            if core.backed_plies > 64 { "plies only, > 64" } else { "plies only, <= 64" }
        } else if old == core {
            "core unchanged (support only or no-op)"
        } else {
            "other core field"
        };
        *self.kinds.entry(k).or_default() += 1;
        *self.writes.entry(id.0).or_default() += 1;
        self.cores.insert(id.0, core);
        Ok(())
    }
    fn put_ext(&mut self, id: PosId, ext: av2_model::Ext) -> Result<(), av2_model::graph::GraphError> {
        self.exts.insert(id.0, ext);
        Ok(())
    }
    fn set_children(&mut self, _: PosId, _: &[Edge]) -> Result<(), av2_model::graph::GraphError> {
        Err(av2_model::graph::GraphError::Store("read-only overlay".into()))
    }
    fn put_blob(&mut self, _: &[u8]) -> Result<av2_model::BlobRef, av2_model::graph::GraphError> {
        Err(av2_model::graph::GraphError::Store("read-only overlay".into()))
    }
}

/// Probe `repair`: what the sweep's repairs do, replayed in memory.  The
/// stale rows among the sampled candidates (up to `rows`) are repaired as
/// the sweep repairs them (open-only ascents of `repair_batch` seeds, each
/// on the state the previous one left), and every write is counted: how
/// many distinct rows, how often each, and what changed.
fn repair(v: &View, candidates: &[PosId], batch: usize, repair_batch: usize, rows: usize, keep: usize, out: &Option<std::path::PathBuf>) {
    let t0 = Instant::now();
    let mut stale: Vec<PosId> = Vec::new();
    for chunk in candidates.chunks(batch) {
        stale.extend(av2_rules::ascent::stale_backed_rows_with(v, chunk, &mut V1Loops::default(), false).into_iter().map(|(id, _, _)| id));
        if stale.len() >= rows {
            break;
        }
    }
    stale.truncate(rows);
    // The same seeds with the churn fix off (as production runs until the
    // next restart) and on, each on a fresh overlay; then the value outcomes
    // compared row by row.
    let off =
        av2_rules::config::RulesConfig { early_loop_echo: false, sticky_long_ties: false, hold_oscillations: false, ..Default::default() };
    let pr484 =
        av2_rules::config::RulesConfig { early_loop_echo: true, sticky_long_ties: true, hold_oscillations: false, ..Default::default() };
    let on = av2_rules::config::RulesConfig::default();
    let (j_off, g_off) = replay(v, &stale, repair_batch, keep, &off);
    let (j_on, g_on) = replay(v, &stale, repair_batch, keep, &on);
    let (j_484, _) = replay(v, &stale, repair_batch, keep, &pr484);
    let mut rows_seen: Vec<u64> = g_off.cores.keys().chain(g_on.cores.keys()).copied().collect();
    rows_seen.sort_unstable();
    rows_seen.dedup();
    let mut cmp = Tally::default();
    for k in rows_seen {
        let id = PosId(k);
        let (a, b) = (av2_model::GraphRead::core(&g_off, id), av2_model::GraphRead::core(&g_on, id));
        let what = if a.backed_eval != b.backed_eval {
            "value differs"
        } else if a.backed_move != b.backed_move {
            "same value, move differs"
        } else if a.backed_plies != b.backed_plies {
            "same value and move, plies differ"
        } else {
            "same"
        };
        cmp.add(
            what,
            || {
                json!({"key": key_of(v, id), "off": [a.backed().map(i32::from), a.backed_move.to_uci(), a.backed_plies],
                "on": [b.backed().map(i32::from), b.backed_move.to_uci(), b.backed_plies],
                "stored": [v.core(id).backed().map(i32::from), v.core(id).backed_move.to_uci(), v.core(id).backed_plies]})
            },
            keep,
        );
    }
    emit(
        out,
        &json!({"stage": "repair", "stale_rows_repaired": stale.len(), "repair_batch": repair_batch, "fix_off": j_off, "fix_on": j_on, "pr484": j_484,
            "off_vs_on": cmp.json(1), "secs": (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0})
        .to_string(),
    );
}

fn replay<'a>(
    v: &'a View<'a>,
    stale: &[PosId],
    repair_batch: usize,
    keep: usize,
    cfg: &av2_rules::config::RulesConfig,
) -> (Value, Overlay<'a>) {
    use av2_rules::ascent::{AscentEnv, AscentOpts, backup_backed_evals};
    let mut g =
        Overlay { base: v, cores: Default::default(), exts: Default::default(), writes: Default::default(), kinds: BTreeMap::new() };
    let mut held = 0u64;
    let mut osc = 0u64;
    let mut ascents = Vec::new();
    let mut guards: BTreeMap<String, u64> = BTreeMap::new();
    let (mut changed, mut processed) = (0u64, 0u64);
    for seeds in stale.chunks(repair_batch.max(1)) {
        let mut rec = av2_rules::effects::Recorder::default();
        let mut tasks = av2_rules::purchase::MemTasks::default();
        let mut loops = V1Loops::default();
        let before = g.writes.clone();
        let mut env = AscentEnv { cfg, effects: &mut rec, tasks: &mut tasks, loops: &mut loops };
        let r = match backup_backed_evals(&mut g, seeds, AscentOpts { open_only: true, ..AscentOpts::default() }, &mut env) {
            Ok(r) => r,
            Err(e) => die(&e.to_string()),
        };
        changed += r.changed;
        processed += r.processed;
        held += r.loop_echoes;
        osc += r.oscillations;
        if let Some(gr) = r.guard {
            *guards.entry(format!("{gr:?}")).or_default() += 1;
        }
        let distinct = g.writes.iter().filter(|(k, n)| before.get(k).copied().unwrap_or(0) < **n).count();
        if ascents.len() < keep * 4 {
            ascents.push(json!({"seeds": seeds.len(), "levels": r.levels, "processed": r.processed, "changed": r.changed, "distinct_rows": distinct, "guard": r.guard.map(|x| format!("{x:?}")), "left": r.left}));
        }
    }
    let mut hist: BTreeMap<u32, u64> = BTreeMap::new();
    for n in g.writes.values() {
        *hist.entry((*n).min(64)).or_default() += 1;
    }
    let mut top: Vec<(u64, u32)> = g.writes.iter().map(|(k, n)| (*k, *n)).collect();
    top.sort_by_key(|(k, n)| (std::cmp::Reverse(*n), *k));
    let top: Vec<Value> = top
        .iter()
        .take(keep)
        .map(|(k, n)| {
            let c = av2_model::GraphRead::core(&g, PosId(*k));
            json!({"key": key_of(v, PosId(*k)), "writes": n, "now": [c.backed().map(i32::from), c.backed_move.to_uci(), c.backed_plies], "was_plies": v.core(PosId(*k)).backed_plies})
        })
        .collect();
    let j = json!({
        "ascents": stale.len().div_ceil(repair_batch.max(1)),
        "changed_reported": changed,
        "loop_echoes": held,
        "oscillations_held": osc,
        "processed": processed,
        "distinct_rows_written": g.writes.len(),
        "writes_by_kind": g.kinds,
        "writes_per_row_histogram": hist,
        "guards": guards,
        "most_rewritten": top,
        "first_ascents": ascents,
    });
    (j, g)
}

/// Probe `diet` (docs/rule-diet.md): for each rule that reads text, how
/// often the number that could replace it with no new field gives another
/// result.  The words the diet adds are the same by construction (the
/// `derived` counts say how many records already carry them); these are the
/// alternatives the owner would have to approve because they change values.
fn diet(v: &View, candidates: &[PosId], offset: u64, stop: u64, every: u64, keep: usize, out: &Option<std::path::PathBuf>) {
    use av2_model::{Closure, Proof};
    use av2_rules::backed::{Row, Showcase, backed_for, children_of, showcase_from_graph};
    let t0 = Instant::now();
    let mut derived: BTreeMap<&str, u64> = BTreeMap::new();
    let mut witness = Tally::default();
    let mut budget = Tally::default();
    let mut mate = Tally::default();
    let mut i = offset;
    while i < stop {
        let id = PosId(i);
        i += every;
        let Some(ext) = v.ext(id) else { continue };
        let core = v.core(id);
        if !ext.analysis.is_none() {
            *derived.entry("analysis").or_default() += 1;
            if ext.showcase_word != 0 {
                *derived.entry("analysis_derived").or_default() += 1;
            }
            if let Some(bytes) = v.blob(ext.analysis) {
                // CLM-2.1 / EXP-2.3 `_budget` of the showcase against the
                // deepest completed search the queue folded into the record.
                let value: Option<Value> = serde_json::from_slice(&bytes).ok();
                let first = value.as_ref().and_then(|v| v.as_array()).and_then(|a| {
                    a.iter().filter_map(|l| l.as_object()).find(|l| !l.get("prior_pass").is_some_and(|p| p.as_bool() == Some(true)))
                });
                let shown = first.and_then(|l| l.get("_budget")).and_then(|b| b.as_u64());
                let searched = ext.searched_nodes();
                let b = match (shown, searched) {
                    (Some(s), Some(q)) if s == q => "equal",
                    (Some(s), Some(q)) if s > q => "showcase deeper",
                    (Some(_), Some(_)) => "showcase shallower",
                    (Some(_), None) => "no searched budget",
                    (None, Some(_)) => "no _budget",
                    (None, None) => "neither",
                };
                budget.add(b, || json!({"key": key_of(v, id), "_budget": shown, "searched": searched}), keep);
                // PRI-5.4 the claimed mate of an open row without mate_in:
                // the first line's `mate` against the eval's mate band.
                if core.mate().is_none() && core.status() == Status::Unknown {
                    let white = !core.black_to_move();
                    let from_eval = core.eval().and_then(|cp| {
                        let a = (cp as i32).abs();
                        (a > av2_rules::conv::TB_CLAMP_CEILING && a < 10_000)
                            .then(|| av2_queue::budget::mate_moves_to_plies((10_000 - a) as i64, cp > 0, white))
                            .flatten()
                    });
                    let from_line = match av2_queue::env::first_line_mate(&bytes) {
                        Some(m) if m != 0 => av2_queue::budget::mate_moves_to_plies(m.abs(), m > 0, white),
                        Some(_) => None,
                        None => from_eval,
                    };
                    if from_line.is_some() || from_eval.is_some() {
                        let b = if from_line == from_eval { "equal" } else { "differ" };
                        mate.add(b, || json!({"key": key_of(v, id), "first_line": from_line, "eval_band": from_eval}), keep);
                    }
                }
            }
        }
        if !ext.won_line.is_none() {
            *derived.entry("won_line").or_default() += 1;
            if ext.witness_word != 0 {
                *derived.entry("won_line_derived").or_default() += 1;
            }
            // DTM-4.1 the own witness against the stored mate_in.
            if core.closure() == Closure::MatePv && core.proof() != Proof::TbLine {
                let line = av2_rules::read::won_line(v, id);
                let m = core.mate().map(|m| m as usize);
                let b = match m {
                    _ if line.plies == 0 => "empty line (mate_in already)",
                    None => "no mate_in",
                    Some(m) if m == line.plies => "equal",
                    Some(m) if m < line.plies => "mate_in shorter (a child shortened it)",
                    Some(_) => "mate_in longer",
                };
                witness.add(
                    b,
                    || json!({"key": key_of(v, id), "line_plies": line.plies, "mate_in": m, "first_is_best": line.first == core.best_move}),
                    keep,
                );
            }
        }
    }
    // BKD-4.1 the showcase bound dropped altogether: one level of the
    // decision on the rows the sweep would look at, with and without it.
    let mut bound = Tally::default();
    let (mut with_bound, mut gap_rows) = (0u64, 0u64);
    let mut buf = Vec::new();
    for &id in candidates {
        let core = v.core(id);
        let kids = children_of(v, id, &mut buf);
        let gap = !core.expanded() || kids.iter().any(|c| c.value.is_none() || c.floor);
        if !gap {
            continue;
        }
        gap_rows += 1;
        let show = showcase_from_graph(v, id);
        if show.bound.is_none() {
            continue;
        }
        with_bound += 1;
        let row = Row { id, core, nodes_invested: v.ext(id).map(|e| e.nodes_invested).unwrap_or(0) };
        let a = backed_for(&row, &mut kids.clone(), None, &show, None);
        let b = backed_for(&row, &mut kids.clone(), None, &Showcase::default(), None);
        if a != b {
            bound.add(bucket(&a, &b), || json!({"key": key_of(v, id), "with_bound": backed_json(&a), "without": backed_json(&b)}), keep);
        }
    }
    emit(
        out,
        &json!({
            "stage": "diet",
            "derived_words": derived,
            "showcase_bound_dropped": {"gap_rows": gap_rows, "with_bound": with_bound, "changed": bound.json(every)},
            "own_witness_as_mate_in": witness.json(every),
            "showcase_budget_as_searched_nodes": budget.json(every),
            "first_line_mate_as_eval_band": mate.json(every),
            "secs": (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0,
        })
        .to_string(),
    );
}
