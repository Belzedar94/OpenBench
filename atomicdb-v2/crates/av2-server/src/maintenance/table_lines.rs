//! The lines of stored searches that end in the tables (celierra's list of
//! switched-off rules and Max's count of the shown wins, 30-Dec-2026).
//!
//! A search says "won" with a line into an ending that the server's tables
//! know, and its landing closed nothing: the tables were not here yet, or the
//! line had no fifty-move margin at its very end, where it is now looked at
//! where it enters the tables (`AV2_TB_LINE_ENTRY`).  This pass gives the
//! stored lines to the landing's own check (TB-3.1, `prepare_tb_line`, as the
//! service runs it), and what stands closes as it would in a landing
//! (`apply_prepared_line`).  No position is searched again.
//!
//! By hand: `POST /admin/table-lines?file=NAME[&dry_run=1][&limit=N]
//! [&pause_ms=N]`, a list in the ladder-backfill directory, `KEY SHOWCASE` on
//! each line.  Who sent a stored search is not in the tree, so the list must
//! hold only searches of trusted accounts: their lines are taken as theirs.
//! SHOWCASE is the number of the stored showcase that was looked at (its
//! [`BlobRef`], as `av2-tb-lines` prints it); a position with another one by
//! now is left alone, whoever sent it.

use super::{Ctx, JobMetrics, MaintInput, MaintOutput};
use av2_chess::mate::Steps;
use av2_landing::showcase::Stored;
use av2_model::key::Key;
use av2_model::{BlobRef, Edge, GraphRead, Move, PosId};
use av2_prepare::mate::PreparedLine;
use av2_prepare::tb::ServerTables;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Positions of one read, and of one write.
const READ: usize = 128;
const BATCH: usize = 4;
/// The pause after a write unless `pause_ms` says another.
const PAUSE_MS: u64 = 50;

/// A position whose stored lines close children of it.
#[derive(Clone, Debug)]
pub struct Row {
    pub pos: PosId,
    /// The stored showcase the lines were read from.
    pub analysis: BlobRef,
    pub lines: Vec<(PosId, PreparedLine)>,
}

pub struct TableLines {
    tables: Arc<ServerTables>,
    dir: PathBuf,
    running: AtomicBool,
}

/// The list: a key and the showcase that was looked at, one a line.
pub fn parse_list(text: &str) -> Result<Vec<(Key, BlobRef)>, String> {
    let row = |(i, l): (usize, &str)| {
        let (key, showcase) = l.split_once(' ').ok_or(format!("line {}: no showcase", i + 1))?;
        let key = Key::from_hex(key).map_err(|_| format!("line {}: not a key", i + 1))?;
        Ok((key, BlobRef(showcase.trim().parse().map_err(|_| format!("line {}: the showcase is a number", i + 1))?)))
    };
    text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()).map(row).collect()
}

/// What a read finds of one position.
struct Found {
    pos: PosId,
    analysis: BlobRef,
    fen: String,
    lines: Vec<Value>,
    edges: Vec<Edge>,
}

fn find(g: &dyn GraphRead, (key, showcase): &(Key, BlobRef)) -> Result<Found, &'static str> {
    let pos = g.lookup(&key.fingerprint()).ok_or("unknown")?;
    if !g.core(pos).is_open() {
        return Err("not_open");
    }
    let analysis = g.ext(pos).unwrap_or_default().analysis;
    if analysis.is_none() {
        return Err("no_lines");
    }
    if analysis != *showcase {
        return Err("another_search");
    }
    let stored = g.blob(analysis).and_then(|b| serde_json::from_slice::<Vec<Value>>(&b).ok());
    let lines = Stored::split(&stored.ok_or("no_lines")?).current;
    let mut edges = Vec::new();
    g.children(pos, &mut edges);
    Ok(Found { pos, analysis, fen: g.fen(pos).ok_or("unknown")?, lines, edges })
}

impl TableLines {
    pub fn new(tables: Arc<ServerTables>, dir: PathBuf) -> TableLines {
        TableLines { tables, dir, running: AtomicBool::new(false) }
    }

    /// The lines that stand, each with the child it closes.
    fn prepare(&self, f: Found) -> Option<Row> {
        let legal = av2_chess::legal_moves(&f.fen).ok()?;
        let mut lines = Vec::new();
        for ln in &f.lines {
            let Some(mv) = av2_prepare::line::mv(ln).and_then(|m| Move::parse(m).ok()) else { continue };
            let Some(child) = f.edges.iter().find(|e| e.mv == mv).map(|e| e.child) else { continue };
            let found = self.tables.prepare_tb_line(&f.fen, ln, &legal, &mut Steps::unlimited(), &mut Vec::new());
            if let Some((winner_white, pv_rest, slack)) = found {
                lines.push((child, PreparedLine::TbLine { winner_white, pv_rest, slack }));
            }
        }
        (!lines.is_empty()).then_some(Row { pos: f.pos, analysis: f.analysis, lines })
    }

