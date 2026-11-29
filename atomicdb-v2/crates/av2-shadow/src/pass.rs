//! One sampling pass: choose positions, read both sides, write attempts.
//!
//! The sample of a pass is, in this order and without duplicates:
//! 1. positions asked for again (they differed in an earlier pass and have
//!    not settled: [`State`]), then any fixed keys of the configuration;
//! 2. positions v1 touched recently (the follower's facts) and, up to a cap,
//!    their parents in v2 (where the climbs land);
//! 3. the main lines from the roots (the positions most people look at);
//! 4. a uniform sample of v2's ids.
//!
//! v1 is read first (one snapshot per batch of keys), then v2; v2's cursor
//! is taken before v2 is read, so it never claims more than v2 had applied.
//! The served answer is compared for the first `bodies` positions (v1's API
//! is rate limited).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use av2_view::source::ViewSource;
use serde::{Deserialize, Serialize};

use crate::compare::{BodyRules, Side, diff};
use crate::obs::{Attempt, Evidence, Ids, Source, day_of, stamp};
use crate::v1::{BATCH_KEYS, V1Bodies, V1Rows};
use crate::v2;

/// Read access to v2's graph.  The store's [`av2_store::Reader`] is one
/// (inside the follower's process); [`crate::fixture::FixtureV2`] another.
pub trait V2Read {
    /// Run `f` on a consistent view.  `f` may run more than once (the store
    /// retries a read that raced a commit); the last run's result counts.
    fn read_dyn(&self, f: &mut dyn FnMut(&dyn ViewSource));
}

impl V2Read for av2_store::Reader {
    fn read_dyn(&self, f: &mut dyn FnMut(&dyn ViewSource)) {
        self.read(|v| f(&LadderSource(v)));
    }
}

/// A graph whose searched budgets come from the ext records' ladder field
/// (`ladder_searched`: the deepest COMPLETED search with nodes that left the
/// queue, queue file Q-6.2).  That is all a store without a running queue
/// knows; `searched-nodes-pending` covers the rest.
pub struct LadderSource<'a>(pub &'a dyn av2_model::GraphRead);

impl ViewSource for LadderSource<'_> {
    fn graph(&self) -> &dyn av2_model::GraphRead {
        self.0
    }
    fn searched_budget(&self, id: av2_model::PosId) -> Option<u64> {
        self.0.ext(id).and_then(|e| av2_model::Ext::ladder_nodes(e.ladder_searched))
    }
}

/// 04:30-07:15 UTC: production's pg_dump; no reads of v1 then.
pub fn in_backup_window(now: u64) -> bool {
    let m = now % 86_400 / 60;
    (270..435).contains(&m)
}

/// Run `f` on a view of `v2` and return its result.
pub fn with<R>(v2: &dyn V2Read, mut f: impl FnMut(&dyn ViewSource) -> R) -> R {
    let mut out = None;
    v2.read_dyn(&mut |s| out = Some(f(s)));
    out.expect("V2Read::read_dyn must call its function")
}

/// Positions waiting to be compared again.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct State {
    pub pending: BTreeMap<String, Pending>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Pending {
    pub source: Source,
    pub first_unix: u64,
    pub last_unix: u64,
    /// Differing attempts so far.
    pub attempts: u32,
    pub body: bool,
}

impl State {
    pub fn load(path: &Path) -> State {
        std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self).unwrap()).map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    /// Where `obs/`, `passes.jsonl` and `state.json` live.
    pub out: PathBuf,
    /// Keys compared in every pass (the golden fixture's, for development).
    pub fixed: Vec<String>,
    pub random: usize,
    pub touched: usize,
    pub parents: usize,
    /// Root keys and how deep to follow their main lines.
    pub roots: Vec<String>,
    pub main_line_plies: usize,
    /// How many positions get their served answer compared.
    pub bodies: usize,
    pub seed: u64,
    /// See [`crate::settle`]; a pending position is asked again once this
    /// long has passed since its last attempt.
    pub settle_secs: u64,
    /// A position stops being asked again after this many differing attempts.
    pub max_attempts: u32,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            out: PathBuf::from("."),
            fixed: Vec::new(),
            random: 1000,
            touched: 2000,
            parents: 500,
            roots: Vec::new(),
            main_line_plies: 40,
            bodies: 120,
            seed: 1,
            settle_secs: 600,
            max_attempts: 4,
        }
    }
}

