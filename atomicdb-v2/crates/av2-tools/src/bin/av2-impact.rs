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
//! Probe `winners` (`--winners`) and probe `tb-dtz` (`--tb-dtz PATHS`
//! [`--tb-dtz-men 5`]): the two findings of the 20-Dec-2026 second opinion,
//! see their functions.  `--no-stale` skips the stale probe (and with it the
//! candidates `diet` and `repair` read).
//!
//! Probe `fifty` (`--fifty` [`--fifty-tb PATHS`]): what dropping the
//! fifty-move rule would close (jean, 21-Dec-2026), see its function.
//!
//! Probe `worth` (`--worth FILE` [`--cap 20000`] [`--near 50`]): where the
//! searches of a list of tasks stand in the tree now, see its function.
//! Probe `pv` (`--pv` [`--pv-secs 60`]): how well the positions along a
//! search's best line match their own searches, see its function.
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

    if a.flag("winners") {
        winners(&v, offset, stop, every, keep, &out);
    }
    if let Some(paths) = a.get("tb-dtz") {
        tb_dtz(&v, paths, a.n("tb-dtz-men", 5) as usize, offset, stop, every, keep, &out);
    }
    if a.flag("fifty") {
        fifty(&v, a.get("fifty-tb"), offset, stop, every, keep, &out);
    }
    if let Some(p) = a.get("worth") {
        worth(&v, p, a.n("cap", 20_000) as usize, a.n("near", 50) as i32, a.get("worth-out"), &out);
    }
    if a.flag("census") {
        census(&v, a.n("census-cap", 3_000_000), a.n("census-secs", 60), &out);
    }
    if a.flag("pv") {
        pv_holds(&v, n, a.n("pv-secs", 60), &out);
    }
    if let Some(p) = a.get("replies") {
        replies_sample(&v, n, a.n("replies-secs", 60), p, &out);
    }
    if let Some(p) = a.get("status-keys") {
        status_keys(&v, p, &out);
    }
    if let Some(p) = a.get("below-keys") {
        let root = a.get("below-root").unwrap_or_else(|| die("--below-keys needs --below-root KEY"));
        below_keys(&v, p, root, a.n("below-limit", 512) as usize, &out);
    }
    if a.flag("no-stale") {
        return;
    }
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

