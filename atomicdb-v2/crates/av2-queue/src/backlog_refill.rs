//! Refilling the community backlogs on a schedule: what v1's
//! `atomicdb_backlog` command did by hand with the loaders of
//! [`crate::backlog_load`], as one run a maintenance job repeats.
//!
//! v1 ran the loaders as one-off commands (`tier-clear-wins`,
//! `load-clear-wins`, `scan-shallow --state-file`, `load-deep-wins
//! --state-file`), so once a list was adopted to the end nobody refilled it.
//! A run here does, in this order and with the same rules:
//!
//! 1. **tier the clear wins** (`tier-clear-wins`): every OPEN and HELD
//!    clear-wins row, by id, in chunks of [`LOAD_CHUNK`]; held rows that
//!    climbed to the floor are opened, open rows under it are held, held rows
//!    that no longer qualify are dropped (`done`).  A whole pass every run: it
//!    is a read of the queue copy plus one position read per row.
//! 2. **load the sweep's list** (`load-clear-wins`): the +16 sweep's plan
//!    held in the queue (`ArmState::plan`), once per `build_id`; a new key
//!    under the floor starts held.  Idempotent: what is already listed stays.
//! 3. **the shallow scan** (`scan-shallow`): down the completed searches, a
//!    window of [`SCAN_BATCH`] task ids per step; each step's finds are loaded
//!    at once, as v1's steps did.
//! 4. **the deep scan** (`load-deep-wins` without `--tree`): the same walk;
//!    the finds are kept and loaded when the lap reaches its floor, ordered by
//!    [`order_deep_wins`] (highest value first), as v1 loaded at the end.
//! 5. **the held list** (v2 only, [`crate::held`]): the walk down White's
//!    best moves, once per `held_every` (a day), and the changes it makes to
//!    the list.  It starts over if the run is stopped before its end.
//! 6. **the main lines** (v2 only, [`crate::main_lines`]; off by default): the
//!    same with the lines where both sides play well, once per `main_every`.
//!
//! # Laps (the scans' cursors)
//!
//! v1's scan was a single walk from the newest task id down to 0, its cursor
//! in a state file, and a finished file "starts nothing".  Here a scan goes
//! in laps: the first lap walks from the newest task down to 0; each later
//! lap walks from the newest task down to where the previous lap started
//! (`stop_below`, v1's own parameter), so every completed search is read
//! once, the new ones on the next run.  The cursors are the caller's
//! ([`RefillState`], a small file next to the store), not writer state, as
//! the loaders' module says.
//!
//! # Bounds
//!
//! Reads go through [`RefillIo::read`] (the store's reader, a short read per
//! chunk or step) over a private copy of the queue taken once per run.
//! Writes are queue inputs of at most one chunk each.  A run stops at about
//! `max_writes` rows written (tier moves plus rows added) and after
//! `scan_steps` steps per scan; the next run goes on from there.  The held
//! list has `max_writes` of its own: a walk that could not write all it found
//! is made again on the next run, and it reads 7.5M positions.  Before
//! every input the run asks [`RefillIo::hold`] (stopping, a quiet window)
//! and stops without moving the cursor past what it did not write.

use crate::backlog::{CLEAR_WINS, DEEP_WINS, HELD_REPLIES, MAIN_LINES, SHALLOW};
use crate::backlog_load::*;
use crate::env::QueueEnv;
use crate::held::{HELD_BATCH, HELD_MAX_POSITIONS, HeldRow, HeldStep, HeldWalk, LAST, Rank, held_step};
use crate::history_walk::HistoryRow;
use crate::main_lines::{MAIN_ROWS, MainCounts, TOTAL_CP, main_step};
use crate::{Input, Ms, Output, QueueState};
use av2_model::GraphRead;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