/// What a pass did (one line of `passes.jsonl`).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PassSummary {
    pub pass: String,
    pub at_unix: u64,
    pub secs: f64,
    pub compared: usize,
    pub by_source: BTreeMap<String, usize>,
    pub bodies: usize,
    pub differing: usize,
    /// Clean comparisons of positions nobody was waiting on, by source:
    /// counted here, not written to `obs/` (they settle nothing).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub clean: BTreeMap<String, usize>,
    pub pending_after: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v1_ids: Option<Ids>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v2_ids: Option<Ids>,
    /// v1 rows newer than v2's cursor, by id (how far behind v2 was).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behind_jobs: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

/// The sources of one pass, before reading anything.
pub struct Inputs<'a> {
    pub v1_rows: &'a mut dyn V1Rows,
    pub v1_bodies: Option<&'a mut dyn V1Bodies>,
    pub v2: &'a dyn V2Read,
    /// v2's cursor, read just before v2 is read (`None` when unknown).
    pub v2_ids: &'a mut dyn FnMut() -> Option<Ids>,
    /// Keys v1 touched recently, newest first.
    pub touched: Vec<String>,
    pub body_rules: Option<&'a BodyRules>,
}

/// Build the sample of a pass.
pub fn sample(cfg: &Config, state: &State, now: u64, v2r: &dyn V2Read, touched: &[String]) -> Vec<(String, Source)> {
    let mut out: Vec<(String, Source)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push = |out: &mut Vec<(String, Source)>, k: String, s: Source| {
        if crate::v1::is_key(&k) && seen.insert(k.clone()) {
            out.push((k, s));
        }
    };
    for (k, p) in &state.pending {
        if now >= p.last_unix + cfg.settle_secs {
            push(&mut out, k.clone(), p.source);
        }
    }
    for k in &cfg.fixed {
        push(&mut out, k.clone(), Source::Fixture);
    }
    let touched: Vec<String> = touched.iter().take(cfg.touched).cloned().collect();
    let (parents, lines, random) = with(v2r, |src| {
        let g = src.graph();
        let parents = v2::parents(g, &touched, cfg.parents);
        let lines: Vec<String> = cfg.roots.iter().flat_map(|r| v2::main_line(g, r, cfg.main_line_plies)).collect();
        let random = v2::random_keys(g, cfg.random, cfg.seed ^ now);
        (parents, lines, random)
    });
    for k in touched {
        push(&mut out, k, Source::Touched);
    }
    for k in parents {
        push(&mut out, k, Source::Parent);
    }
    for k in lines {
        push(&mut out, k, Source::MainLine);
    }
    for k in random {
        push(&mut out, k, Source::Random);
    }
    out
}

/// For each attempt whose `best_move` differs, the child each side's move
/// leads to, as that side holds it: v1's child row comes from v1 (one more
/// read by key for the children the batch did not hold), v2's from v2.
fn best_children(attempts: &mut [Attempt], batch: &crate::v1::Batch, inp: &mut Inputs<'_>, errors: &mut Vec<String>) {
    let mut want: Vec<(usize, String, String)> = Vec::new();
    for (i, a) in attempts.iter().enumerate() {
        if let Some(d) = a.diffs.iter().find(|d| d.what == "row" && d.field == "best_move")
            && let (Some(m1), Some(m2)) = (d.v1.as_str(), d.v2.as_str())
        {
            want.push((i, m1.to_string(), m2.to_string()));
        }
    }
    if want.is_empty() {
        return;
    }
    let v1_child = |key: &str, mv: &str| batch.edges.get(key).and_then(|e| e.get(mv)).cloned();
    let mut missing: Vec<String> =
        want.iter().filter_map(|(i, m1, _)| v1_child(&attempts[*i].key, m1)).filter(|c| !batch.rows.contains_key(c)).collect();
    missing.sort();
    missing.dedup();
    let mut extra = std::collections::HashMap::new();
    for part in missing.chunks(BATCH_KEYS) {
        match inp.v1_rows.read(part) {
            Ok(b) => extra.extend(b.rows),
            Err(e) => errors.push(format!("v1 read of {} best-move children: {e}", part.len())),
        }
    }
    for (i, m1, m2) in want {
        let a = &mut attempts[i];
        if let Some(c) = v1_child(&a.key, &m1)
            && let Some(row) = batch.rows.get(&c).or_else(|| extra.get(&c))
        {
            a.evidence.v1_best = Some(crate::obs::BestChild::of_row(&m1, &c, row));
        }
        let key = a.key.clone();
        a.evidence.v2_best = with(inp.v2, |src| v2::best_child(src.graph(), &key, &m2));
    }
}

