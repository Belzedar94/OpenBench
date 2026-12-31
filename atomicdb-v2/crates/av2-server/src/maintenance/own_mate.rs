//! The one-off pass of the losing side's own mate (jean, 20-Dec-2026): the
//! rule of the 17-Dec poll (`av2_closure::mate::close_by_own_line`) applied
//! to the searches stored before it existed.
//!
//! A position closes here exactly when its stored search would have closed
//! it had the rule been on when it landed (`av2_landing::apply::land`):
//!
//! - it is open, and its stored showcase's best line for the mover (EXP-2.1:
//!   the first strictly better eval among the lines at or above the write
//!   depth threshold, on moves the graph has) is a mate against the mover;
//! - the pass that wrote the showcase searched every move (the newest pass
//!   record with `showcase: true` says `restricted: false`; a position
//!   whose record is gone is left alone);
//! - the line is legal and ends in the mate it claims (`verify_mate_pv`),
//!   and the child it leads to is already closed for the winner;
//! - the bounded AND/OR proof of the line, as the landing runs it (200,000
//!   positions, the line as hint), proves it.  Who sent a stored search is
//!   not known, so every search is treated as an untrusted one: an
//!   INCONCLUSIVE proof closes nothing unless the run asks for it
//!   (`inconclusive=1`, the trusted worker's gate).
//!
//! With `file=NAME` (jean, 30-Dec-2026) the proofs were made beforehand,
//! beside the service, and the sender of each search looked up in the
//! projection: the file lists the positions to close, with the line that was
//! read.  Everything but the proof is checked again here, and a position
//! whose line is another one by now is left alone.
//!
//! The candidates are found and proved on the job's thread; each closure is
//! one [`MaintInput::OwnMate`], which the writer applies only if the position
//! is still open with the same stored showcase and the rule is on, then
//! climbs from it.  `POST /admin/own-mate-pass` starts a run on its own
//! thread; `dry_run=1` reports what a run would close and writes nothing.

use super::{Ctx, JobMetrics, MaintInput, MaintOutput, hex_of};
use av2_chess::mate::{PROOF_BUDGET_POSITIONS, Steps, Verdict, prove_forced_mate, verify_mate_pv};
use av2_landing::apply::{PyNum, is_shallow};
use av2_landing::showcase::Stored;
use av2_model::key::Key;
use av2_model::{BlobRef, Edge, GraphRead, Move, PosId, Status};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// A stored eval past the tablebase band is a mate score (`bands::TB_TOP`).
const MATE_FLOOR: i32 = av2_rules::bands::TB_TOP;

#[derive(Clone, Debug, Default)]
pub struct OwnMateConfig {
    /// The write depth threshold the landings use (`--min-line-depth`).
    pub min_line_depth: u32,
    /// Close on an INCONCLUSIVE proof too (the trusted worker's gate).
    pub inconclusive: bool,
    /// Report, write nothing.
    pub dry_run: bool,
    /// Stop after this many closures.
    pub limit: Option<u64>,
    /// Where the lists are, and the one of this run ([`parse_list`]).
    pub dir: PathBuf,
    pub file: Option<String>,
}

/// A list of positions to close: `KEY LINE` on each line, the moves of the
/// line from the position, joined by commas.
pub fn parse_list(text: &str) -> Result<Vec<(Key, Vec<String>)>, String> {
    let row = |(i, l): (usize, &str)| {
        let (key, line) = l.split_once(' ').ok_or(format!("line {}: no moves", i + 1))?;
        let key = Key::from_hex(key).map_err(|_| format!("line {}: not a key", i + 1))?;
        Ok((key, line.split(',').map(str::to_string).collect()))
    };
    text.lines().enumerate().filter(|(_, l)| !l.is_empty()).map(row).collect()
}

/// The positions of a list per read.
const LIST_READ: usize = 100;

