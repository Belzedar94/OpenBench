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