/// The children shown by differing rows of the served move table, compared
/// on their stored rows (v1 by key, v2 from the graph), into the parent's
/// evidence.
fn move_children(
    attempts: &mut [Attempt],
    wants: Vec<(usize, String, String, String)>,
    batch: &crate::v1::Batch,
    inp: &mut Inputs<'_>,
    errors: &mut Vec<String>,
) {
    if wants.is_empty() {
        return;
    }
    let mut keys: Vec<String> = wants.iter().map(|w| w.3.clone()).collect();
    keys.sort();
    keys.dedup();
    let mut v1_rows: HashMap<String, crate::obs::Row> = HashMap::new();
    let missing: Vec<String> = keys.iter().filter(|k| !batch.rows.contains_key(*k)).cloned().collect();
    for part in missing.chunks(BATCH_KEYS) {
        match inp.v1_rows.read(part) {
            Ok(b) => v1_rows.extend(b.rows),
            Err(e) => errors.push(format!("v1 read of {} move-row children: {e}", part.len())),
        }
    }
    let none = HashSet::new();
    let v2_sides = with(inp.v2, |src| v2::observe(src, &keys, &none));
    let v2_rows: HashMap<&String, Option<crate::obs::Row>> = keys.iter().zip(v2_sides).map(|(k, s)| (k, s.row)).collect();
    for (i, path, uci, child) in wants {
        let r1 = batch.rows.get(&child).or_else(|| v1_rows.get(&child)).cloned();
        let r2 = v2_rows.get(&child).cloned().flatten();
        let s1 = Side { row: r1.clone(), ..Side::default() };
        let s2 = Side { row: r2.clone(), ..Side::default() };
        let diffs = diff(&s1, &s2, None);
        let keep = !diffs.is_empty();
        let obs = crate::obs::ChildObs {
            uci,
            key: child,
            diffs,
            v1_row: if keep { r1.as_ref().map(crate::compare::slim_row) } else { None },
            v2_row: if keep { r2.as_ref().map(crate::compare::slim_row) } else { None },
        };
        attempts[i].evidence.children.insert(path, obs);
    }
}