/// One position the rule would close, as read.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub pos: PosId,
    pub child: PosId,
    pub child_fen: String,
    /// The whole line from `pos` (its first move leads to `child`).
    pub line: Vec<String>,
    pub winner_white: bool,
    /// The stored showcase the decision was read from.
    pub analysis: BlobRef,
    pub hex: String,
}

/// Why a position with a mate score against its mover is not a candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Skip {
    /// No stored showcase, or one that cannot be read.
    NoShowcase,
    /// The best line is not a mate against the mover.
    BestNotMated,
    /// The showcase came from a pass that searched only some moves.
    Restricted,
    /// No pass record says how the showcase was searched.
    NoPassRecord,
    /// The line's move is not its PV's first move, or the PV is empty.
    BadLine,
    /// The child the line leads to is not closed for the winner.
    ChildNotClosed,
}

impl Skip {
    pub fn word(self) -> &'static str {
        match self {
            Skip::NoShowcase => "no_showcase",
            Skip::BestNotMated => "best_not_mated",
            Skip::Restricted => "restricted",
            Skip::NoPassRecord => "no_pass_record",
            Skip::BadLine => "bad_line",
            Skip::ChildNotClosed => "child_not_closed",
        }
    }
}

fn blob_json(g: &dyn GraphRead, r: BlobRef) -> Option<Value> {
    if r.is_none() {
        return None;
    }
    g.blob(r).and_then(|b| serde_json::from_slice(&b).ok())
}

fn num(v: Option<&Value>) -> Option<f64> {
    match PyNum::of(v.unwrap_or(&Value::Null)) {
        Ok(Some(PyNum::Int(i))) => Some(i as f64),
        Ok(Some(PyNum::Float(f))) => Some(f),
        _ => None,
    }
}

/// `None` when the position is not one the rule looks at (closed, or no
/// mate score against its mover); otherwise the candidate or why not.
pub fn look(g: &dyn GraphRead, id: PosId, min_line_depth: u32, buf: &mut Vec<Edge>) -> Option<Result<Candidate, Skip>> {
    let c = g.core(id);
    if !c.is_open() {
        return None;
    }
    let e = i32::from(c.eval()?);
    if e.abs() <= MATE_FLOOR {
        return None;
    }
    let fen = g.fen(id)?;
    let stm_white = fen.split_whitespace().nth(1) == Some("w");
    if (e > 0) == stm_white {
        return None; // the mover is the one mating
    }
    Some(candidate(g, id, stm_white, min_line_depth, buf))
}

fn candidate(g: &dyn GraphRead, id: PosId, stm_white: bool, min_line_depth: u32, buf: &mut Vec<Edge>) -> Result<Candidate, Skip> {
    let ext = g.ext(id).unwrap_or_default();
    let Some(Value::Array(stored)) = blob_json(g, ext.analysis) else { return Err(Skip::NoShowcase) };
    let current = Stored::split(&stored).current;
    // EXP-2.1 on the stored lines.
    let mut best: Option<(f64, usize, PosId)> = None;
    for (i, ln) in current.iter().enumerate() {
        let Some(m) = ln.as_object() else { continue };
        let Some(uci) = m.get("move").and_then(Value::as_str) else { continue };
        let Ok(mv) = Move::parse(uci) else { continue };
        buf.clear();
        g.children(id, buf);
        let Some(child) = buf.iter().find(|e| e.mv == mv).map(|e| e.child) else { continue };
        if is_shallow(ln, min_line_depth) {
            continue;
        }
        let Some(ev) = num(m.get("eval_cp")) else { continue };
        let better = best.as_ref().is_none_or(|(b, _, _)| if stm_white { ev > *b } else { ev < *b });
        if better {
            best = Some((ev, i, child));
        }
    }
    let Some((_, index, child)) = best else { return Err(Skip::BestNotMated) };
    let line = &current[index];
    let Some(mate) = av2_prepare::line::mate(line) else { return Err(Skip::BestNotMated) };
    let winner_white = mate > 0.0;
    if winner_white == stm_white {
        return Err(Skip::BestNotMated);
    }
    match blob_json(g, ext.passes) {
        Some(Value::Array(passes)) => {
            let rec = passes.iter().filter_map(Value::as_object).find(|p| p.get("showcase").and_then(Value::as_bool) == Some(true));
            match rec.map(|p| p.get("restricted").and_then(Value::as_bool).unwrap_or(false)) {
                Some(true) => return Err(Skip::Restricted),
                Some(false) => {}
                None => return Err(Skip::NoPassRecord),
            }
        }
        _ => return Err(Skip::NoPassRecord),
    }
    let (Some(first), Some(pv)) = (av2_prepare::line::mv(line), av2_prepare::line::pv(line)) else { return Err(Skip::BadLine) };
    if pv.is_empty() || pv[0] != first {
        return Err(Skip::BadLine);
    }
    let want = if winner_white { Status::WhiteWin } else { Status::BlackWin };
    if g.core(child).status() != want {
        return Err(Skip::ChildNotClosed);
    }
    let child_fen = g.fen(child).ok_or(Skip::BadLine)?;
    Ok(Candidate { pos: id, child, child_fen, line: pv, winner_white, analysis: ext.analysis, hex: hex_of(g, id) })
}

