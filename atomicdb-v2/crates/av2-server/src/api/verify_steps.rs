//! "Verify PV" one move at a time, with Black to move (Max, 29-Dec-2026).
//!
//! The button used to ask for every position of the line at once.  When the
//! line is Black's best reply, it now asks for the first position that is
//! missing, and for the next one when the result is in and the reply is still
//! Black's best: once another reply is better, the rest of the line decides
//! nothing.  On 402 lines verified as a whole before, that is 2.0 searches a
//! line instead of 5.1, and the eval at the top moves by more than 0.5 in
//! 0.7% of them.  With White to move it saves little and is wrong ten times
//! as often, so there, and for any other line, the button asks for the whole
//! line as before.
//!
//! What waits for a result lives in a file of its own next to the store
//! (`<dir>/steps.json`), not in the writer's log: a server without this
//! module ignores it.  Losing it costs the rest of some lines, never a search.
//!
//! One thread looks at them all ([`Steps::tick`]).

use super::line_sweep::Clock;
use crate::door::{DoorInput, DoorOutput};
use crate::pipeline::{PipelineInput, PipelineOutput};
use crate::site_door::SiteVerify;
use av2_landing::verify::{VerifyOutcome, line_of, prepare_walk, still_best};
use av2_model::{GraphRead, PosId, Status};
use av2_queue::Ms;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

/// Lines of one account at a time; past it the button asks for whole lines.
pub const MAX_LINES: usize = 1_000;
/// A line whose result has not come after this long is forgotten.
const TOO_LONG: Ms = 7 * 24 * 3_600_000;
/// The queue this module reads is a copy, a little behind: a request is not
/// taken for a withdrawn one before this.
const GRACE: Ms = 60_000;

/// One line on its way.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Line {
    pub account: String,
    /// The position of the click, and the moves to it (`""`: none known).
    pub pos: u64,
    pub route: String,
    /// The number the page gave the line, and its first move.
    pub line: usize,
    pub first: String,
    /// The position whose result it waits for, and the nodes it had.
    pub next: u64,
    pub nodes: u64,
    pub asked: Ms,
    /// The queue has shown the request there as the account's own.
    #[serde(default)]
    pub mine: bool,
}

/// What a look at one line says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Look {
    Wait,
    /// Ask for the next one of this line.
    On(usize),
    Over,
}

pub struct Steps {
    file: PathBuf,
    svc: Arc<super::Svc>,
    reader: av2_store::Reader,
    queue: super::SharedQueue,
    clock: Clock,
    lines: Mutex<Vec<Line>>,
}

fn hold<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn nodes_of(g: &dyn GraphRead, pos: u64) -> u64 {
    g.ext(PosId(pos)).map_or(0, |x| x.nodes_invested)
}

impl Steps {
    pub fn open(
        dir: &Path,
        svc: Arc<super::Svc>,
        reader: av2_store::Reader,
        queue: super::SharedQueue,
        clock: Clock,
    ) -> std::io::Result<Steps> {
        std::fs::create_dir_all(dir)?;
        let file = dir.join("steps.json");
        let lines = match std::fs::read(&file) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
                eprintln!("av2-server: verify steps {}: {e}: starts empty", file.display());
                Vec::new()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        Ok(Steps { file, svc, reader, queue, clock, lines: Mutex::new(lines) })
    }

    fn save(&self, lines: &[Line]) {
        let new = self.file.with_extension("new");
        let write = || -> std::io::Result<()> {
            let mut f = std::fs::File::create(&new)?;
            std::io::Write::write_all(&mut f, &serde_json::to_vec(lines)?)?;
            f.sync_all()?;
            std::fs::rename(&new, &self.file)
        };
        if let Err(e) = write() {
            eprintln!("av2-server: verify steps {}: {e}", self.file.display());
        }
    }

    pub fn of(&self, account: &str) -> Vec<Line> {
        hold(&self.lines).iter().filter(|l| l.account == account).cloned().collect()
    }

    /// Does a click on `line` of this position go one move at a time?  Then
    /// the number of the line, which a click without one leaves open.
    pub fn takes(&self, account: &str, pos: PosId, line: usize) -> Option<usize> {
        if account.is_empty() || hold(&self.lines).iter().filter(|l| l.account == account).count() >= MAX_LINES {
            return None;
        }
        let line = line.max(1);
        self.reader.read(|g| {
            let first = av2_landing::verify::first_of(g, pos, line)?;
            (g.core(pos).black_to_move() && still_best(g, pos, &first)).then_some(line)
        })
    }

