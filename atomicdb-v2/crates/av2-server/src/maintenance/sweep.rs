//! BKD-12.2 `sweep_stale_backed`: find the open positions whose backed value
//! one level of the backup would rewrite, and repair those that stay stale.
//!
//! Every 15 minutes (v1's `atomicdb-backed-sweep.timer`: `OnBootSec=10min`,
//! `OnUnitActiveSec=15min`), with v1's defaults.  Feeds:
//!
//! 1. `guards`: the frontiers of the `BACKED_GUARD` events since the last run
//!    (v2's ascents keep v1's size guards, D2, and v2 has no
//!    `carry_cut_ascents`, BKD-9.2: this feed is the only one that carries a
//!    cut ascent on), continued without a check, up to `max_generation`;
//! 3. `rotation`: a slice of the table in id order (v1: physical order),
//!    sized from the time since the last run so that the whole table is read
//!    every `rotation_days`;
//! 4. `spine`: the start position's support spine with every open reply on
//!    it, then the side spines of the first moves.
//!
//! 5. `recheck` (v2 only): the keys of a file an operator left
//!    ([`RECHECK_FILE`] in the store's directory, one hex key per line), at
//!    most [`RECHECK_KEYS`] a run; the file keeps the rest and goes away
//!    when it is done.  After a change of rule it corrects the rows known
//!    to be wrong in hours.  While the file is there `max_changes` and
//!    `max_cut` are off and `max_seconds` alone bounds a run: one repair
//!    ascent rewrites up to 50,000 rows, so those valves let one batch of
//!    50 through a run, which is less than the rotation finds.  Removing
//!    the file ends it.
//!
//! plus the keys a valve held back last time.  What 3 and 4 (and the held
//! keys) find stale is checked again after `settle`, and repaired, with
//! `open_only`, only if still stale with the same stored numbers; then the
//! guard continuations.  Valves: `max_changes`, `max_cut`,
//! `max_stale_fraction` (the rotation's findings reported, not repaired),
//! `max_seconds`.  One `BACKED_SWEEP` event per run carries the findings and
//! the cursors the next run starts from: `pending` (keys to check again) and
//! `pending_guard` (continuations held back by a valve, by the generation of
//! their cut, so that `max_generation` still ends a cascade carried from run
//! to run; `pending_over_generation` counts the keys left to the rotation).
//! The check decides a level with the repair ascent's `RulesConfig`.
//!
//! Not ported (see `mod.rs`): feed 2 (merge points of overlapping ingests),
//! the closure check of those merge points (CAS-6 backstop) and the hold-off
//! of positions whose ingest is in flight (Q-4.20): v1 races only.

use super::{Ctx, LoggedEvent, MaintInput, MaintOutput, chunks, hex_of, id_of, read, scan};
use av2_model::{Edge, GraphRead, PosId, Status};
use av2_rules::backed::Backed;
use av2_rules::config::RulesConfig;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

pub const SWEEP_EVENT: &str = "BACKED_SWEEP";
pub const GUARD_EVENT: &str = "BACKED_GUARD";
/// Before the first run the slice is sized as if the last one ran this long
/// ago, and never for more than a day.
pub const FIRST_INTERVAL_SECONDS: f64 = 900.0;
pub const MAX_INTERVAL_SECONDS: f64 = 86_400.0;
/// Keys a run hands to the next one (held back by a valve), at most.
pub const PENDING_KEYS: usize = 2_000;
pub const EXAMPLES: usize = 5;
/// Feed 5: the file's name, and the keys a run works on, the ones held back
/// last time included (fewer than [`PENDING_KEYS`]: a run cut short by its
/// time loses none).
pub const RECHECK_FILE: &str = "recheck.keys";
pub const RECHECK_KEYS: usize = 1_500;
/// The stale-fraction valve only judges a rotation slice this large.
pub const ROTATION_MIN_SAMPLE: usize = 200;
/// How far the spine walk goes down (`BACKED_ECHO_PLIES`).
pub const SPINE_MAX_PLIES: u32 = av2_rules::config::BACKED_ECHO_PLIES as u32;