/// Probe `winners` (`--winners`), finding 1 of the 20-Dec-2026 second
/// opinion: the decided MINIMAX wins with a winning child that does not
/// support the win under the fresh-context rule (CAS-1.2), and what
/// `config::supporting_winners` would give them instead: the grade (CAS-3.1),
/// the witness (CAS-1.3) and the distance the winners give (DTM-1, before the
/// node's own line).  The stored move is reported too: whether it points at
/// a child that does not support the win.  Zeroing from the board
/// (`exact::BoardZeroing`, the rules' default oracle).
fn winners(v: &View, offset: u64, stop: u64, every: u64, keep: usize, out: &Option<std::path::PathBuf>) {
    use av2_model::Closure;
    use av2_rules::conv::{mate_of, mover_win, stm_white};
    use av2_rules::exact::{BoardZeroing, Kid, Zeroing, minimax_proof, minimax_witness, supporting_status};
    let t0 = Instant::now();
    let n = v.len();
    let mut counts: BTreeMap<&str, u64> = BTreeMap::new();
    let mut t = Tally::default();
    let mut buf = Vec::new();
    let mut z = BoardZeroing;
    let dist = |ks: &[Kid], win: Status| ks.iter().filter(|k| k.core.status() == win).filter_map(|k| mate_of(&k.core)).min().map(|m| m + 1);
    let mut i = offset;
    while i < stop {
        let id = PosId(i);
        i += every;
        let core = v.core(id);
        let stm = stm_white(&core);
        let win = mover_win(stm);
        if core.closure() != Closure::Minimax || core.status() != win {
            continue;
        }
        *counts.entry("minimax_wins").or_default() += 1;
        let kids = av2_rules::read::kids_by_move(v, id, &mut buf);
        if kids.iter().any(|k| k.id.0 >= n) {
            continue;
        }
        let fen = v.fen(id);
        let winners: Vec<Kid> = kids.iter().filter(|k| k.core.status() == win).copied().collect();
        let supporting: Vec<Kid> = winners
            .iter()
            .filter(|k| supporting_status(k, true, |m| fen.as_deref().is_some_and(|f| z.is_zeroing(f, m))) == win)
            .copied()
            .collect();
        if supporting.len() == winners.len() {
            continue;
        }
        *counts.entry("with_a_winner_that_does_not_support").or_default() += 1;
        if supporting.is_empty() {
            *counts.entry("no_winner_supports_it_now").or_default() += 1;
            t.add(
                "no winner supports it now (the switch keeps today's rule)",
                || json!({"key": key_of(v, id), "winners": winners.len()}),
                keep,
            );
            continue;
        }
        let (g_all, g_sup) = (minimax_proof(stm, &kids, win), minimax_proof(stm, &supporting, win));
        let (w_all, w_sup) = (minimax_witness(&kids, win), minimax_witness(&supporting, win));
        let (d_all, d_sup) = (dist(&kids, win), dist(&supporting, win));
        let stored_unsupported = !supporting.iter().any(|k| k.mv == core.best_move);
        let mut what: Vec<&str> = Vec::new();
        if g_all != g_sup {
            what.push("grade");
            *counts.entry("grade_changes").or_default() += 1;
            if core.proof() == av2_model::Proof::AndOr && g_sup != av2_model::Proof::AndOr {
                *counts.entry("andor_lost").or_default() += 1;
            }
        }
        if w_all != w_sup {
            what.push("witness");
            *counts.entry("witness_changes").or_default() += 1;
        }
        if d_all != d_sup {
            what.push("distance");
            *counts.entry("distance_changes").or_default() += 1;
        }
        if stored_unsupported {
            what.push("stored move does not support");
            *counts.entry("stored_move_does_not_support").or_default() += 1;
        }
        let bucket = if what.is_empty() { "nothing changes".to_string() } else { what.join(" + ") };
        t.add(
            &bucket,
            || {
                json!({"key": key_of(v, id), "stored": [format!("{:?}", core.proof()), core.best_move.to_uci(), core.mate()],
                "all_winners": [format!("{g_all:?}"), w_all.map(|m| m.to_uci()), d_all],
                "supporting": [format!("{g_sup:?}"), w_sup.map(|m| m.to_uci()), d_sup],
                "winners": winners.len(), "supporting_winners": supporting.len()})
            },
            keep,
        );
    }
    let est: BTreeMap<&str, u64> = counts.iter().map(|(k, c)| (*k, c * every)).collect();
    emit(
        out,
        &json!({"stage": "winners", "counts": counts, "estimate": est, "buckets": t.json(every),
            "secs": (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0})
        .to_string(),
    );
}

/// Probe `tb-dtz` (`--tb-dtz PATHS`, `;`-separated table directories),
/// finding 2 of the 20-Dec-2026 second opinion: the clock slack of a TB win
/// comes from the DTZ the worker sent, unchecked (TB-1.2; a server-closed
/// one has none, slack 0).  For the TB wins the DTZ tables cover (up to
/// `--tb-dtz-men`), the stored slack against the slack of the tables' own
/// DTZ (`exact::slack_from_dtz`); above it, how many carry a slack at all.
#[allow(clippy::too_many_arguments)]
fn tb_dtz(v: &View, paths: &str, men: usize, offset: u64, stop: u64, every: u64, keep: usize, out: &Option<std::path::PathBuf>) {
    use av2_model::Closure;
    use av2_rules::conv::is_decisive;
    use av2_rules::exact::slack_from_dtz;
    let t0 = Instant::now();
    let tb = av2_tb::Tablebases::open_list(paths);
    let mut counts: BTreeMap<&str, u64> = BTreeMap::new();
    let mut t = Tally::default();
    let mut i = offset;
    while i < stop {
        let id = PosId(i);
        i += every;
        let core = v.core(id);
        if core.closure() != Closure::Tb || !is_decisive(core.status()) {
            continue;
        }
        *counts.entry("tb_wins").or_default() += 1;
        let Some(fen) = v.fen(id) else { continue };
        let stored = core.slack();
        if !av2_tb::is_applicable(&fen, men) {
            let b =
                if stored.unwrap_or(0) > 0 { "beyond the dtz tables, slack > 0 (worker dtz)" } else { "beyond the dtz tables, slack 0" };
            *counts.entry(b).or_default() += 1;
            continue;
        }
        let Some(dtz) = tb.probe_dtz(&fen, men) else {
            *counts.entry("dtz probe failed").or_default() += 1;
            continue;
        };
        let real = slack_from_dtz(Some(i64::from(dtz)));
        let s = stored.unwrap_or(0);
        let b = if s == real {
            "equal"
        } else if s == 0 {
            "stored 0 (no worker dtz): below the tables, safe"
        } else if s < real {
            "stored below the tables, safe"
        } else if s == real + 1 {
            "stored above the tables by 1 (dtz rounding?)"
        } else {
            "stored above the tables by 2+ (over-claim)"
        };
        t.add(b, || json!({"key": key_of(v, id), "stored_slack": stored, "tables_dtz": dtz, "tables_slack": real}), keep);
    }
    let est: BTreeMap<&str, u64> = counts.iter().map(|(k, c)| (*k, c * every)).collect();
    emit(
        out,
        &json!({"stage": "tb-dtz", "tables": tb.files(), "men": men, "counts": counts, "estimate": est, "covered": t.json(every),
            "secs": (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0})
        .to_string(),
    );
}

/// Probe `fifty` (`--fifty`), jean's question of 21-Dec-2026: what would
/// close if the fifty-move rule were dropped.  Two sources:
///
/// - a tablebase draw that is a cursed win or a blessed loss (WDL ±1, which
///   TB-1.3 counts as a draw) becomes decisive (`--fifty-tb PATHS`, the
///   server's tables, probed up to six men);
/// - an open, expanded position is decided from its children's statuses as
///   stored (CAS-1.1 with `fresh_context` off): a decisive child reached by a
///   quiet move without clock margin counts (CAS-1.2 makes it UNKNOWN today).
///
/// With `--every 1` the flips climb: each parent of a flipped row that is
/// open, or a MINIMAX draw, is decided again from its children (the flipped
/// ones included) until nothing changes.  Statuses only: no grade, distance
/// or event.  With a sample it reports the first level only.  No stored win
/// or loss can change: dropping the rule only takes a resource away from the
/// defender.
fn fifty(v: &View, tb_paths: Option<&str>, offset: u64, stop: u64, every: u64, keep: usize, out: &Option<std::path::PathBuf>) {
    use av2_model::Closure;
    use av2_rules::conv::{is_decisive, mover_win, stm_white};
    use av2_rules::exact::{BoardZeroing, Zeroing, backup_status, supporting_status};
    use std::collections::HashMap;
    let t0 = Instant::now();
    let n = v.len();
    let tb = tb_paths.map(av2_tb::Tablebases::open_list);
    let mut counts: BTreeMap<&str, u64> = BTreeMap::new();
    let mut t = Tally::default();
    let mut buf = Vec::new();
    let mut z = BoardZeroing;
    let mut flipped: HashMap<PosId, Status> = HashMap::new();
    let mut work: Vec<PosId> = Vec::new();
    let mut i = offset;
    while i < stop {
        let id = PosId(i);
        i += every;
        let core = v.core(id);
        if core.closure() == Closure::Tb && core.status() == Status::Draw {
            *counts.entry("tb_draws").or_default() += 1;
            let (Some(tb), Some(fen)) = (&tb, v.fen(id)) else { continue };
            match tb.probe_wdl(&fen, 6) {
                Some(w @ (1 | -1)) => {
                    // TB-1.3 with the rule gone: the side to move wins a
                    // cursed win (+1) and loses a blessed loss (-1).
                    let white = fen.split_whitespace().nth(1) == Some("w");
                    let s = if (w == 1) == white { Status::WhiteWin } else { Status::BlackWin };
                    *counts.entry(if w == 1 { "tb_cursed_wins" } else { "tb_blessed_losses" }).or_default() += 1;
                    t.add("a tablebase draw decided without the rule", || json!({"key": key_of(v, id), "wdl": w}), keep);
                    flipped.insert(id, s);
                    work.push(id);
                }
                Some(_) => {}
                None => *counts.entry("tb_probe_failed").or_default() += 1,
            }
            continue;
        }
        if core.status() != Status::Unknown || !core.expanded() {
            continue;
        }
        *counts.entry("open_expanded").or_default() += 1;
        let kids = av2_rules::read::kids_by_move(v, id, &mut buf);
        if kids.is_empty() || kids.iter().any(|k| k.id.0 >= n) {
            continue;
        }
        let stm = stm_white(&core);
        let fen = v.fen(id);
        let raw: Vec<Status> = kids.iter().map(|k| k.core.status()).collect();
        let sup: Vec<Status> =
            kids.iter().map(|k| supporting_status(k, true, |m| fen.as_deref().is_some_and(|f| z.is_zeroing(f, m)))).collect();
        if raw != sup {
            *counts.entry("open_with_a_child_result_held_back_by_the_clock").or_default() += 1;
        }
        let (r, s) = (backup_status(stm, true, &raw), backup_status(stm, true, &sup));
        if r != s {
            let b = if r == mover_win(stm) {
                "open: the side to move wins without the rule"
            } else if is_decisive(r) {
                "open: the side to move loses without the rule"
            } else {
                "open: a draw without the rule"
            };
            t.add(b, || json!({"key": key_of(v, id), "children": kids.len()}), keep);
            flipped.insert(id, r);
            work.push(id);
        }
    }
    let first_level = flipped.len() as u64;
    let mut climb: BTreeMap<&str, u64> = BTreeMap::new();
    if every == 1 {
        let mut parents = Vec::new();
        while let Some(id) = work.pop() {
            parents.clear();
            v.parents(id, &mut parents);
            for p in std::mem::take(&mut parents) {
                if p.0 >= n {
                    continue;
                }
                let pc = v.core(p);
                let current = flipped.get(&p).copied().unwrap_or(pc.status());
                let open = pc.status() == Status::Unknown || (pc.status() == Status::Draw && pc.closure() == Closure::Minimax);
                if !pc.expanded() || is_decisive(current) || !(open || flipped.contains_key(&p)) {
                    continue;
                }
                let kids = av2_rules::read::kids_by_move(v, p, &mut buf);
                if kids.iter().any(|k| k.id.0 >= n) {
                    continue;
                }
                let st: Vec<Status> = kids.iter().map(|k| flipped.get(&k.id).copied().unwrap_or(k.core.status())).collect();
                let r = backup_status(stm_white(&pc), true, &st);
                if r == current || r == Status::Unknown {
                    continue;
                }
                let b = match (current, is_decisive(r)) {
                    (Status::Draw, _) => "climb: a draw becomes decisive",
                    (_, true) => "climb: an open position becomes decisive",
                    _ => "climb: an open position becomes a draw",
                };
                *climb.entry(b).or_default() += 1;
                t.add(b, || json!({"key": key_of(v, p)}), keep);
                flipped.insert(p, r);
                work.push(p);
            }
        }
    }
    let mut by_result: BTreeMap<String, u64> = BTreeMap::new();
    for s in flipped.values() {
        *by_result.entry(format!("{s:?}")).or_default() += 1;
    }
    let root = v.lookup(&Key::of_canonical_fen(av2_rules::testkit::START_FEN).fingerprint());
    let root_now = root.map(|r| format!("{:?}", flipped.get(&r).copied().unwrap_or(v.core(r).status())));
    let est: BTreeMap<&str, u64> = counts.iter().map(|(k, c)| (*k, c * every)).collect();
    emit(
        out,
        &json!({"stage": "fifty", "counts": counts, "estimate": est, "first_level_flips": first_level,
            "first_level_estimate": first_level * every, "climbed": every == 1, "climb": climb,
            "all_flips": flipped.len(), "flips_by_result": by_result, "root_without_the_rule": root_now,
            "buckets": t.json(every), "secs": (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0})
        .to_string(),
    );
}

/// Probe `worth` (`--worth FILE`; one task per line, tab-separated: weight,
/// position id, group): what the searches of a sample of tasks are worth to
/// a proof that White wins, as the tree stands now.
///
/// From each position it climbs to the start position through open parents
/// only.  A Black move costs nothing (every defence has to be answered).  A
/// White move costs nothing when it is the parent's best move (the backed
/// one, else the search's own), and one "departure" otherwise.  So:
/// - 0 departures: the position is in the tree the proof needs if White's
///   current choices stand;
/// - n: White has to change its mind n times on the way for it to matter;
/// - no open way: everything above it is decided, no proof needs it.
///
/// `--near` also counts, apart, the climbs where a White move within that
/// many centipawns of the parent's value is free.  `--cap` bounds the
/// positions one climb visits; a climb that hits it is counted as such.
fn worth(v: &View, path: &str, cap: usize, near: i32, worth_out: Option<&str>, out: &Option<std::path::PathBuf>) {
    use std::collections::{HashMap, HashSet, VecDeque};
    let t0 = Instant::now();
    let n = v.len();
    let Some(root) = v.lookup(&Key::of_canonical_fen(av2_rules::testkit::START_FEN).fingerprint()) else { die("no start position") };
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| die(&e.to_string()));
    // The decided positions that block the climbs with no open way, and the
    // White decisions the climbs with one departure leave (`--worth-out`).
    let mut detail: Vec<String> = Vec::new();
    // (departures or why not, positions visited, the departures or blockers)
    let climb = |from: PosId, near: Option<i32>| -> (String, usize, Vec<(PosId, PosId)>) {
        let mut via: HashMap<PosId, (PosId, bool)> = HashMap::new();
        let mut blockers: Vec<(PosId, PosId)> = Vec::new();
        let mut best: HashMap<PosId, u32> = HashMap::from([(from, 0)]);
        let mut done: HashSet<PosId> = HashSet::new();
        let mut q: VecDeque<(PosId, u32)> = VecDeque::from([(from, 0)]);
        let mut parents = Vec::new();
        let mut edges = Vec::new();
        while let Some((id, d)) = q.pop_front() {
            if !done.insert(id) {
                continue;
            }
            if id == root {
                let mut left = Vec::new();
                let mut at = root;
                while let Some(&(down, free)) = via.get(&at) {
                    if !free {
                        left.push((at, down));
                    }
                    at = down;
                }
                return (if d > 5 { "6+".into() } else { d.to_string() }, done.len(), left);
            }
            if done.len() >= cap {
                return (format!("cap reached at {d}"), done.len(), Vec::new());
            }
            parents.clear();
            v.parents(id, &mut parents);
            let child_value = v.core(id).backed().or(v.core(id).eval());
            for &p in &parents {
                if p.0 >= n || done.contains(&p) {
                    continue;
                }
                let c = v.core(p);
                if !c.is_open() {
                    blockers.push((p, id));
                    continue;
                }
                let free = c.black_to_move() || {
                    let mv = if c.backed_move.is_none() { c.best_move } else { c.backed_move };
                    edges.clear();
                    v.children(p, &mut edges);
                    edges.iter().any(|e| e.child == id && e.mv == mv)
                        || near.is_some_and(|w| match (c.backed().or(c.eval()), child_value) {
                            (Some(a), Some(b)) => i32::from(a) - i32::from(b) <= w,
                            _ => false,
                        })
                };
                let nd = d + u32::from(!free);
                if best.get(&p).is_some_and(|b| *b <= nd) {
                    continue;
                }
                best.insert(p, nd);
                via.insert(p, (id, free));
                if free { q.push_front((p, nd)) } else { q.push_back((p, nd)) }
            }
        }
        ("no open way".into(), done.len(), blockers)
    };
    // table -> bucket -> (tasks, weight)
    let mut tables: BTreeMap<String, BTreeMap<String, (u64, f64)>> = BTreeMap::new();
    let mut add = |table: &str, bucket: &str, w: f64| {
        let e = tables.entry(table.to_string()).or_default().entry(bucket.to_string()).or_default();
        e.0 += 1;
        e.1 += w;
    };
    let (mut read, mut visited) = (0u64, 0u64);
    for l in text.lines() {
        let mut f = l.split('\t');
        let (Some(w), Some(id), Some(group)) =
            (f.next().and_then(|x| x.parse::<f64>().ok()), f.next().and_then(|x| x.parse::<u64>().ok()), f.next())
        else {
            continue;
        };
        if id >= n {
            continue;
        }
        read += 1;
        let id = PosId(id);
        let c = v.core(id);
        let now = if c.is_open() { "open".to_string() } else { format!("{:?} {:?}", c.status(), c.closure()) };
        add("now", &now, w);
        // The value now, White's point of view, of the open ones.
        if c.is_open() {
            let b = match c.backed().or(c.eval()).map(i32::from) {
                None => "no value",
                Some(x) if x >= 1500 => "white +15 or more",
                Some(x) if x >= 500 => "white +5 to +15",
                Some(x) if x >= 150 => "white +1.5 to +5",
                Some(x) if x > -150 => "within 1.5",
                Some(x) if x > -500 => "black +1.5 to +5",
                Some(_) => "black +5 or more",
            };
            add("value of the open ones", b, w);
        }
        let (b, k, why) = climb(id, None);
        visited += k as u64;
        if worth_out.is_some() && (b == "1" || b == "no open way") {
            let when = f.next().unwrap_or("");
            let list: Vec<String> = why.iter().take(400).map(|(p, _)| key_of(v, *p)).collect();
            let mv = why.first().map(|(p, c)| edges_of(v, *p).iter().find(|e| e.child == *c).map(|e| e.mv.to_uci()).unwrap_or_default());
            let fen = why.first().and_then(|(p, _)| v.fen(*p)).unwrap_or_default();
            detail.push(format!("{b}\t{w}\t{group}\t{when}\t{}\t{fen}\t{}\t{}", why.len(), mv.unwrap_or_default(), list.join(",")));
        }
        add("departures", &b, w);
        add(&format!("departures, {group}"), &b, w);
        add(if c.black_to_move() { "departures, black to move" } else { "departures, white to move" }, &b, w);
        let (b, k, _) = climb(id, Some(near));
        visited += k as u64;
        add(&format!("departures, moves within {near} cp free"), &b, w);
    }
    if let Some(p) = worth_out {
        std::fs::write(p, detail.join("\n")).unwrap_or_else(|e| die(&e.to_string()));
    }
    emit(
        out,
        &json!({"stage": "worth", "tasks": read, "cap": cap, "tables": tables, "visited": visited,
            "secs": (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0})
        .to_string(),
    );
}

fn edges_of(v: &View, id: PosId) -> Vec<Edge> {
    let mut b = Vec::new();
    v.children(id, &mut b);
    b
}

/// The best line of a position's current search.
struct Top {
    pv: Vec<String>,
    /// White's point of view; a mate counts as 10000.
    eval: i32,
    mate: bool,
    depth: u64,
    nodes: u64,
}

fn top_line(v: &View, id: PosId) -> Option<Top> {
    let ext = v.ext(id)?;
    if ext.analysis.is_none() {
        return None;
    }
    let lines: Value = serde_json::from_slice(&v.blob(ext.analysis)?).ok()?;
    let line = lines.as_array()?.iter().find(|l| l.is_object() && !l.get("prior_pass").and_then(Value::as_bool).unwrap_or(false))?;
    let pv: Vec<String> = line.get("pv")?.as_array()?.iter().filter_map(|m| m.as_str().map(String::from)).collect();
    let mate = line.get("mate").and_then(Value::as_i64);
    let eval = match mate {
        Some(m) => 10_000 * m.signum() as i32,
        None => line.get("eval_cp")?.as_i64()? as i32,
    };
    let words: Vec<&str> = line.get("raw")?.as_str()?.split_whitespace().collect();
    let after = |name: &str| words.windows(2).rev().find(|w| w[0] == name).and_then(|w| w[1].parse::<u64>().ok());
    Some(Top { pv, eval, mate: mate.is_some(), depth: after("depth")?, nodes: after("nodes")? })
}

#[derive(Default)]
struct Held {
    n: u64,
    same_move: u64,
    asked_move: u64,
    flipped: u64,
    moved: Vec<i32>,
    towards: i64,
}

impl Held {
    fn json(&mut self) -> Value {
        self.moved.sort_unstable();
        let q = |p: usize| self.moved.get((self.moved.len() * p / 100).min(self.moved.len().saturating_sub(1))).copied();
        json!({"n": self.n, "same_move": self.same_move, "of": self.asked_move, "lost_the_win": self.flipped,
            "moved_p50": q(50), "moved_p90": q(90), "mean_for_the_better_side": self.towards / self.n.max(1) as i64})
    }
}

/// Probe `pv` (`--pv` [`--pv-secs S`]; Moky, 21-Dec-2026: write the
/// positions of a deep search's line into the tree with its eval).  From
/// positions picked evenly over the ids, down the best line of each search
/// (no mates) while the tree has it: at each position with a search of its
/// own, does that search play the line's next move, and how far is its eval
/// from the line's?  By ply and by the depth left there (`depth - ply`);
/// `weaker` holds the searches with under half the first one's nodes.
/// `lost_the_win`: 5.00 or more on the line, under 1.50 for that side in the
/// search.  `mean_for_the_better_side`: negative = the line promised more.
/// The tree does not say which search came first, and people choose what to
/// search, so this is not a random sample of all lines.
fn pv_holds(v: &View, n: u64, secs: u64, out: &Option<std::path::PathBuf>) {
    let t0 = Instant::now();
    // An odd step near n / golden ratio: any prefix of the walk is spread
    // evenly over the ids (old and new positions alike).
    let step = ((n as f64 * 0.618_033_988_75) as u64) | 1;
    let (mut at, mut read, mut roots, mut lines_met) = (n / 3, 0u64, 0u64, 0u64);
    let mut held: BTreeMap<String, Held> = BTreeMap::new();
    let mut decided: BTreeMap<&str, u64> = BTreeMap::new();
    while read < n && t0.elapsed().as_secs() < secs {
        let id = PosId(at);
        at = (at + step) % n;
        read += 1;
        let Some(top) = top_line(v, id) else { continue };
        if top.mate || top.pv.len() < 2 {
            continue;
        }
        roots += 1;
        let mut node = id;
        let mut met = false;
        for (k, mv) in top.pv.iter().enumerate().take(16) {
            let Some(e) = edges_of(v, node).into_iter().find(|e| e.mv.to_uci() == *mv) else { break };
            if e.child.0 >= n {
                break;
            }
            node = e.child;
            let ply = k as u64 + 1;
            let better = if top.eval >= 0 { 1 } else { -1 };
            match v.core(node).status() {
                Status::Unknown => {}
                s => {
                    let as_said = match s {
                        Status::WhiteWin => top.eval > 0,
                        Status::BlackWin => top.eval < 0,
                        _ => top.eval.abs() < 150,
                    };
                    *decided.entry(if as_said { "decided for the side ahead" } else { "decided otherwise" }).or_default() += 1;
                    break;
                }
            }
            let Some(own) = top_line(v, node) else { continue };
            met = true;
            let left = top.depth.saturating_sub(ply);
            let left = match left {
                0..=15 => "00-15",
                16..=19 => "16-19",
                20..=23 => "20-23",
                24..=27 => "24-27",
                28..=31 => "28-31",
                32..=39 => "32-39",
                _ => "40+",
            };
            let ahead = match top.eval.abs() {
                0..=149 => "a. under 1.5",
                150..=499 => "b. 1.5 to 5",
                500..=1499 => "c. 5 to 15",
                _ => "d. 15 or more",
            };
            let weaker = own.nodes < top.nodes / 2;
            let w = if weaker { "weaker" } else { "full" };
            for key in [format!("{w} ply {ply:02}"), format!("{w} left {left}, line {ahead}"), format!("{w} left {left}, all")] {
                let h = held.entry(key).or_default();
                h.n += 1;
                if let Some(next) = top.pv.get(k + 1) {
                    h.asked_move += 1;
                    h.same_move += u64::from(own.pv.first() == Some(next));
                }
                h.flipped += u64::from(top.eval.abs() >= 500 && own.eval * better < 150);
                h.moved.push((own.eval - top.eval).abs());
                h.towards += i64::from((own.eval - top.eval) * better);
            }
        }
        lines_met += u64::from(met);
    }
    let rows: BTreeMap<String, Value> = held.into_iter().map(|(k, mut h)| (k, h.json())).collect();
    let v = json!({"probe": "pv", "secs": t0.elapsed().as_secs_f64(), "ids_read": read, "searches": roots,
        "with_a_later_position_searched": lines_met, "decided": decided, "rows": rows});
    emit(out, &v.to_string());
}

/// Probe `replies` (`--replies FILE` [`--replies-secs S`]; jean, 22-Dec-2026:
/// what does a search with Black to move buy?).  Open positions with Black
/// to move and a search of their own, picked evenly over the ids, where at
/// least three replies are still open and at most a fifth of the open ones
/// lacks a search of 100M nodes or more.  One JSON line per position: the
/// moves its own search ranked, and each open reply with its own search.
/// People choose what to search, so this is not a random sample.
fn replies_sample(v: &View, n: u64, secs: u64, path: &str, out: &Option<std::path::PathBuf>) {
    let t0 = Instant::now();
    let step = ((n as f64 * 0.618_033_988_75) as u64) | 1;
    let (mut at, mut read, mut searched) = (n / 5, 0u64, 0u64);
    let mut rows: Vec<String> = Vec::new();
    while read < n && t0.elapsed().as_secs() < secs {
        let id = PosId(at);
        at = (at + step) % n;
        read += 1;
        let c = v.core(id);
        if !c.black_to_move() || !c.is_open() || !c.expanded() {
            continue;
        }
        let Some(top) = top_line(v, id) else { continue };
        if top.nodes < 100_000_000 {
            continue;
        }
        searched += 1;
        let edges = edges_of(v, id);
        let open: Vec<&Edge> = edges.iter().filter(|e| e.child.0 < n && v.core(e.child).is_open()).collect();
        if open.len() < 3 {
            continue;
        }
        let mut replies: Vec<Value> = Vec::new();
        for e in &open {
            let Some(own) = top_line(v, e.child).filter(|t| t.nodes >= 100_000_000) else { continue };
            replies.push(json!([e.mv.to_uci(), own.eval, own.nodes, v.core(e.child).backed()]));
        }
        if (open.len() - replies.len()) * 5 > open.len() {
            continue;
        }
        let ranked: Vec<Value> = v
            .ext(id)
            .and_then(|x| v.blob(x.analysis))
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|l| {
                Some(
                    l.as_array()?
                        .iter()
                        .filter(|l| !l.get("prior_pass").and_then(Value::as_bool).unwrap_or(false))
                        .filter_map(|l| Some(json!([l.get("pv")?.get(0)?, l.get("eval_cp"), l.get("mate")])))
                        .collect(),
                )
            })
            .unwrap_or_default();
        // The reply each searched White parent expects here: the second move
        // of its line that starts with the move into this position.
        let mut ps = Vec::new();
        v.parents(id, &mut ps);
        let mut expected: Vec<Value> = Vec::new();
        for &p in ps.iter().filter(|p| p.0 < n) {
            let Some(e) = edges_of(v, p).into_iter().find(|e| e.child == id) else { continue };
            let Some(list) = v.ext(p).and_then(|x| v.blob(x.analysis)).and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else {
                continue;
            };
            let nodes = top_line(v, p).map_or(0, |t| t.nodes);
            for (k, l) in list.as_array().into_iter().flatten().enumerate() {
                let mv = |i: usize| l.get("pv").and_then(|pv| pv.get(i)).and_then(Value::as_str);
                if mv(0) == Some(e.mv.to_uci().as_str()) && mv(1).is_some() {
                    // The line's own fields (its value), and the parent, to
                    // compare siblings.
                    let mut line = l.clone();
                    if let Some(o) = line.as_object_mut() {
                        o.remove("pv");
                    }
                    expected.push(json!([mv(1), k, nodes, line, p.0]));
                }
            }
        }
        rows.push(
            json!({"fen": v.fen(id), "expected": expected, "eval": top.eval, "nodes": top.nodes, "legal": edges.len(), "open": open.len(),
            "ranked": ranked, "replies": replies})
            .to_string(),
        );
    }
    std::fs::write(path, rows.join("\n") + "\n").unwrap_or_else(|e| die(&e.to_string()));
    emit(
        out,
        &json!({"probe": "replies", "secs": t0.elapsed().as_secs_f64(), "ids_read": read, "black_searched": searched,
        "written": rows.len()})
        .to_string(),
    );
}

/// Probe `census` (`--census` [`--census-cap N`] [`--census-secs S`]): what is
/// still open in the tree a proof of a White win needs if White's current
/// choices stand.  From the start position, level by level: at an open White
/// node only its best move, at an open Black node every reply; a decided
/// position is counted and not entered.  Stops at the cap or the time.
fn census(v: &View, cap: u64, secs: u64, out: &Option<std::path::PathBuf>) {
    use std::collections::HashSet;
    let t0 = Instant::now();
    let n = v.len();
    let Some(root) = v.lookup(&Key::of_canonical_fen(av2_rules::testkit::START_FEN).fingerprint()) else { die("no start position") };
    let mut seen: HashSet<u64> = HashSet::from([root.0]);
    let mut level = vec![root];
    let mut levels = Vec::new();
    let mut total: BTreeMap<String, u64> = BTreeMap::new();
    let mut leaves: BTreeMap<&str, u64> = BTreeMap::new();
    let mut stopped = "";
    let mut ply = 0;
    while !level.is_empty() && stopped.is_empty() {
        let mut next = Vec::new();
        let mut here: BTreeMap<String, u64> = BTreeMap::new();
        for id in level.drain(..) {
            let c = v.core(id);
            let kind = match (c.status(), c.expanded()) {
                (Status::Unknown, true) => "open",
                (Status::Unknown, false) => "open leaf",
                (Status::WhiteWin, _) => "white wins",
                (Status::Draw, _) => "draw",
                (Status::BlackWin, _) => "black wins",
            };
            *here.entry(kind.into()).or_default() += 1;
            if !c.is_open() {
                continue;
            }
            let mv = if c.backed_move.is_none() { c.best_move } else { c.backed_move };
            let edges = edges_of(v, id);
            let mut went = false;
            for e in &edges {
                if (c.black_to_move() || e.mv == mv) && e.child.0 < n {
                    went = true;
                    if seen.insert(e.child.0) {
                        next.push(e.child);
                    }
                }
            }
            if !went {
                let b = match c.backed().or(c.eval()).map(i32::from) {
                    None => "no value",
                    Some(x) if x >= 1500 => "white +15 or more",
                    Some(x) if x >= 500 => "white +5 to +15",
                    Some(x) if x >= 150 => "white +1.5 to +5",
                    Some(x) if x > -150 => "within 1.5",
                    Some(_) => "black better",
                };
                *leaves.entry(b).or_default() += 1;
            }
            if seen.len() as u64 >= cap {
                stopped = "cap";
                break;
            }
            if t0.elapsed().as_secs() >= secs {
                stopped = "time";
                break;
            }
        }
        for (k, x) in &here {
            *total.entry(k.clone()).or_default() += x;
        }
        levels.push(json!([ply, here]));
        ply += 1;
        level = next;
    }
    emit(
        out,
        &json!({"stage": "census", "stopped": stopped, "seen": seen.len(), "total": total, "open_ends_by_value": leaves,
            "levels": levels, "secs": t0.elapsed().as_secs()})
        .to_string(),
    );
}

/// `--below-keys FILE --below-root KEY` [`--below-limit 512`] (lines of
/// `label<TAB>key`): per label and side to move, how many of those positions
/// are below the root, with the walk the line trial uses
/// (`av2_landing::line::is_below`: first parents first, up to the limit).
/// `gave up` counts the positions whose ancestors did not fit in the limit.
fn below_keys(v: &View, path: &str, root: &str, limit: usize, out: &Option<std::path::PathBuf>) {
    let t0 = Instant::now();
    let find = |k: &str| Key::from_hex(k.trim()).ok().and_then(|k| v.lookup(&k.fingerprint()));
    let root = find(root).unwrap_or_else(|| die("--below-root is not in the graph"));
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| die(&e.to_string()));
    let mut counts: BTreeMap<String, BTreeMap<&str, u64>> = BTreeMap::new();
    let mut parents = Vec::new();
    for l in text.lines() {
        let Some((label, key)) = l.split_once('\t') else { continue };
        let Some(id) = find(key) else {
            *counts.entry(label.to_string()).or_default().entry("not in the graph").or_default() += 1;
            continue;
        };
        let mut seen = std::collections::HashSet::from([id]);
        let mut stack = vec![id];
        let mut found = false;
        while let Some(p) = stack.pop() {
            if p == root {
                found = true;
                break;
            }
            if seen.len() >= limit {
                continue;
            }
            parents.clear();
            v.parents(p, &mut parents);
            for &q in parents.iter().rev() {
                if seen.insert(q) {
                    stack.push(q);
                }
            }
        }
        let verdict = match (found, seen.len() >= limit) {
            (true, _) => "below",
            (false, true) => "gave up",
            (false, false) => "not below",
        };
        let side = if v.core(id).black_to_move() { "black to move" } else { "white to move" };
        *counts.entry(format!("{label}, {side}")).or_default().entry(verdict).or_default() += 1;
    }
    emit(out, &json!({"stage": "below-keys", "limit": limit, "counts": counts, "secs": t0.elapsed().as_secs()}).to_string());
}

/// `--status-keys FILE` (hex keys, one per line): where those positions stand
/// now, by status and closure, and for the open ones whether they are
/// expanded and how many men they have (e.g. the parents of the TB lines
/// rejected for no fifty-move margin).
fn status_keys(v: &View, path: &str, out: &Option<std::path::PathBuf>) {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| die(&e.to_string()));
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    for l in text.lines() {
        let Ok(k) = Key::from_hex(l.trim()) else {
            *counts.entry("bad key".into()).or_default() += 1;
            continue;
        };
        let Some(id) = v.lookup(&k.fingerprint()) else {
            *counts.entry("not in the graph".into()).or_default() += 1;
            continue;
        };
        let c = v.core(id);
        let b = if c.is_open() {
            let men = v.fen(id).map(|f| f.split_whitespace().next().unwrap_or("").chars().filter(|c| c.is_alphabetic()).count());
            let men = match men {
                None => "?",
                Some(..=10) => "up to 10 men",
                Some(11..=16) => "11-16 men",
                Some(_) => "17+ men",
            };
            // The stored eval is White's; the band is the tablebase-win band
            // the rejected lines claimed (TB-3.1).
            let band = av2_rules::bands::BIG_LOW;
            let mover = c.eval().map(|e| if c.black_to_move() { -i32::from(e) } else { i32::from(e) });
            let eval = match mover {
                None => "no eval",
                Some(e) if e >= band => "the mover wins by the eval",
                Some(e) if e <= -band => "the mover loses by the eval",
                Some(_) => "eval below the band",
            };
            format!("open, {}, {men}, {eval}", if c.expanded() { "expanded" } else { "not expanded" })
        } else {
            format!("{:?} {:?}", c.status(), c.closure())
        };
        *counts.entry(b).or_default() += 1;
    }
    emit(out, &json!({"stage": "status-keys", "file": path, "counts": counts}).to_string());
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