    /// The click's answer: the line goes on when what it asked for is in.
    pub fn follow(&self, s: &SiteVerify, o: &VerifyOutcome) {
        let Some((next, nodes)) = o.next else { return };
        let new = Line {
            account: s.account.clone(),
            pos: s.pos.0,
            route: s.route.clone(),
            line: s.line,
            first: o.first.clone(),
            next: next.0,
            nodes,
            asked: s.now,
            mine: false,
        };
        let mut lines = hold(&self.lines);
        lines.retain(|l| (&l.account, l.pos, &l.first) != (&new.account, new.pos, &new.first));
        lines.push(new);
        self.save(&lines);
    }

    /// `live`, `asked`: a request waits at the next position, one of the
    /// account's own.
    fn look(&self, l: &Line, live: bool, asked: bool, now: Ms) -> Look {
        // Its owner took it back; it goes on for somebody else.
        if l.mine && live && !asked {
            return Look::Over;
        }
        let (open, result, line) = self.reader.read(|g| {
            let pos = PosId(l.pos);
            let open = g.core(pos).status() == Status::Unknown;
            let result = g.core(PosId(l.next)).status() != Status::Unknown || nodes_of(g, l.next) > l.nodes;
            (open, result, if open && result && still_best(g, pos, &l.first) { line_of(g, pos, &l.first, l.line) } else { None })
        });
        match (open, result, line) {
            (true, true, Some(line)) => Look::On(line),
            (true, false, _) if now - l.asked < GRACE || (now - l.asked < TOO_LONG && live) => Look::Wait,
            // Its result says stop, or its owner took the request back.
            _ => Look::Over,
        }
    }

    /// Does a request wait at the next position, and one of the account's?
    fn waits(&self, l: &Line) -> (bool, bool) {
        let q = self.queue.read().unwrap_or_else(|e| e.into_inner());
        let live = q.state.live_tasks_of(l.next);
        (!live.is_empty(), live.iter().any(|t| t.asked_by(&l.account)))
    }

    /// Asks for the next position of a line; `Ok(None)`: the queue is full.
    fn ask(&self, l: &Line, line: usize, now: Ms) -> Result<Option<VerifyOutcome>, String> {
        let pos = PosId(l.pos);
        let prepared = self.reader.read(|g| prepare_walk(g, pos, line)).map_err(|e| e.to_string())?;
        let site =
            SiteVerify { now, account: l.account.clone(), pos, route: l.route.clone(), line, one: true, prepared: Box::new(prepared) };
        match self.svc.submit_wait(PipelineInput::Api(Box::new(DoorInput::SiteVerify(Box::new(site)))))?.output {
            PipelineOutput::Api(o) => match *o {
                DoorOutput::SiteVerify(v) => Ok(v),
                other => Err(format!("unexpected writer output {other:?}")),
            },
            other => Err(format!("unexpected writer output {other:?}")),
        }
    }

    /// A look at every line.
    pub fn tick(&self) {
        let now = (self.clock)();
        let all = hold(&self.lines).clone();
        let mut changed = false;
        for l in &all {
            let (live, asked) = self.waits(l);
            let after = match self.look(l, live, asked, now) {
                Look::Wait if asked && !l.mine => Some(Line { mine: true, ..l.clone() }),
                Look::Wait => continue,
                Look::Over => None,
                Look::On(line) => match self.ask(l, line, now) {
                    // Later, when there is room.
                    Ok(None) => continue,
                    Err(e) => {
                        eprintln!("av2-server: verify steps: {e}");
                        continue;
                    }
                    Ok(Some(o)) => o.next.map(|(next, nodes)| Line { line, next: next.0, nodes, asked: now, mine: false, ..l.clone() }),
                },
            };
            let mut lines = hold(&self.lines);
            // A new click on the same line may have come in between.
            if let Some(at) = lines.iter().position(|x| x == l) {
                match after {
                    Some(new) => lines[at] = new,
                    None => {
                        lines.remove(at);
                    }
                }
                changed = true;
            }
        }
        if changed {
            self.save(&hold(&self.lines));
        }
    }
}

/// The thread: a look every `every`, for as long as the process lives.
pub fn spawn(steps: Arc<Steps>, every: std::time::Duration) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new().name("av2-verify-steps".into()).spawn(move || {
        loop {
            std::thread::sleep(every);
            steps.tick();
        }
    })
}