/// The landing's checks of the line from the child: it verifies, then the
/// bounded proof (`prepare_mate_proofs`' arguments).  `None`: it does not
/// verify.
pub fn prove(c: &Candidate) -> Result<Option<Verdict>, String> {
    prove_within(c, PROOF_BUDGET_POSITIONS)
}

/// [`prove`] with another number of positions.
pub fn prove_within(c: &Candidate, budget: u64) -> Result<Option<Verdict>, String> {
    let rest: Vec<&str> = c.line[1..].iter().map(String::as_str).collect();
    if !verify_mate_pv(&c.child_fen, &rest, c.winner_white, &mut Steps::unlimited()).map_err(|e| e.to_string())? {
        return Ok(None);
    }
    let plies = rest.len() as u32 + 2;
    let p = prove_forced_mate(&c.child_fen, c.winner_white, plies, budget, &rest, true, &mut Steps::unlimited())
        .map_err(|e| e.to_string())?;
    Ok(Some(p.verdict))
}

/// One closure through the writer: false when the row changed meanwhile.
fn close(ctx: &Ctx, c: &Candidate) -> Result<bool, String> {
    let input = MaintInput::OwnMate {
        now: ctx.host.now_ms(),
        pos: c.pos,
        child: c.child,
        line: c.line.clone(),
        winner_white: c.winner_white,
        analysis: c.analysis,
    };
    match ctx.submit(input)? {
        MaintOutput::OwnMate(closed) => {
            ctx.metrics.written.inc(u64::from(closed));
            Ok(closed)
        }
        other => Err(format!("unexpected output {other:?}")),
    }
}

pub struct OwnMatePass {
    pub cfg: OwnMateConfig,
    running: AtomicBool,
}

