//! The mates that the quick looks saw (`crate::api::looks`) close their
//! positions (jean_heibig, 29-Dec-2026: a mate is a mate, however short the
//! search was).
//!
//! `looks/mates.txt` has one line for each: the position's id and the moves to
//! the end of the game.  This thread follows that file.  A position closes
//! only when the same bounded AND/OR proof that a landing runs proves the
//! mate for every defence; what it cannot prove stays open and waits for a
//! search.  Nothing else is written: no position for each move of the line
//! (`av2_closure::mate::close_by_proven_line`).
//!
//! About 19 million positions wait like this, so it goes slowly on purpose:
//! `AV2_LOOK_MATES=N` closes at most N a second, and 0 (the default) is off.
//! `looks/mates.at` says how far it came, in bytes of the file.

use super::{Ctx, MaintInput, MaintOutput};
use av2_chess::mate::{PROOF_BUDGET_POSITIONS, Steps, Verdict, prove_forced_mate, verify_mate_pv};
use av2_model::PosId;
use av2_prepare::mate::ONLINE_MATE_PROOF_STEPS;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Read from the file at once, and the positions of one write.
const READ: u64 = 64 * 1024;
const BATCH: usize = 8;

/// A position with a proven mate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proven {
    pub pos: PosId,
    pub line: Vec<String>,
    pub winner_white: bool,
    /// The longest run without a capture or a pawn move in the proof.
    pub worst_run: Option<u32>,
}

/// What one step did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Step {
    pub lines: u64,
    pub closed: u64,
    /// Closed before, or not a position of this tree.
    pub not_open: u64,
    pub not_proven: u64,
}

pub struct LookMates {
    dir: PathBuf,
    at: u64,
}

/// The proof of one line, as a landing runs it.
fn prove(pos: PosId, fen: &str, line: Vec<String>) -> Option<Proven> {
    let refs: Vec<&str> = line.iter().map(String::as_str).collect();
    // The last move is the winner's.
    let winner_white = (fen.split_whitespace().nth(1) == Some("w")) == (refs.len() % 2 == 1);
    let mut steps = Steps::new(ONLINE_MATE_PROOF_STEPS);
    if !verify_mate_pv(fen, &refs, winner_white, &mut steps).ok()? {
        return None;
    }
    let p = prove_forced_mate(fen, winner_white, refs.len() as u32 + 2, PROOF_BUDGET_POSITIONS, &refs, true, &mut steps).ok()?;
    (p.verdict == Verdict::Proven).then_some(Proven { pos, line, winner_white, worst_run: p.worst_run })
}

impl LookMates {
    pub fn open(dir: &Path) -> std::io::Result<LookMates> {
        let at = match std::fs::read_to_string(dir.join("mates.at")) {
            Ok(s) => s.trim().parse().map_err(std::io::Error::other)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            Err(e) => return Err(e),
        };
        Ok(LookMates { dir: dir.to_path_buf(), at })
    }

    /// The next whole lines of the file and where they end.
    fn read(&self) -> std::io::Result<(Vec<(PosId, Vec<String>)>, u64)> {
        let mut f = match std::fs::File::open(self.dir.join("mates.txt")) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), self.at)),
            f => f?,
        };
        f.seek(SeekFrom::Start(self.at))?;
        let mut raw = Vec::new();
        f.take(READ).read_to_end(&mut raw)?;
        let whole = raw.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        let one = |l: &str| {
            let (id, line) = l.split_once(' ')?;
            Some((PosId(id.parse().ok()?), line.split_whitespace().map(str::to_string).collect()))
        };
        let lines = String::from_utf8_lossy(&raw[..whole]).lines().filter_map(one).collect();
        Ok((lines, self.at + whole as u64))
    }

    /// The next part of the file; `None` when there is nothing new.
    pub fn step(&mut self, ctx: &Ctx, pause: Duration) -> Result<Option<Step>, String> {
        let (lines, end) = self.read().map_err(|e| format!("mates.txt: {e}"))?;
        if end == self.at {
            return Ok(None);
        }
        let mut done = Step { lines: lines.len() as u64, ..Step::default() };
        // The read may run again: it starts from nothing each time.
        let mut fens: Vec<Option<String>> = Vec::new();
        ctx.host.read(&mut |g| {
            fens.clear();
            fens.extend(lines.iter().map(|(id, _)| (id.0 < g.len() && g.core(*id).is_open()).then(|| g.fen(*id)).flatten()));
        });
        let mut rows: Vec<Proven> = Vec::new();
        let last = lines.len();
        for (i, ((pos, line), fen)) in lines.into_iter().zip(fens).enumerate() {
            match fen.map(|fen| prove(pos, &fen, line)) {
                None => done.not_open += 1,
                Some(None) => done.not_proven += 1,
                Some(Some(p)) => rows.push(p),
            }
            if rows.len() == BATCH || (i + 1 == last && !rows.is_empty()) {
                if ctx.stopping() {
                    return Err("stopped".into());
                }
                match ctx.submit(MaintInput::LookMates { now: ctx.host.now_ms(), rows: std::mem::take(&mut rows) })? {
                    MaintOutput::LookMates(k) => done.closed += k,
                    other => return Err(format!("unexpected output {other:?}")),
                }
                std::thread::sleep(pause);
            }
        }
        let tmp = self.dir.join("mates.at.tmp");
        std::fs::write(&tmp, format!("{end}\n"))
            .and_then(|()| std::fs::rename(&tmp, self.dir.join("mates.at")))
            .map_err(|e| format!("mates.at: {e}"))?;
        self.at = end;
        ctx.metrics.checked.inc(done.lines);
        ctx.metrics.written.inc(done.closed);
        Ok(Some(done))
    }
}

/// Follows the file, `a_second` positions a second at most.
pub fn spawn(
    mut job: LookMates,
    host: std::sync::Arc<dyn super::Host>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    metrics: std::sync::Arc<super::JobMetrics>,
    a_second: u64,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    let pause = Duration::from_millis(BATCH as u64 * 1_000 / a_second.max(1));
    std::thread::Builder::new().name("av2-look-mates".into()).spawn(move || {
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            let wait = match job.step(&Ctx { host: &*host, stop: &stop, metrics: &metrics }, pause) {
                Ok(Some(_)) => continue,
                Ok(None) => 5,
                Err(e) => {
                    metrics.failures.inc(1);
                    eprintln!("av2-server: look mates: {e}");
                    60
                }
            };
            if !host.sleep(Duration::from_secs(wait), &stop) {
                return;
            }
        }
    })
}