/// Compare `keys` now and return the attempts (nothing written).
pub fn compare_keys(
    keys: &[(String, Source)],
    body_keys: &HashSet<String>,
    inp: &mut Inputs<'_>,
    pass: &str,
    now: u64,
    errors: &mut Vec<String>,
) -> (Vec<Attempt>, Option<Ids>, Option<Ids>) {
    let mut attempts = Vec::with_capacity(keys.len());
    let (mut v1_last, mut v2_last) = (None, None);
    // (attempt index, row path, move, child key) of differing move rows.
    let mut child_wants: Vec<(usize, String, String, String)> = Vec::new();
    for chunk in keys.chunks(BATCH_KEYS) {
        let first = attempts.len();
        let names: Vec<String> = chunk.iter().map(|(k, _)| k.clone()).collect();
        let batch = match inp.v1_rows.read(&names) {
            Ok(b) => b,
            Err(e) => {
                errors.push(format!("v1 read of {} keys: {e}", names.len()));
                continue;
            }
        };
        let v2_ids = (inp.v2_ids)();
        let no_bodies = HashSet::new();
        let mut sides = with(inp.v2, |src| v2::observe(src, &names, &no_bodies));
        // Served answers: v1 then v2, one position at a time.
        let mut v1_bodies: HashMap<String, String> = HashMap::new();
        for (i, k) in names.iter().enumerate() {
            if !body_keys.contains(k) {
                continue;
            }
            let (Some(api), Some(row)) = (inp.v1_bodies.as_deref_mut(), batch.rows.get(k)) else { continue };
            let fen = row.get("fen").and_then(|f| f.as_str()).unwrap_or("").to_string();
            match api.query(&fen) {
                Ok(Some(b)) => {
                    v1_bodies.insert(k.clone(), b);
                    let one = [k.clone()];
                    let want: HashSet<String> = one.iter().cloned().collect();
                    let s = with(inp.v2, |src| v2::observe(src, &one, &want));
                    sides[i].body = s.into_iter().next().and_then(|s| s.body);
                }
                Ok(None) => {}
                Err(e) => errors.push(format!("v1 api/query: {e}")),
            }
        }
        for ((k, source), v2s) in chunk.iter().zip(sides) {
            let v1s =
                Side { row: batch.rows.get(k).cloned(), edges: batch.edges.get(k).cloned().unwrap_or_default(), body: v1_bodies.remove(k) };
            let v2s = if v1s.body.is_none() { Side { body: None, ..v2s } } else { v2s };
            let diffs = diff(&v1s, &v2s, inp.body_rules);
            if let (Some(b1), Some(b2)) = (&v1s.body, &v2s.body) {
                for (path, uci) in crate::compare::move_rows(&diffs, b1, b2) {
                    if let Some(child) = v1s.edges.get(&uci).or_else(|| v2s.edges.get(&uci)) {
                        child_wants.push((attempts.len(), path, uci, child.clone()));
                    }
                }
            }
            let mut evidence = Evidence::default();
            if !diffs.is_empty() {
                evidence.v1_row = v1s.row.as_ref().map(crate::compare::slim_row);
                evidence.v2_row = v2s.row.as_ref().map(crate::compare::slim_row);
                if let Some(d) = diffs.iter().find(|d| d.what == "row" && (d.field == "best_move" || d.field == "backed_move"))
                    && let (Some(a), Some(b)) = (d.v1.as_str(), d.v2.as_str())
                {
                    evidence.tie = with(inp.v2, |src| v2::tie(src.graph(), k, a, b));
                }
            }
            attempts.push(Attempt {
                key: k.clone(),
                source: *source,
                pass: pass.to_string(),
                at_unix: now,
                v1_ids: batch.ids.clone(),
                v2_ids: v2_ids.clone(),
                v1_hash: v1s.hash(),
                v2_hash: v2s.hash(),
                body: v1s.body.is_some(),
                diffs,
                evidence,
            });
        }
        best_children(&mut attempts[first..], &batch, inp, errors);
        move_children(&mut attempts, std::mem::take(&mut child_wants), &batch, inp, errors);
        v1_last = batch.ids.clone();
        v2_last = v2_ids;
    }
    (attempts, v1_last, v2_last)
}