/// What a run reads and writes through.  The service implements it over the
/// store's reader, the published queue copy, the projection's task history
/// and the writer; tests over the queue harness.
pub trait RefillIo {
    /// A private copy of the queue as last committed.
    fn queue(&mut self) -> Result<QueueState, String>;
    /// `f` over the committed graph.  `f` may run more than once (a seqlock
    /// retry) and must be short: one chunk or one step.
    fn read(&mut self, f: &mut dyn FnMut(&dyn QueueEnv));
    /// The same over the graph itself; not called where there is none (the
    /// `held` walk is then skipped).
    fn graph(&mut self, _f: &mut dyn FnMut(&dyn GraphRead)) {}
    /// The graph with the evals the pages show (the main lines are theirs).
    fn shown(&mut self, f: &mut dyn FnMut(&dyn GraphRead)) {
        self.graph(f)
    }
    /// Positions a short search has solved elsewhere: the `held` list offers
    /// them before the rest, so the quick mates come first (Max, 28-Dec-2026).
    fn quick(&mut self) -> HashSet<u64> {
        HashSet::new()
    }
    /// Replies nobody searched that are the only open one of their position,
    /// wherever that is: the `held` list offers them after its own (Max,
    /// 29-Dec-2026).  Each with its place, which must stay the same from one
    /// walk to the next.
    fn last(&mut self) -> Vec<(u32, u64)> {
        Vec::new()
    }
    /// COMPLETED task rows with `floor <= id < cursor` the queue may have
    /// folded out of memory (the projection).
    fn history(&mut self, floor: u64, cursor: u64) -> Result<Vec<HistoryRow>, String>;
    /// One queue input through the writer.
    fn submit(&mut self, input: Input) -> Result<Output, String>;
    fn now(&self) -> Ms;
    /// `Some(reason)`: send no more inputs now (stopping, quiet window).
    fn hold(&self) -> Option<String> {
        None
    }
    /// The state after a scan step, for the caller to save when it likes
    /// (a run cut short resumes there).
    fn checkpoint(&mut self, _state: &RefillState) {}
}

fn read_env<R>(io: &mut dyn RefillIo, mut f: impl FnMut(&dyn QueueEnv) -> R) -> R {
    let mut out = None;
    io.read(&mut |env| out = Some(f(env)));
    out.expect("RefillIo::read calls its closure")
}

#[derive(Clone, Debug, PartialEq)]
pub struct RefillConfig {
    /// Rows written per run, about (tier moves plus rows added; a chunk in
    /// flight finishes).
    pub max_writes: usize,
    /// Steps per scan per run.
    pub scan_steps: usize,
    /// Task ids per scan step (v1 `--batch`).
    pub batch: u64,
    /// Rows per input and per tier read (v1 `chunk=2_000`).
    pub chunk: usize,
    pub tier: bool,
    pub clear_wins_plan: bool,
    pub shallow: bool,
    pub deep: bool,
    /// v1 `load-deep-wins --below-mate`.
    pub below_mate: bool,
    /// Milliseconds between two walks of the `held` list; 0 = off.
    pub held_every: Ms,
    /// The same of the main lines.
    pub main_every: Ms,
    /// What both sides together may give away on them, in centipawns.
    pub main_total: i64,
    /// The most rows of their list.
    pub main_rows: usize,
    /// Where both walks start; `None` = the start position.
    pub held_root: Option<u64>,
    /// Read only: count what would be written, send nothing (v1 `--dry-run`).
    /// The caller runs it on a copy of the state and drops it.
    pub dry_run: bool,
}

impl Default for RefillConfig {
    fn default() -> RefillConfig {
        RefillConfig {
            max_writes: 50_000,
            scan_steps: 5_000,
            batch: SCAN_BATCH,
            chunk: LOAD_CHUNK,
            tier: true,
            clear_wins_plan: true,
            shallow: true,
            deep: true,
            below_mate: false,
            held_every: 86_400_000,
            main_every: 0,
            main_total: TOTAL_CP,
            main_rows: MAIN_ROWS,
            held_root: None,
            dry_run: false,
        }
    }
}

/// One scan's laps down the completed searches.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lap {
    /// Task ids below this were read by a finished lap (0: none yet).
    #[serde(default)]
    pub done_below: u64,
    /// The lap in progress: its first id above the window (`1 + max task
    /// id` when it began); `None` between laps.
    #[serde(default)]
    pub top: Option<u64>,
    /// Where the lap in progress stands: the next step reads below it.
    #[serde(default)]
    pub cursor: u64,
    #[serde(default)]
    pub laps: u64,
}

impl Lap {
    /// Begin a lap if there are searches above the last one.
    fn begin(&mut self, start: u64) {
        if self.top.is_none() && start > self.done_below {
            self.top = Some(start);
            self.cursor = start;
        }
    }

    fn floor(&self, batch: u64) -> u64 {
        self.done_below.max(self.cursor.saturating_sub(batch))
    }