/// The command's options, with v1's defaults (the timer passes none).
#[derive(Clone, Debug)]
pub struct SweepConfig {
    pub rotation_days: f64,
    /// Ids to read this run instead of the `rotation_days` share (0 = share).
    pub units: u64,
    pub settle: Duration,
    pub check_batch: usize,
    pub repair_batch: usize,
    pub chunk: usize,
    pub max_generation: u32,
    pub max_changes: u64,
    pub max_cut: u64,
    pub max_stale_fraction: f64,
    pub max_seconds: f64,
    pub guards: bool,
    pub rotation: bool,
    pub spine: bool,
    pub dry_run: bool,
    /// The recompute after a change of rule (`--maint-sweep-boost-until`):
    /// until this wall-clock time (ms, 0 = never) a run reads the table at
    /// [`SweepBoost::rotation_days`], repairs up to
    /// [`SweepBoost::max_changes`], and the stale-fraction valve is off (a
    /// change of rule is exactly what it holds back).  The writer is still
    /// shared as before: inputs are bounded and the job sleeps as long as
    /// each one took.  After the deadline the run is the default one again,
    /// without a restart.
    pub boost: Option<SweepBoost>,
    /// Feed 5's file (none = no such feed).
    pub recheck: Option<std::path::PathBuf>,
    /// The rules the writer's repair ascents run with (the pipeline's
    /// `RulesConfig`, the default one in `av2-server`): the check decides a
    /// level exactly as they do, so what it finds stale is what they change.
    pub rules: RulesConfig,
}

/// See [`SweepConfig::boost`].
#[derive(Clone, Debug, PartialEq)]
pub struct SweepBoost {
    pub until_ms: i64,
    pub rotation_days: f64,
    pub max_changes: u64,
}

/// `YYYY-MM-DDTHH:MM[:SS]Z` (UTC) as Unix milliseconds.
pub fn parse_utc_ms(s: &str) -> Option<i64> {
    let s = s.strip_suffix('Z')?;
    let (date, time) = s.split_once('T')?;
    let d: Vec<i64> = date.split('-').map(|x| x.parse().ok()).collect::<Option<_>>()?;
    let t: Vec<i64> = time.split(':').map(|x| x.parse().ok()).collect::<Option<_>>()?;
    let (&[y, mo, da], 2..=3) = (d.as_slice(), t.len()) else { return None };
    let (h, mi, se) = (t[0], t[1], t.get(2).copied().unwrap_or(0));
    if !(1..=12).contains(&mo) || !(1..=31).contains(&da) || !(0..24).contains(&h) || !(0..60).contains(&mi) || !(0..61).contains(&se) {
        return None;
    }
    // Days from the civil date (H. Hinnant's algorithm).
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if mo > 2 { mo - 3 } else { mo + 9 }) + 2) / 5 + da - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 24 + h) * 60 + mi) * 60_000 + se * 1000)
}

impl SweepConfig {
    /// The settings of a run that starts at `now_ms`.
    pub fn at(&self, now_ms: i64) -> SweepConfig {
        match &self.boost {
            Some(b) if now_ms < b.until_ms => SweepConfig {
                rotation_days: b.rotation_days,
                max_changes: b.max_changes,
                max_stale_fraction: f64::INFINITY,
                ..self.clone()
            },
            _ => self.clone(),
        }
    }
}

impl Default for SweepConfig {
    fn default() -> Self {
        SweepConfig {
            rotation_days: 7.0,
            units: 0,
            settle: Duration::from_secs(300),
            check_batch: 500,
            repair_batch: 50,
            chunk: 2_000,
            max_generation: 2,
            max_changes: 10_000,
            max_cut: 3,
            max_stale_fraction: 0.2,
            max_seconds: 600.0,
            guards: true,
            rotation: true,
            spine: true,
            dry_run: false,
            boost: None,
            recheck: None,
            rules: RulesConfig::default(),
        }
    }
}

/// The job: its options, and the last receipt when there is no event log
/// to read it from (a store without `--meta`).
pub struct Sweep {
    pub cfg: SweepConfig,
    memory: Option<LoggedEvent>,
}

type Found = BTreeMap<PosId, (Backed, Backed)>;

#[derive(Default)]
struct Counts {
    checked: u64,
    stale: u64,
    confirmed: u64,
    moved: u64,
    resolved: u64,
    held: u64,
    ascents: u64,
    changed: u64,
    cut: u64,
}