    /// The counts: `closed` positions, and `only_a_move` where a move closed
    /// and the position did not.
    pub fn run(&self, ctx: &Ctx, rows: &[(Key, BlobRef)], dry_run: bool, limit: Option<u64>, pause: Duration) -> Result<Value, String> {
        let mut counts: BTreeMap<&'static str, u64> = BTreeMap::new();
        'all: for (n, part) in rows.chunks(READ).enumerate() {
            if n > 0 && n % 100 == 0 {
                eprintln!("av2-server: table_lines: {}/{} of the list, {counts:?}", n * READ, rows.len());
            }
            // The read may run again: it starts from nothing each time.
            let mut found = Vec::new();
            ctx.host.read(&mut |g| found = part.iter().map(|k| find(g, k)).collect());
            let mut stand = Vec::new();
            for f in found {
                match f.map(|f| self.prepare(f)) {
                    Err(why) => *counts.entry(why).or_default() += 1,
                    Ok(None) => *counts.entry("no_line_stands").or_default() += 1,
                    Ok(Some(_)) if dry_run => *counts.entry("would_apply").or_default() += 1,
                    Ok(Some(r)) => stand.push(r),
                }
            }
            for w in stand.chunks(BATCH) {
                if ctx.stopping() {
                    return Err(format!("stopped, {counts:?}"));
                }
                if limit.is_some_and(|l| counts.get("closed").copied().unwrap_or(0) >= l) {
                    break 'all;
                }
                match ctx.submit(MaintInput::TableLines { now: ctx.host.now_ms(), rows: w.to_vec() })? {
                    MaintOutput::TableLines { closed, only_a_move } => {
                        *counts.entry("closed").or_default() += closed;
                        *counts.entry("only_a_move").or_default() += only_a_move;
                        *counts.entry("changed_meanwhile").or_default() += w.len() as u64 - closed - only_a_move;
                        ctx.metrics.written.inc(closed);
                    }
                    other => return Err(format!("unexpected output {other:?}")),
                }
                std::thread::sleep(pause);
            }
        }
        ctx.metrics.checked.inc(rows.len() as u64);
        Ok(json!({"dry_run": dry_run, "entry_rule": self.tables.tb_line_entry, "listed": rows.len(), "positions": counts}))
    }
}

/// `POST /admin/table-lines` (module doc); `?status=1`: the last run.
pub fn admin(
    job: &Arc<TableLines>,
    host: &Arc<dyn super::Host>,
    stop: &Arc<AtomicBool>,
    metrics: &Arc<JobMetrics>,
    query: &str,
) -> Result<Value, (u16, String)> {
    let value = |k: &str| query.split('&').filter_map(|q| q.split_once('=')).find(|q| q.0 == k).map(|q| q.1);
    if value("status") == Some("1") {
        let last = metrics.last_summary.lock().unwrap().clone();
        return Ok(json!({"running": job.running.load(Ordering::Relaxed), "last": last}));
    }
    let number = |k: &str| value(k).map(str::parse::<u64>).transpose().map_err(|_| (400, format!("{k}: a number")));
    let (limit, pause) = (number("limit")?, number("pause_ms")?.unwrap_or(PAUSE_MS).min(60_000));
    let name = value("file").filter(|n| !n.is_empty() && !n.contains(['/', '\\']) && !n.starts_with('.'));
    let path = job.dir.join(name.ok_or((400, "file=NAME, a plain name inside the ladder-backfill directory".to_string()))?);
    let text = std::fs::read_to_string(&path).map_err(|e| (404, format!("{}: {e}", path.display())))?;
    let rows = parse_list(&text).map_err(|e| (400, e))?;
    if job.running.swap(true, Ordering::SeqCst) {
        return Err((409, "a run is going on".into()));
    }
    let (dry_run, listed) = (value("dry_run") == Some("1"), rows.len());
    let (j, host, stop, m) = (job.clone(), host.clone(), stop.clone(), metrics.clone());
    let spawned = std::thread::Builder::new().name("av2-maint-tb-lines".into()).spawn(move || {
        m.running.store(true, Ordering::Relaxed);
        m.last_start_ms.store(host.now_ms().max(0) as u64, Ordering::Relaxed);
        let t = Instant::now();
        let r = j.run(&Ctx { host: &*host, stop: &stop, metrics: &m }, &rows, dry_run, limit, Duration::from_millis(pause));
        m.last_seconds_ms.store(t.elapsed().as_millis() as u64, Ordering::Relaxed);
        m.running.store(false, Ordering::Relaxed);
        m.runs.inc(1);
        let s = r.map(|v| v.to_string()).unwrap_or_else(|e| {
            m.failures.inc(1);
            format!("failed: {e}")
        });
        eprintln!("av2-server: maintenance table_lines: {s}");
        *m.last_summary.lock().unwrap() = s;
        j.running.store(false, Ordering::SeqCst);
    });
    if let Err(e) = spawned {
        job.running.store(false, Ordering::SeqCst);
        return Err((500, format!("could not start the run: {e}")));
    }
    Ok(json!({"started": true, "dry_run": dry_run, "listed": listed}))
}