    /// The step ended at `next`: finish the lap when it reached its floor.
    /// True when it did.
    fn advance(&mut self, next: u64) -> bool {
        self.cursor = next;
        match self.top {
            Some(top) if next <= self.done_below => {
                self.done_below = top;
                self.top = None;
                self.cursor = 0;
                self.laps += 1;
                true
            }
            _ => false,
        }
    }
}

/// What the runs keep between them (the caller's file).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RefillState {
    #[serde(default)]
    pub shallow: Lap,
    #[serde(default)]
    pub deep: Lap,
    /// The deep lap's finds so far: position -> (value, priority), later
    /// finds winning (v1's `PATH.found.jsonl`).
    #[serde(default)]
    pub deep_found: BTreeMap<u64, (i32, f64)>,
    /// A finished deep lap's list, in load order, not loaded yet (a run
    /// stopped by its cap or a hold).
    #[serde(default)]
    pub deep_pending: Vec<u64>,
    /// The sweep list last loaded to the end (`build_id`).
    #[serde(default)]
    pub clear_wins_plan: Option<String>,
    /// How far into the current sweep list a cut-short load got.
    #[serde(default)]
    pub clear_wins_at: usize,
    /// When the last finished walk of the `held` list began.
    #[serde(default)]
    pub held_at: Ms,
    /// The same of the main lines.
    #[serde(default)]
    pub main_at: Ms,
    #[serde(default)]
    pub runs: u64,
}

/// One run's counts (the log line and the metrics).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct RefillReport {
    pub dry_run: bool,
    /// Clear-wins rows read by the tier pass, and the moves made.
    pub tier_read: usize,
    pub tier_held: usize,
    pub tier_opened: usize,
    pub tier_dropped: usize,
    /// The sweep list: keys read, rows added, keys left out.
    pub plan_read: usize,
    pub plan_added: usize,
    pub plan_left_out: usize,
    pub shallow_steps: usize,
    pub shallow_read: usize,
    pub shallow_added: usize,
    pub shallow_cursor: u64,
    pub shallow_laps: u64,
    pub deep_steps: usize,
    pub deep_read: usize,
    pub deep_found: usize,
    pub deep_added: usize,
    pub deep_pending: usize,
    pub deep_cursor: u64,
    pub deep_laps: u64,
    /// The `held` list: positions walked, held positions, the searches that
    /// free them, rows opened or moved, rows dropped.
    pub held_walked: usize,
    pub held_positions: usize,
    pub held_listed: usize,
    /// How many of the listed are the last open reply of a position elsewhere.
    pub held_last: usize,
    pub held_written: usize,
    pub held_gone: usize,
    /// The main lines: positions walked; those whose own search is the old
    /// net's; of these, those with replies that are not in the tree; the moves
    /// found and, best first, those listed; rows opened or moved, rows dropped.
    pub main_walked: usize,
    pub main_old: usize,
    pub main_absent: usize,
    pub main_found: usize,
    pub main_listed: usize,
    pub main_written: usize,
    pub main_gone: usize,
    /// Rows written (or that would be).
    pub written: usize,
    /// Why the run stopped early (`cap`, a hold), if it did.
    pub stopped: Option<String>,
}

struct Run<'a> {
    cfg: &'a RefillConfig,
    io: &'a mut dyn RefillIo,
    rep: RefillReport,
    now: Ms,
    /// What was written before the list that is being made now.
    before: usize,
}

enum Gate {
    Go,
    Stop,
}