impl OwnMatePass {
    pub fn new(cfg: OwnMateConfig) -> OwnMatePass {
        OwnMatePass { cfg, running: AtomicBool::new(false) }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    /// Closes the positions of a list; the counts.
    pub fn run_list(&self, ctx: &Ctx, cfg: &OwnMateConfig, rows: &[(Key, Vec<String>)]) -> Result<Value, String> {
        let mut counts: BTreeMap<&'static str, u64> = BTreeMap::new();
        let min = cfg.min_line_depth;
        'all: for (n, part) in rows.chunks(LIST_READ).enumerate() {
            if n > 0 && n % 100 == 0 {
                eprintln!("av2-server: own_mate_pass: {}/{} of the list, {counts:?}", n * LIST_READ, rows.len());
            }
            let mut found: Vec<Result<Candidate, &'static str>> = Vec::new();
            // A read may run again: it starts over.
            ctx.host.read(&mut |g| {
                let mut buf = Vec::new();
                let mut one = |(key, line): &(Key, Vec<String>)| {
                    let id = g.lookup(&key.fingerprint()).ok_or("unknown")?;
                    let c = look(g, id, min, &mut buf).ok_or("not_open")?.map_err(Skip::word)?;
                    if c.line == *line { Ok(c) } else { Err("another_line") }
                };
                found = part.iter().map(&mut one).collect();
            });
            for c in found {
                if ctx.stopping() {
                    return Err(format!("stopped, {counts:?}"));
                }
                let word = match c {
                    Err(why) => why,
                    Ok(_) if cfg.dry_run => "would_close",
                    Ok(_) if cfg.limit.is_some_and(|l| counts.get("closed").copied().unwrap_or(0) >= l) => break 'all,
                    Ok(c) => {
                        if close(ctx, &c)? {
                            "closed"
                        } else {
                            "changed_meanwhile"
                        }
                    }
                };
                *counts.entry(word).or_default() += 1;
            }
        }
        ctx.metrics.checked.inc(rows.len() as u64);
        Ok(json!({"dry_run": cfg.dry_run, "file": cfg.file, "listed": rows.len(), "lines": counts}))
    }

    /// One run with `cfg`: the counts (`report`) and, unless a dry run, the
    /// closures.
    pub fn run(&self, ctx: &Ctx, cfg: &OwnMateConfig) -> Result<Value, String> {
        let mut skips: BTreeMap<&'static str, u64> = BTreeMap::new();
        let mut counts: BTreeMap<&'static str, u64> = BTreeMap::new();
        let mut buf = Vec::new();
        let min = cfg.min_line_depth;
        let looked = super::scan(ctx.host, 0, u64::MAX, |g, id| look(g, id, min, &mut buf));
        let mut sample: Vec<Value> = Vec::new();
        let total = looked.len();
        eprintln!("av2-server: own_mate_pass: {total} open positions with a mate score against the mover");
        for (i, l) in looked.into_iter().enumerate() {
            if i > 0 && i % 5_000 == 0 {
                eprintln!("av2-server: own_mate_pass: {i}/{total} looked at, {counts:?}");
            }
            if ctx.stopping() {
                return Err(format!("stopped after {i} of {total}"));
            }
            let c = match l {
                Ok(c) => c,
                Err(s) => {
                    *skips.entry(s.word()).or_default() += 1;
                    continue;
                }
            };
            let verdict = prove(&c)?;
            let k = match verdict {
                None => "line_fails",
                Some(Verdict::NoMate) => "no_mate",
                Some(Verdict::Inconclusive) => "inconclusive",
                Some(Verdict::Proven) => "proven",
            };
            *counts.entry(k).or_default() += 1;
            let closes = matches!(verdict, Some(Verdict::Proven)) || (cfg.inconclusive && verdict == Some(Verdict::Inconclusive));
            if !closes {
                continue;
            }
            if sample.len() < 20 {
                sample.push(json!({"key": c.hex, "line": c.line.join(" "), "verdict": k}));
            }
            if cfg.dry_run {
                *counts.entry("would_close").or_default() += 1;
                continue;
            }
            if cfg.limit.is_some_and(|l| counts.get("closed").copied().unwrap_or(0) >= l) {
                break;
            }
            *counts.entry(if close(ctx, &c)? { "closed" } else { "changed_meanwhile" }).or_default() += 1;
        }
        ctx.metrics.checked.inc(total as u64);
        Ok(json!({
            "dry_run": cfg.dry_run,
            "inconclusive_closes": cfg.inconclusive,
            "looked_at": total,
            "skipped": skips,
            "lines": counts,
            "sample": sample,
        }))
    }
}