/// Which of the four numbers differs first: value, move, plies, support.
pub fn kind(stored: &Backed, decided: &Backed) -> &'static str {
    if stored.value != decided.value {
        "value"
    } else if stored.mv != decided.mv {
        "move"
    } else if stored.plies != decided.plies {
        "plies"
    } else if stored.quality != decided.quality {
        "support"
    } else {
        "none"
    }
}

fn backed_json(b: &Backed) -> Value {
    json!([b.value, if b.mv.is_none() { Value::Null } else { json!(b.mv.to_uci()) }, b.plies, b.quality])
}

/// The strings of a JSON array (nothing for anything else).
fn hex_list(v: Option<&Value>) -> Vec<String> {
    v.and_then(|p| p.as_array()).map(|a| a.iter().filter_map(|k| k.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

/// Feed 5: the keys of this run (at most `room`) and the ones the file
/// keeps.  No file, no feed; an unreadable one is reported and left alone.
fn take_recheck(path: &std::path::Path, room: usize) -> Option<(Vec<String>, Vec<String>)> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            eprintln!("av2-server: sweep_stale_backed: {}: {e}", path.display());
            return None;
        }
    };
    let mut keys: Vec<String> = text.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect();
    let rest = keys.split_off(keys.len().min(room));
    Some((keys, rest))
}

/// The file after a run: the rest; it goes away once nothing is left in it
/// or held back.
fn keep_recheck(path: &std::path::Path, rest: &[String], held_back: bool) {
    let r = if rest.is_empty() && !held_back { std::fs::remove_file(path) } else { std::fs::write(path, rest.join("\n") + "\n") };
    if let Err(e) = r {
        eprintln!("av2-server: sweep_stale_backed: {}: {e}", path.display());
    }
}

fn dedup(v: Vec<PosId>) -> Vec<PosId> {
    let mut seen = HashSet::new();
    v.into_iter().filter(|k| seen.insert(*k)).collect()
}

fn open(g: &dyn GraphRead, id: PosId) -> bool {
    id.0 < g.len() && g.core(id).status() == Status::Unknown
}

/// The child `id`'s `backed_move` points at, if `id` is open and has one.
fn arrow_child(g: &dyn GraphRead, id: PosId, buf: &mut Vec<Edge>) -> Option<PosId> {
    if !open(g, id) {
        return None;
    }
    let mv = g.core(id).backed_move;
    if mv.is_none() {
        return None;
    }
    buf.clear();
    g.children(id, buf);
    buf.iter().find(|e| e.mv == mv).map(|e| e.child)
}

/// Feed 4: the support spine of the start position and every open reply of
/// each position on it, then the side spines (the spine of every open first
/// move of White and of every open reply to the main line's first move, the
/// positions only).  Returns the keys and the two summaries.
pub fn spine(g: &dyn GraphRead) -> (Vec<PosId>, Value, Value) {
    let Some(start) = id_of(g, &av2_chess::root_key().to_hex()) else {
        return (Vec::new(), json!({"plies": 0, "candidates": 0}), json!({"branches": 0, "plies": 0, "candidates": 0}));
    };
    let mut buf = Vec::new();
    let (mut keys, mut seen, mut plies) = (Vec::new(), HashSet::new(), 0u32);
    let mut key = Some(start);
    while let Some(k) = key {
        if !seen.insert(k) || plies >= SPINE_MAX_PLIES || !open(g, k) {
            break;
        }
        keys.push(k);
        buf.clear();
        g.children(k, &mut buf);
        let arrow = g.core(k).backed_move;
        let mut next = None;
        for e in &buf {
            if open(g, e.child) {
                keys.push(e.child);
                if e.mv == arrow && !arrow.is_none() {
                    next = Some(e.child);
                }
            }
        }
        key = next;
        plies += 1;
    }
    let main = dedup(keys);
    let spine_summary = json!({"plies": plies, "candidates": main.len()});
    // Side spines.
    let main_set: HashSet<PosId> = main.iter().copied().collect();
    let mut roots = Vec::new();
    let first = arrow_child(g, start, &mut buf);
    for parent in [Some(start), first].into_iter().flatten() {
        buf.clear();
        g.children(parent, &mut buf);
        roots.extend(buf.iter().filter(|e| open(g, e.child)).map(|e| e.child));
    }
    let (mut side, mut side_plies, mut branches) = (Vec::new(), 0u32, 0u32);
    let mut kb = Vec::new();
    for root in dedup(roots) {
        let mut key = arrow_child(g, root, &mut kb);
        let mut seen = HashSet::from([root]);
        let mut depth = 0;
        branches += 1;
        while let Some(k) = key {
            if !seen.insert(k) || depth >= SPINE_MAX_PLIES || !open(g, k) {
                break;
            }
            if !main_set.contains(&k) {
                side.push(k);
            }
            key = arrow_child(g, k, &mut kb);
            depth += 1;
        }
        side_plies += depth;
    }
    let side = dedup(side);
    let side_summary = json!({"branches": branches, "plies": side_plies, "candidates": side.len()});
    let mut all = main;
    all.extend(side);
    (dedup(all), spine_summary, side_summary)
}