/// A pass: sample, compare, append the attempts to `obs/<day>.jsonl`, update
/// `state.json`, append the summary to `passes.jsonl`.
pub fn run(cfg: &Config, inp: &mut Inputs<'_>, now: u64) -> Result<PassSummary, String> {
    let t0 = std::time::Instant::now();
    std::fs::create_dir_all(cfg.out.join("obs")).map_err(|e| e.to_string())?;
    let state_path = cfg.out.join("state.json");
    let mut state = State::load(&state_path);
    let pass = stamp(now);
    let keys = sample(cfg, &state, now, inp.v2, &inp.touched);
    // Served answers: positions asked again that had one, then the sample's order.
    let mut body_keys: HashSet<String> = HashSet::new();
    for (k, _) in &keys {
        if body_keys.len() >= cfg.bodies {
            break;
        }
        if state.pending.get(k).is_none_or(|p| p.body) {
            body_keys.insert(k.clone());
        }
    }
    let mut errors = Vec::new();
    let (attempts, v1_ids, v2_ids) = compare_keys(&keys, &body_keys, inp, &pass, now, &mut errors);
    // Write the attempts that matter to `settle`: those that differ and those
    // of positions asked again (a match there is `caught_up`).  A clean
    // comparison of a position nobody was waiting on is only counted.
    let path = cfg.out.join("obs").join(format!("{}.jsonl", day_of(now)));
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut text = String::new();
    let mut clean: BTreeMap<String, usize> = BTreeMap::new();
    for a in &attempts {
        if a.differs() || state.pending.contains_key(&a.key) {
            text.push_str(&serde_json::to_string(a).unwrap());
            text.push('\n');
        } else {
            *clean.entry(a.source.name().to_string()).or_default() += 1;
        }
    }
    f.write_all(text.as_bytes()).map_err(|e| format!("{}: {e}", path.display()))?;
    // Ask again what differed; forget what matched or ran out of attempts.
    for a in &attempts {
        if a.differs() {
            let p = state.pending.entry(a.key.clone()).or_insert(Pending {
                source: a.source,
                first_unix: now,
                last_unix: now,
                attempts: 0,
                body: a.body,
            });
            p.attempts += 1;
            p.last_unix = now;
            p.body |= a.body;
            if p.attempts >= cfg.max_attempts {
                state.pending.remove(&a.key);
            }
        } else {
            state.pending.remove(&a.key);
        }
    }
    state.save(&state_path)?;
    let mut by_source: BTreeMap<String, usize> = BTreeMap::new();
    for a in &attempts {
        *by_source.entry(a.source.name().to_string()).or_default() += 1;
    }
    let behind_jobs = match (&v1_ids, &v2_ids) {
        (Some(a), Some(b)) => Some(a.job.saturating_sub(b.job)),
        _ => None,
    };
    let summary = PassSummary {
        pass,
        at_unix: now,
        secs: t0.elapsed().as_secs_f64(),
        compared: attempts.len(),
        by_source,
        bodies: attempts.iter().filter(|a| a.body).count(),
        differing: attempts.iter().filter(|a| a.differs()).count(),
        clean,
        pending_after: state.pending.len(),
        v1_ids,
        v2_ids,
        behind_jobs,
        errors,
    };
    let mut pf = std::fs::OpenOptions::new().create(true).append(true).open(cfg.out.join("passes.jsonl")).map_err(|e| e.to_string())?;
    writeln!(pf, "{}", serde_json::to_string(&summary).unwrap()).map_err(|e| e.to_string())?;
    Ok(summary)
}

/// One pass at a time per output directory: `pass.lock` holds the pid and
/// start time; a lock older than `stale_secs` is taken over.
pub struct Lock {
    path: PathBuf,
}

impl Lock {
    pub fn take(out: &Path, now: u64, stale_secs: u64) -> Result<Lock, String> {
        std::fs::create_dir_all(out).map_err(|e| e.to_string())?;
        let path = out.join("pass.lock");
        let body = format!("{} {now}\n", std::process::id());
        for _ in 0..2 {
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut f) => {
                    f.write_all(body.as_bytes()).map_err(|e| e.to_string())?;
                    return Ok(Lock { path });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let started =
                        std::fs::read_to_string(&path).ok().and_then(|t| t.split_whitespace().nth(1)?.parse::<u64>().ok()).unwrap_or(0);
                    if now.saturating_sub(started) < stale_secs {
                        return Err(format!("another pass holds {} (started at unix {started})", path.display()));
                    }
                    let _ = std::fs::remove_file(&path);
                }
                Err(e) => return Err(format!("{}: {e}", path.display())),
            }
        }
        Err(format!("could not take {}", path.display()))
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_pass_at_a_time() {
        let d = tempfile::tempdir().unwrap();
        let a = Lock::take(d.path(), 1000, 3600).unwrap();
        assert!(Lock::take(d.path(), 1001, 3600).is_err());
        drop(a);
        let _b = Lock::take(d.path(), 1002, 3600).unwrap();
        // A lock left by a dead pass is taken over once stale.
        std::mem::forget(_b);
        assert!(Lock::take(d.path(), 1100, 3600).is_err());
        assert!(Lock::take(d.path(), 1002 + 3600, 3600).is_ok());
    }
}