impl Run<'_> {
    /// May the run send another input?  Sets `stopped` when not.
    fn gate(&mut self) -> Gate {
        if self.rep.stopped.is_some() {
            return Gate::Stop;
        }
        if self.rep.written - self.before >= self.cfg.max_writes {
            self.rep.stopped = Some("cap".into());
            return Gate::Stop;
        }
        if !self.cfg.dry_run
            && let Some(why) = self.io.hold()
        {
            self.rep.stopped = Some(why);
            return Gate::Stop;
        }
        Gate::Go
    }

    /// `load_keys(backlog, positions)`; rows added.
    fn load(&mut self, backlog: &str, positions: Vec<u64>) -> Result<usize, String> {
        if self.cfg.dry_run {
            return Ok(positions.len());
        }
        match self.io.submit(Input::BacklogLoad { now: self.now, backlog: backlog.into(), positions })? {
            Output::Loaded { added, .. } => Ok(added),
            o => Err(format!("{backlog}: unexpected output {o:?}")),
        }
    }

    fn tier(&mut self, q: &QueueState) -> Result<(), String> {
        let mut after = 0;
        loop {
            if let Gate::Stop = self.gate() {
                return Ok(());
            }
            let chunk = self.cfg.chunk;
            let c = read_env(self.io, |env| tier_chunk(q, env, after, chunk));
            let Some(last) = c.last else { return Ok(()) };
            after = last;
            self.rep.tier_read += c.read;
            if c.moves.is_empty() {
                continue;
            }
            let (held, opened, dropped) = if self.cfg.dry_run {
                let n = |from: crate::ItemState, to: crate::ItemState| c.moves.iter().filter(|m| m.from == from && m.to == to).count();
                use crate::ItemState::*;
                (n(Open, Held), n(Held, Open), n(Held, Dropped))
            } else {
                match self.io.submit(Input::BacklogTier { now: self.now, moves: c.moves })? {
                    Output::Tiered { held, opened, dropped } => (held, opened, dropped),
                    o => return Err(format!("tier: unexpected output {o:?}")),
                }
            };
            self.rep.tier_held += held;
            self.rep.tier_opened += opened;
            self.rep.tier_dropped += dropped;
            self.rep.written += held + opened + dropped;
        }
    }

    fn plan(&mut self, q: &QueueState, state: &mut RefillState) -> Result<(), String> {
        let Some(plan) = q.arm_state().plan.as_ref().map(|p| p.0.clone()) else { return Ok(()) };
        if state.clear_wins_plan.as_deref() == Some(plan.build_id.as_str()) {
            return Ok(());
        }
        // A cut-short load of another list starts this one from its head.
        let mut at = state.clear_wins_at.min(plan.keys.len());
        while at < plan.keys.len() {
            if let Gate::Stop = self.gate() {
                state.clear_wins_at = at;
                return Ok(());
            }
            let part = &plan.keys[at..(at + self.cfg.chunk.max(1)).min(plan.keys.len())];
            let read = read_env(self.io, |env| read_clear_wins(env, part));
            self.rep.plan_read += part.len();
            self.rep.plan_left_out += read.left_out;
            let fresh: Vec<ClearWinRow> = read.rows.into_iter().filter(|r| !q.backlog_has(CLEAR_WINS, r.pos)).collect();
            if !fresh.is_empty() {
                let added = if self.cfg.dry_run {
                    fresh.len()
                } else {
                    match self.io.submit(Input::BacklogLoadClearWins { now: self.now, rows: fresh })? {
                        Output::Loaded { added, .. } => added,
                        o => return Err(format!("load-clear-wins: unexpected output {o:?}")),
                    }
                };
                self.rep.plan_added += added;
                self.rep.written += added;
            }
            at += part.len();
        }
        state.clear_wins_plan = Some(plan.build_id.clone());
        state.clear_wins_at = 0;
        Ok(())
    }

    fn shallow(&mut self, q: &QueueState, state: &mut RefillState) -> Result<(), String> {
        state.shallow.begin(scan_start(q));
        let mut steps = 0;
        while let Some(_top) = state.shallow.top {
            if steps >= self.cfg.scan_steps {
                break;
            }
            if let Gate::Stop = self.gate() {
                break;
            }
            let (cursor, stop_below, batch) = (state.shallow.cursor, state.shallow.done_below, self.cfg.batch.max(1));
            let history = self.io.history(state.shallow.floor(batch), cursor)?;
            let s = read_env(self.io, |env| scan_shallow_step(q, env, &history, cursor, batch, stop_below));
            steps += 1;
            self.rep.shallow_steps += 1;
            self.rep.shallow_read += s.read;
            let fresh: Vec<u64> = s.found.into_iter().filter(|p| !q.backlog_has(SHALLOW, *p)).collect();
            if !fresh.is_empty() {
                let added = self.load(SHALLOW, fresh)?;
                self.rep.shallow_added += added;
                self.rep.written += added;
            }
            state.shallow.advance(s.next);
            self.io.checkpoint(state);
        }
        self.rep.shallow_cursor = state.shallow.cursor;
        self.rep.shallow_laps = state.shallow.laps;
        Ok(())
    }

    /// Load the finished lap's list, as far as the cap and the holds allow.
    fn drain_deep(&mut self, state: &mut RefillState) -> Result<(), String> {
        while !state.deep_pending.is_empty() {
            if let Gate::Stop = self.gate() {
                break;
            }
            let n = self.cfg.chunk.max(1).min(state.deep_pending.len());
            let part: Vec<u64> = state.deep_pending[..n].to_vec();
            let added = self.load(DEEP_WINS, part)?;
            state.deep_pending.drain(..n);
            self.rep.deep_added += added;
            self.rep.written += added;
            self.io.checkpoint(state);
        }
        Ok(())
    }

    fn deep(&mut self, q: &QueueState, state: &mut RefillState) -> Result<(), String> {
        self.drain_deep(state)?;
        if !state.deep_pending.is_empty() {
            self.rep.deep_pending = state.deep_pending.len();
            return Ok(());
        }
        state.deep.begin(scan_start(q));
        let mut steps = 0;
        while state.deep.top.is_some() {
            if steps >= self.cfg.scan_steps || self.rep.stopped.is_some() {
                break;
            }
            // The scan itself writes nothing: only a hold stops it.
            if !self.cfg.dry_run
                && let Some(why) = self.io.hold()
            {
                self.rep.stopped = Some(why);
                break;
            }
            let (cursor, stop_below, batch) = (state.deep.cursor, state.deep.done_below, self.cfg.batch.max(1));
            let history = self.io.history(state.deep.floor(batch), cursor)?;
            let s = read_env(self.io, |env| scan_deep_step(q, env, &history, cursor, batch, stop_below));
            steps += 1;
            self.rep.deep_steps += 1;
            self.rep.deep_read += s.read;
            self.rep.deep_found += s.found.len();
            for f in s.found {
                let priority = if f.priority.is_finite() {
                    f.priority
                } else if f.priority > 0.0 {
                    f64::MAX
                } else {
                    f64::MIN
                };
                state.deep_found.insert(f.pos, (f.value, priority));
            }
            if state.deep.advance(s.next) {
                // v1: the list is loaded when the walk reaches the oldest search.
                let keys = order_deep_wins(&state.deep_found, &[], self.cfg.below_mate);
                state.deep_pending = keys.into_iter().filter(|p| !q.backlog_has(DEEP_WINS, *p)).collect();
                state.deep_found.clear();
                self.io.checkpoint(state);
                self.drain_deep(state)?;
                break;
            }
            self.io.checkpoint(state);
        }
        self.rep.deep_pending = state.deep_pending.len();
        self.rep.deep_cursor = state.deep.cursor;
        self.rep.deep_laps = state.deep.laps;
        Ok(())
    }

    /// Walk the graph from `held_root` (`None`: the start position), one short
    /// read a batch; `add` takes what each read counted.  `None`: no such
    /// position, or told to stop.
    fn walk<T>(
        &mut self,
        shown: bool,
        step: impl Fn(&dyn GraphRead, &[(i64, u64)]) -> (HeldStep, T),
        mut add: impl FnMut(T),
    ) -> Option<HeldWalk> {
        let mut root = self.cfg.held_root;
        if root.is_none() {
            let start = av2_model::key::Key::of_canonical_fen(av2_rules::testkit::START_FEN).fingerprint();
            self.io.graph(&mut |g| root = g.lookup(&start).map(|id| id.0));
        }
        let mut walk = HeldWalk::new(root?, HELD_MAX_POSITIONS);
        loop {
            if !self.cfg.dry_run
                && let Some(why) = self.io.hold()
            {
                self.rep.stopped = Some(why);
                return None;
            }
            let batch = walk.batch(HELD_BATCH);
            if batch.is_empty() {
                return Some(walk);
            }
            let mut read = None;
            let f = &mut |g: &dyn GraphRead| read = Some(step(g, &batch));
            if shown {
                self.io.shown(f)
            } else {
                self.io.graph(f)
            }
            let (step, counted) = read?;
            walk.absorb(step);
            add(counted);
        }
    }

    /// Bring a list to what its walk found: `(rows opened or moved, rows
    /// dropped)`, and whether all of it was written.
    fn bring(&mut self, q: &QueueState, backlog: &str, found: &[HeldRow], complete: bool) -> Result<((usize, usize), bool), String> {
        let (rows, mut gone) = q.held_changes(backlog, found);
        if !complete {
            // What a cut walk did not meet may still be needed.
            gone.clear();
        }
        let size = self.cfg.chunk.max(1);
        let parts = rows.chunks(size).map(|r| (r.to_vec(), Vec::new())).chain(gone.chunks(size).map(|g| (Vec::new(), g.to_vec())));
        let mut done = (0, 0);
        for (rows, gone) in parts {
            if let Gate::Stop = self.gate() {
                return Ok((done, false));
            }
            let (opened, dropped) = if self.cfg.dry_run {
                (rows.len(), gone.len())
            } else {
                match self.io.submit(Input::BacklogHeld { now: self.now, backlog: backlog.into(), rows, gone })? {
                    Output::Tiered { opened, dropped, .. } => (opened, dropped),
                    o => return Err(format!("{backlog}: unexpected output {o:?}")),
                }
            };
            done = (done.0 + opened, done.1 + dropped);
            self.rep.written += opened + dropped;
        }
        Ok((done, true))
    }

    /// Is a list due that was last made at `at` and is made every `every`?
    fn due(&self, at: Ms, every: Ms) -> bool {
        every > 0 && (self.cfg.dry_run || self.now >= at.saturating_add(every))
    }

    fn held(&mut self, q: &QueueState, state: &mut RefillState) -> Result<(), String> {
        if !self.due(state.held_at, self.cfg.held_every) {
            return Ok(());
        }
        let Some(walk) = self.walk(false, |g, batch| (held_step(g, batch), ()), |()| {}) else { return Ok(()) };
        self.rep.held_walked = walk.positions();
        self.rep.held_positions = walk.held;
        let complete = walk.complete();
        let mut found = walk.into_rows();
        let own: HashSet<u64> = found.iter().map(|r| r.pos).collect();
        let last = self.io.last().into_iter().filter(|(_, pos)| !own.contains(pos));
        found.extend(last.map(|(place, pos)| HeldRow { pos, rank: LAST + place as Rank }));
        self.rep.held_last = found.len() - own.len();
        let quick = self.io.quick();
        for r in found.iter_mut().filter(|r| quick.contains(&r.pos)) {
            r.rank = 0;
        }
        self.rep.held_listed = found.len();
        self.before = self.rep.written;
        if self.rep.stopped.as_deref() == Some("cap") {
            self.rep.stopped = None;
        }
        let (done, whole) = self.bring(q, HELD_REPLIES, &found, complete)?;
        (self.rep.held_written, self.rep.held_gone) = done;
        if whole {
            state.held_at = self.now;
        }
        Ok(())
    }

    fn main_lines(&mut self, q: &QueueState, state: &mut RefillState) -> Result<(), String> {
        if !self.due(state.main_at, self.cfg.main_every) {
            return Ok(());
        }
        let mut counts = MainCounts::default();
        let add = |c: MainCounts| {
            counts.old += c.old;
            counts.absent += c.absent;
        };
        let most = self.cfg.main_total;
        let Some(walk) = self.walk(true, |g, batch| main_step(g, batch, most), add) else { return Ok(()) };
        self.rep.main_walked = walk.positions();
        (self.rep.main_old, self.rep.main_absent) = (counts.old, counts.absent);
        let complete = walk.complete();
        let mut found = walk.into_rows();
        self.rep.main_found = found.len();
        // The list ends in the middle of thousands of rows with the same place:
        // those it has stay.
        found.sort_by_cached_key(|r| (r.rank, !q.backlog_offers(MAIN_LINES, r.pos)));
        found.truncate(self.cfg.main_rows);
        self.rep.main_listed = found.len();
        let (done, whole) = self.bring(q, MAIN_LINES, &found, complete)?;
        (self.rep.main_written, self.rep.main_gone) = done;
        if whole {
            state.main_at = self.now;
        }
        Ok(())
    }
}

/// One refill run: tier, the sweep's list, the two scans, the `held` list and
/// the main lines (module doc).  `state` is updated in place; with `dry_run` the caller
/// gives a copy and drops it.
pub fn run(cfg: &RefillConfig, state: &mut RefillState, io: &mut dyn RefillIo) -> Result<RefillReport, String> {
    let q = io.queue()?;
    let now = io.now();
    let mut r = Run { cfg, io, rep: RefillReport { dry_run: cfg.dry_run, ..Default::default() }, now, before: 0 };
    if cfg.tier {
        r.tier(&q)?;
    }
    if cfg.clear_wins_plan {
        r.plan(&q, state)?;
    }
    if cfg.shallow {
        r.shallow(&q, state)?;
    }
    if cfg.deep {
        r.deep(&q, state)?;
    }
    // First: the held list alone can use up `max_writes` for hours.
    r.main_lines(&q, state)?;
    r.held(&q, state)?;
    state.runs += 1;
    Ok(r.rep)
}