/// Feed 3's filter: open, and expanded or backed.
pub fn rotation_candidate(g: &dyn GraphRead, id: PosId) -> bool {
    let c = g.core(id);
    c.status() == Status::Unknown && (c.expanded() || c.backed().is_some())
}

impl Sweep {
    pub fn new(cfg: SweepConfig) -> Sweep {
        Sweep { cfg, memory: None }
    }

    fn check(&self, ctx: &Ctx, keys: &[PosId]) -> Found {
        let mut ids: Vec<PosId> = keys.to_vec();
        ids.sort_unstable();
        ids.dedup();
        let mut found = Found::new();
        for batch in chunks(&ids, self.cfg.check_batch) {
            let rows = read(ctx.host, |g| {
                av2_rules::ascent::stale_backed_rows_for(g, &batch, &mut av2_rules::loops::V1Loops::default(), &self.cfg.rules)
            });
            for (id, stored, decided) in rows {
                found.insert(id, (stored, decided));
            }
        }
        found
    }

    pub fn run(&mut self, ctx: &Ctx) -> Result<String, String> {
        let host = ctx.host;
        let t0 = host.now_ms();
        let mut cfg = self.cfg.at(t0);
        let elapsed = || (host.now_ms() - t0) as f64 / 1000.0;
        let log = host.log();
        let last: Option<LoggedEvent> = match log {
            Some(l) => l.last_with(SWEEP_EVENT, "cursors")?,
            None => self.memory.clone(),
        };
        let cursors = last.as_ref().and_then(|l| l.payload.get("cursors")).cloned().unwrap_or(Value::Null);
        let mut new_cursors = serde_json::Map::new();
        let mut summary = serde_json::Map::new();
        summary.insert("mode".into(), json!("scheduled"));
        let now = host.now_ms();

        // Pending keys, rotation, spine (feed 2 is not ported).  `pending` is
        // checked again; `pending_guard` holds the guard continuations a
        // valve held back, by the generation of their cut, and goes on with
        // feed 1.  A receipt from before `pending_guard` mixed both in
        // `pending` without their generation: those keys are not relaunched
        // (a continuation relaunched as generation 1 climbs for ever) and
        // are left to the rotation.
        let last_payload = last.as_ref().map(|l| &l.payload);
        let pending_hex = hex_list(last_payload.and_then(|p| p.get("pending")));
        let old_format = last_payload.is_some_and(|p| p.get("pending_guard").is_none());
        let mut pending_over_generation = 0u64;
        let pending_in: Vec<PosId> = if old_format {
            pending_over_generation += pending_hex.len() as u64;
            Vec::new()
        } else {
            read(host, |g| pending_hex.iter().filter_map(|k| id_of(g, k)).collect())
        };
        let carried: BTreeMap<u32, Vec<String>> = last_payload
            .and_then(|p| p.get("pending_guard"))
            .and_then(|p| p.as_object())
            .map(|o| o.iter().filter_map(|(g, keys)| Some((g.parse().ok()?, hex_list(Some(keys))))).collect())
            .unwrap_or_default();
        let mut candidates = pending_in.clone();
        let mut rotation: Vec<PosId> = Vec::new();
        if cfg.rotation {
            let total = read(host, |g| g.len());
            let unit_ok = cursors.get("rotation_unit").is_none_or(|u| u.is_null() || u == "id");
            let mut start = cursors.get("rotation").and_then(|v| v.as_u64()).unwrap_or(0);
            if !unit_ok || start >= total {
                start = 0;
            }
            let units = if cfg.units > 0 {
                cfg.units
            } else {
                let since = match &last {
                    Some(l) => (now - l.ts) as f64 / 1000.0,
                    None => FIRST_INTERVAL_SECONDS,
                };
                let since = since.clamp(60.0, MAX_INTERVAL_SECONDS);
                let days = cfg.rotation_days.max(1e-3);
                (total as f64 * since / (days * 86_400.0)).ceil() as u64
            };
            let stop = total.min(start + units.max(1));
            rotation = if total > 0 { scan(host, start, stop, |g, id| rotation_candidate(g, id).then_some(id)) } else { Vec::new() };
            summary
                .insert("rotation".into(), json!({"unit": "id", "from": start, "to": stop, "total": total, "candidates": rotation.len()}));
            new_cursors.insert("rotation".into(), json!(if stop < total { stop } else { 0 }));
            new_cursors.insert("rotation_unit".into(), json!("id"));
            candidates.extend(&rotation);
        }
        if cfg.spine {
            let (keys, s, side) = read(host, spine);
            summary.insert("spine".into(), s);
            summary.insert("side_spines".into(), side);
            candidates.extend(keys);
        }
        let recheck_file = cfg.recheck.as_deref().and_then(|p| Some((p, take_recheck(p, RECHECK_KEYS.saturating_sub(pending_in.len()))?)));
        if let Some((_, (keys, rest))) = &recheck_file {
            let ids: Vec<PosId> = read(host, |g| keys.iter().filter_map(|k| id_of(g, k)).collect());
            summary.insert("recheck".into(), json!({"keys": keys.len(), "known": ids.len(), "left": rest.len()}));
            candidates.extend(ids);
            (cfg.max_changes, cfg.max_cut) = (u64::MAX, u64::MAX);
        }
        let mut guards: BTreeMap<u32, Vec<String>> = BTreeMap::new();
        if cfg.guards {
            match log {
                None => {
                    summary.insert("guards".into(), json!({"events": 0, "no_event_log": true}));
                }
                Some(l) => {
                    let settled = now - cfg.settle.as_millis() as i64;
                    let cursor = cursors.get("guard_event").and_then(|v| v.as_i64());
                    let from = match cursor {
                        Some(id) => l.ts_of(id)?.unwrap_or(0),
                        None => settled - (FIRST_INTERVAL_SECONDS * 1000.0) as i64,
                    };
                    let events = l.since(GUARD_EVENT, cursor, from, settled)?;
                    let (mut seen, mut held, mut last_id) = (0u64, 0u64, cursor);
                    let mut sets: BTreeMap<u32, HashSet<String>> = BTreeMap::new();
                    for e in events {
                        seen += 1;
                        last_id = Some(e.id);
                        let generation = e.payload.get("generation").and_then(|g| g.as_u64()).unwrap_or(0) as u32;
                        let keys: Vec<String> = e
                            .payload
                            .get("keys")
                            .and_then(|k| k.as_array())
                            .map(|a| a.iter().filter_map(|k| k.as_str().map(str::to_string)).collect())
                            .unwrap_or_default();
                        if keys.is_empty() {
                            continue;
                        }
                        if generation >= cfg.max_generation {
                            held += keys.len() as u64;
                            continue;
                        }
                        let set = sets.entry(generation).or_default();
                        let list = guards.entry(generation).or_default();
                        for k in keys {
                            if set.insert(k.clone()) {
                                list.push(k);
                            }
                        }
                    }
                    let per: serde_json::Map<String, Value> = guards.iter().map(|(g, k)| (g.to_string(), json!(k.len()))).collect();
                    summary.insert("guards".into(), json!({"events": seen, "held_back": held, "keys": per}));
                    new_cursors.insert("guard_event".into(), json!(last_id));
                }
            }
        }
        // The continuations held back last time, with the generation they had.
        let mut pending_guard_in = 0u64;
        if cfg.guards {
            for (generation, keys) in carried {
                if generation >= cfg.max_generation {
                    pending_over_generation += keys.len() as u64;
                    continue;
                }
                let list = guards.entry(generation).or_default();
                let mut set: HashSet<String> = list.iter().cloned().collect();
                for k in keys {
                    pending_guard_in += 1;
                    if set.insert(k.clone()) {
                        list.push(k);
                    }
                }
            }
        }
        summary.insert("pending_in".into(), json!(pending_in.len()));
        summary.insert("pending_guard_in".into(), json!(pending_guard_in));
        let candidates = dedup(candidates);

        // First check.
        let first = self.check(ctx, &candidates);
        let mut c = Counts { checked: candidates.len() as u64, stale: first.len() as u64, ..Counts::default() };
        ctx.metrics.checked.inc(candidates.len() as u64);
        let mut kinds: BTreeMap<&str, u64> = BTreeMap::new();
        for (s, d) in first.values() {
            *kinds.entry(kind(s, d)).or_default() += 1;
        }
        summary.insert("kinds".into(), json!(kinds));
        let examples: Vec<Value> = read(host, |g| {
            first
                .iter()
                .take(EXAMPLES)
                .map(|(id, (s, d))| json!({"key": hex_of(g, *id), "stored": backed_json(s), "decided": backed_json(d)}))
                .collect()
        });
        summary.insert("examples".into(), json!(examples));

        // The stale-fraction valve: too much of the sample stale is a change
        // of rule, which wants a deliberate recascade, not a sweep.
        let mut valves: Vec<&str> = Vec::new();
        let rotation_set: HashSet<PosId> = rotation.iter().copied().collect();
        let rotation_stale = first.keys().filter(|k| rotation_set.contains(k)).count();
        summary.insert("rotation_stale".into(), json!(rotation_stale));
        let mut held: HashSet<PosId> = HashSet::new();
        if rotation.len() >= ROTATION_MIN_SAMPLE && rotation_stale as f64 > cfg.max_stale_fraction * rotation.len() as f64 {
            valves.push("stale-fraction");
            held = rotation_set;
            c.held = rotation_stale as u64;
        }

        // The second look, after the settle.
        let mut confirmed: Vec<PosId> = Vec::new();
        let mut pending: Vec<PosId> = Vec::new();
        let recheck: Vec<PosId> = first.keys().copied().filter(|k| !held.contains(k)).collect();
        if !recheck.is_empty() {
            let settle = cfg.settle.as_secs_f64();
            if elapsed() + settle >= cfg.max_seconds {
                valves.push("max-seconds");
                pending.extend(&recheck);
            } else {
                if settle > 0.0 && !host.sleep(cfg.settle, ctx.stop) {
                    return Err("stopped during the settle".into());
                }
                let again = self.check(ctx, &recheck);
                for (k, (stored, _)) in &again {
                    if *stored == first[k].0 {
                        confirmed.push(*k);
                    } else {
                        c.moved += 1;
                    }
                }
                c.resolved = recheck.iter().filter(|k| !again.contains_key(k)).count() as u64;
            }
        }
        confirmed.sort_unstable();
        c.confirmed = confirmed.len() as u64;

        // Repairs: the confirmed positions in small ascents, then the
        // continuations of cut ascents, a chunk per ascent.
        // A work item: (generation of the ascent, from a cut ascent, seeds).
        // What a valve holds back goes to the next run: the confirmed seeds
        // to be checked again (`pending`), the continuations with the
        // generation of their cut (`pending_guard`), so that `max_generation`
        // still ends them.
        let mut unsettled: Vec<PosId> = Vec::new();
        let mut pending_guard: BTreeMap<u32, Vec<PosId>> = BTreeMap::new();
        let mut hold_back = |rest: &[(u32, bool, Vec<PosId>)], pending: &mut Vec<PosId>| {
            for (generation, continued, keys) in rest {
                if *continued {
                    pending_guard.entry(generation - 1).or_default().extend(keys);
                } else {
                    pending.extend(keys);
                }
            }
        };
        if !cfg.dry_run {
            let mut work: Vec<(u32, bool, Vec<PosId>)> = chunks(&confirmed, cfg.repair_batch).into_iter().map(|b| (1, false, b)).collect();
            for (generation, keys) in &guards {
                let ids: Vec<PosId> = read(host, |g| keys.iter().filter_map(|k| id_of(g, k)).collect());
                work.extend(chunks(&ids, cfg.chunk).into_iter().map(|b| (generation + 1, true, b)));
            }
            for (i, (generation, _, keys)) in work.iter().enumerate() {
                let stop = if c.changed >= cfg.max_changes {
                    Some("max-changes")
                } else if c.cut >= cfg.max_cut {
                    Some("max-cut")
                } else if elapsed() >= cfg.max_seconds {
                    Some("max-seconds")
                } else if ctx.stopping() {
                    Some("stopped")
                } else {
                    None
                };
                if let Some(s) = stop {
                    valves.push(s);
                    hold_back(&work[i..], &mut pending);
                    break;
                }
                let input = MaintInput::Ascent { now: host.now_ms(), seeds: keys.clone(), open_only: true, generation: *generation };
                match ctx.submit(input) {
                    Ok(MaintOutput::Ascent { changed, guard, .. }) => {
                        c.ascents += 1;
                        c.changed += changed;
                        ctx.metrics.written.inc(changed);
                        if matches!(guard, Some("ply-guard" | "node-budget")) {
                            c.cut += 1;
                            unsettled.extend(keys.iter().take(3));
                        }
                    }
                    Ok(other) => return Err(format!("unexpected output {other:?}")),
                    Err(e) if ctx.stopping() => {
                        let _ = e;
                        valves.push("stopped");
                        hold_back(&work[i..], &mut pending);
                        break;
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        let mut seen_valve = HashSet::new();
        let valve: Vec<&str> = valves.into_iter().filter(|v| seen_valve.insert(*v)).collect();
        summary.insert("valve".into(), if valve.is_empty() { Value::Null } else { json!(valve.join(",")) });
        let pending = dedup(pending);
        let mut guard_room = PENDING_KEYS;
        let mut guard_dropped = 0usize;
        let (pending_hex, guard_hex, unsettled_hex): (Vec<String>, serde_json::Map<String, Value>, Vec<String>) = read(host, |g| {
            let guard_hex = pending_guard
                .iter()
                .map(|(generation, keys)| {
                    let keys = dedup(keys.clone());
                    let take = keys.len().min(guard_room);
                    guard_room -= take;
                    guard_dropped += keys.len() - take;
                    (generation.to_string(), json!(keys[..take].iter().map(|k| hex_of(g, *k)).collect::<Vec<_>>()))
                })
                .collect();
            (
                pending.iter().take(PENDING_KEYS).map(|k| hex_of(g, *k)).collect(),
                guard_hex,
                dedup(unsettled.clone()).iter().take(20).map(|k| hex_of(g, *k)).collect(),
            )
        });
        summary.insert("pending".into(), json!(pending_hex));
        summary.insert("pending_dropped".into(), json!(pending.len().saturating_sub(PENDING_KEYS)));
        summary.insert("pending_guard".into(), Value::Object(guard_hex));
        summary.insert("pending_guard_dropped".into(), json!(guard_dropped));
        summary.insert("pending_over_generation".into(), json!(pending_over_generation));
        summary.insert("unsettled".into(), json!(unsettled_hex));
        let counts: HashMap<&str, u64> = HashMap::from([
            ("checked", c.checked),
            ("stale", c.stale),
            ("confirmed", c.confirmed),
            ("moved", c.moved),
            ("resolved", c.resolved),
            ("held", c.held),
            ("ascents", c.ascents),
            ("changed", c.changed),
            ("cut", c.cut),
        ]);
        for (k, v) in &counts {
            summary.insert((*k).into(), json!(v));
        }
        summary.insert("seconds".into(), json!((elapsed() * 10.0).round() / 10.0));
        summary.insert("cursors".into(), Value::Object(new_cursors));
        let payload = Value::Object(summary);
        if !cfg.dry_run {
            let now = host.now_ms();
            ctx.submit(MaintInput::Record { now, kind: SWEEP_EVENT.into(), payload: payload.clone() })?;
            if log.is_none() {
                self.memory = Some(LoggedEvent { id: 0, ts: now, payload: payload.clone() });
            }
            // Only now: a run that failed takes the same keys again.
            if let Some((p, (_, rest))) = &recheck_file {
                keep_recheck(p, rest, !pending.is_empty());
            }
        }
        Ok(format!(
            "sweep_stale_backed (scheduled{}): checked={} stale={} confirmed={} changed={} ascents={} cut={} valve={} seconds={}",
            if cfg.dry_run { ", dry run" } else { "" },
            c.checked,
            c.stale,
            c.confirmed,
            c.changed,
            c.ascents,
            c.cut,
            payload["valve"],
            payload["seconds"]
        ))
    }
}