fn flag(query: &str, name: &str) -> bool {
    query.split('&').any(|kv| kv == format!("{name}=1") || kv == format!("{name}=true"))
}

fn value(query: &str, name: &str) -> Option<String> {
    query.split('&').find_map(|kv| kv.strip_prefix(&format!("{name}=")).map(str::to_string))
}

/// `POST /admin/own-mate-pass[?dry_run=1][&inconclusive=1][&limit=N]
/// [&file=NAME]`: start a run on its own thread (one at a time); its summary
/// goes to the log and the job's metrics.  `?status=1`: the last run's
/// summary.
pub fn admin(
    job: &Arc<OwnMatePass>,
    host: &Arc<dyn super::Host>,
    stop: &Arc<AtomicBool>,
    metrics: &Arc<JobMetrics>,
    query: &str,
) -> Result<Value, (u16, String)> {
    if flag(query, "status") {
        return Ok(last(metrics, job));
    }
    let mut cfg = job.cfg.clone();
    cfg.dry_run = flag(query, "dry_run") || flag(query, "dry");
    cfg.inconclusive = flag(query, "inconclusive");
    cfg.limit = value(query, "limit").and_then(|v| v.parse().ok());
    cfg.file = value(query, "file");
    let mut rows = Vec::new();
    if let Some(name) = &cfg.file {
        if name.is_empty() || name.contains(['/', '\\']) || name.starts_with('.') {
            return Err((400, "file must be a plain name inside the ladder-backfill directory".into()));
        }
        let path = cfg.dir.join(name);
        let text = std::fs::read_to_string(&path).map_err(|e| (404, format!("{}: {e}", path.display())))?;
        rows = parse_list(&text).map_err(|e| (400, e))?;
    }
    if job.running.swap(true, Ordering::SeqCst) {
        return Err((409, "an own-mate pass is running".into()));
    }
    let (j, host, stop, m) = (job.clone(), host.clone(), stop.clone(), metrics.clone());
    let started = cfg.clone();
    let spawned = std::thread::Builder::new().name("av2-maint-own-mate".into()).spawn(move || {
        m.running.store(true, Ordering::Relaxed);
        m.last_start_ms.store(host.now_ms().max(0) as u64, Ordering::Relaxed);
        let t = Instant::now();
        eprintln!("av2-server: maintenance own_mate_pass: started ({cfg:?})");
        let ctx = Ctx { host: &*host, stop: &stop, metrics: &m };
        let r = if cfg.file.is_some() { j.run_list(&ctx, &cfg, &rows) } else { j.run(&ctx, &cfg) };
        m.last_seconds_ms.store(t.elapsed().as_millis() as u64, Ordering::Relaxed);
        m.running.store(false, Ordering::Relaxed);
        m.runs.inc(1);
        match r {
            Ok(v) => {
                let s = v.to_string();
                eprintln!("av2-server: maintenance own_mate_pass: {s}");
                *m.last_summary.lock().unwrap() = s;
            }
            Err(e) => {
                eprintln!("av2-server: maintenance own_mate_pass failed: {e}");
                m.failures.inc(1);
                *m.last_summary.lock().unwrap() = format!("failed: {e}");
            }
        }
        j.running.store(false, Ordering::SeqCst);
    });
    if let Err(e) = spawned {
        job.running.store(false, Ordering::SeqCst);
        return Err((500, format!("could not start the run: {e}")));
    }
    Ok(
        json!({"started": true, "job": "own_mate_pass", "dry_run": started.dry_run, "inconclusive": started.inconclusive, "limit": started.limit, "file": started.file}),
    )
}

/// The run's last summary.
pub fn last(metrics: &JobMetrics, job: &OwnMatePass) -> Value {
    let s = metrics.last_summary.lock().unwrap().clone();
    json!({"running": job.is_running(), "last": serde_json::from_str::<Value>(&s).unwrap_or(Value::String(s))})
}
