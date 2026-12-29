//! The line sweeps people run (`av2_queue::line_sweep`; seaside_cliff,
//! 28-Dec-2026): one click asks for every search that is missing down a line
//! and below a limit, and goes on as results come in, up to a cap.  With it
//! or instead of it, the sweep verifies the ends of the lines it walks
//! ([`end_line`]): it asks for the positions of the engine line there, as the
//! Verify PV button does.
//!
//! - A sweep belongs to a signed-in account, one running sweep each.
//! - Its requests are ordinary ones: they count in the account's queue, and
//!   they wait behind the ones made by hand (`background`).  A sweep leaves
//!   [`KEEP_FREE`] places of the queue to the person.
//! - It asks for a position once in its life, so a request its owner
//!   withdraws stays withdrawn, and never for more positions than its cap.
//! - It lives in a file of its own next to the store (`<dir>/<id>.json`), not
//!   in the writer's log: a server without this module ignores it.  The file
//!   is written before the requests go out, so a crash can make a sweep ask
//!   for a little less, never for more than its cap.
//!
//! One thread runs them all, in turn ([`Sweeper::tick`]).

use super::SharedQueue;
use crate::door::{DoorInput, PreparedMove};
use crate::pipeline::{PipelineInput, PipelineOutput};
use crate::site_door::{SiteLine, SiteMoves};
use av2_model::{GraphRead, Move, PosId, Status};
use av2_queue::line_sweep::{Ask, Goal, Ladder, Node, SWEEP_MAX_POSITIONS, Walk, limits_for, next_asks, step};
use av2_queue::{Input, Ms, Output, QueueState, RequestReq, Source, TState};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

/// Places of the account's queue that a sweep never takes.
pub const KEEP_FREE: usize = 500;
/// Requests sent to the writer before waiting for its answers.
const SEND_CHUNK: usize = 100;
/// Requests of one sweep per turn.
const SEND_TURN: usize = 1_000;
/// Positions per read of the store: cold ones cost a millisecond each, and
/// a read should not last (28-Dec-2026: 1.4 s for 1,000 on the real tree).
const READ: usize = 200;
/// A preview answers after this long with what it has seen.
const PREVIEW_TIME: std::time::Duration = std::time::Duration::from_secs(3);
/// The least time between two walks of one sweep; a slow walk waits longer
/// ([`REST`] times what it took).
const WALK_EVERY: Ms = 20_000;
const REST: Ms = 20;
/// A walk without news from the sweep's own searches: others work there too.
const WALK_ANYWAY: Ms = 300_000;
/// With nothing in the queue, nothing missing and no news for this long, a
/// sweep is over: what it still counts as open was withdrawn.
const QUIET: Ms = 600_000;
/// Ended sweeps kept per account.
const KEEP_ENDED: usize = 20;
/// Moves put in the tree per turn, for positions without all their replies.
const GROW_TURN: usize = 50;
/// Engine lines read per turn; one whose positions others wait for is read
/// again until they are searched.
const LINES_TURN: usize = 2_000;
/// Verify PV asks for a search of this size where there is none.
const CHECK_NODES: u64 = av2_queue::consts::REQUEST_BUDGET_LADDER[0];
/// The searches of a line's end that the preview had no time to read.
const LINE_GUESS: usize = 7;
/// The main line of a [`Stand`], in moves of one side.
const STAND_PLIES: usize = 60;
/// The sizes of the limits offered ([`Sweeper::limits`]).
const LIMIT_SIZES: [usize; 4] = [50, 500, 5_000, 50_000];
/// A running sweep whose walks end early counts all that is left this often
/// (or [`REST`] times what that took), for at most this long.
const COUNT_EVERY: Ms = 300_000;
const COUNT_TIME: std::time::Duration = std::time::Duration::from_secs(20);

/// How the first position stands: its eval from White's side, and the main
/// line below it with the position at its end.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Stand {
    pub eval: Option<i32>,
    pub line: Vec<String>,
    pub end: String,
}

/// `running`; `finished` (nothing is missing any more), `cap` (it used its
/// requests), `stopped` (by its owner), `solved` (its first position is).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Sweep {
    pub id: u64,
    pub account: String,
    pub key: String,
    pub root: u64,
    /// The moves to the first position, `""` when the page had none.
    pub route: String,
    /// Centipawns from White's side; `None`: the main line alone.
    pub limit: Option<i32>,
    /// The PV of the leaves with an eval below this is verified.
    #[serde(default)]
    pub weak: Option<i32>,
    /// Only the leaves: no Black reply is asked for.
    #[serde(default)]
    pub ends_only: bool,
    pub cap: usize,
    pub started: Ms,
    pub ended: Option<Ms>,
    pub state: String,
    /// Asked for, and no result yet.
    pub open: Vec<u64>,
    /// Asked for, with a result.
    pub done: Vec<u64>,
    /// The ones among `done` that came back solved.
    pub solved: usize,
    /// The queue had no use for it (searched or solved in the meantime).
    pub passed: Vec<u64>,
    /// Positions whose missing replies it put in the tree.
    pub grown: Vec<u64>,
    /// The leaves whose line it has asked for: a position with the first moves
    /// of its lines, `e7e5,d7d5`.
    #[serde(default)]
    pub lined: BTreeMap<u64, String>,
    /// Of `open`, the positions of such lines, with the nodes each had: some
    /// were searched before, so more nodes are their result.
    #[serde(default)]
    pub checks: BTreeMap<u64, u64>,
    /// What the last walk saw.
    pub missing: usize,
    pub under: usize,
    pub positions: usize,
    /// The last walk ended early: more than `missing`.
    #[serde(default)]
    pub more: bool,
    /// All that was missing at the last count ([`COUNT_EVERY`]), if that count
    /// saw everything, and the requests used by then (seaside_cliff,
    /// 29-Dec-2026: how many more are out there).
    #[serde(default)]
    pub counted: Option<(usize, bool, usize)>,
    /// What it needs that the queue holds already, asked for by somebody else
    /// or by a sweep before it: it goes on when they are back.
    #[serde(default)]
    pub elsewhere: usize,
    /// The account's queue has no room for more.
    pub full: bool,
    /// The last change: a request sent or a result seen.
    pub moved: Ms,
    /// At its start and at its end (Max, 28-Dec-2026: "when its done say what
    /// it did").
    #[serde(default)]
    pub before: Option<Stand>,
    #[serde(default)]
    pub after: Option<Stand>,
}

impl Sweep {
    pub fn asked(&self) -> usize {
        self.open.len() + self.done.len()
    }
    pub fn running(&self) -> bool {
        self.ended.is_none()
    }
    /// The searches missing that it has not asked for, and whether there are
    /// more than that.
    pub fn left(&self) -> (usize, bool) {
        let counted = self.counted.map(|(n, all, asked)| (n.saturating_sub(self.asked().saturating_sub(asked)), !all));
        match counted {
            Some(c) if self.more && c.0 > self.missing => c,
            _ => (self.missing, self.more),
        }
    }
    pub fn goal(&self) -> Goal {
        Goal { limit: self.limit, replies: !self.ends_only, weak: self.weak }
    }
    fn is_lined(&self, end: u64, first: Move) -> bool {
        self.lined.get(&end).is_some_and(|m| m.split(',').any(|m| m == first.to_uci()))
    }
    fn line_done(&mut self, end: u64, first: Move) {
        if !self.is_lined(end, first) {
            let had = self.lined.entry(end).or_default();
            if !had.is_empty() {
                had.push(',');
            }
            had.push_str(&first.to_uci());
        }
    }
    fn known(&self) -> HashSet<u64> {
        self.open.iter().chain(&self.done).chain(&self.passed).copied().collect()
    }
    fn not_open(&mut self, pos: u64) {
        self.open.retain(|&p| p != pos);
        self.checks.remove(&pos);
    }
    /// The new main line from the first move that is another one: how many
    /// moves stay, and the rest.  `None` when it only grew or shrank.
    pub fn new_line(&self) -> Option<(usize, &[String])> {
        let (was, now) = (&self.before.as_ref()?.line, &self.after.as_ref()?.line);
        let same = was.iter().zip(now).take_while(|(a, b)| a == b).count();
        (same < was.len() && same < now.len()).then(|| (same, &now[same..]))
    }
    fn end(&mut self, state: &str, now: Ms) {
        self.state = state.into();
        self.ended = Some(now);
        if matches!(state, "finished" | "solved") {
            (self.missing, self.more, self.counted) = (0, false, None);
        }
        self.full = false;
        self.elsewhere = 0;
        self.grown = Vec::new();
        self.passed = Vec::new();
        self.lined = BTreeMap::new();
        self.checks = BTreeMap::new();
    }
}

/// What a sweep from here would ask for now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Preview {
    /// Searches missing now; more follow as results come in.
    pub requests: usize,
    /// Missing too, but somebody waits for them already.
    pub waiting: usize,
    /// Searched Black replies below the limit.
    pub under: usize,
    pub positions: usize,
    /// Leaves below the weak limit, and about how many searches their
    /// lines miss.
    pub ends: usize,
    pub checks: usize,
    /// The walk saw everything.
    pub complete: bool,
}

/// One position of the engine line of a line's end.
#[derive(Clone, Debug, PartialEq, Eq)]
struct OnLine {
    uci: String,
    /// `None`: the tree does not have this move of the line yet.
    pos: Option<u64>,
    /// Open, and nobody has searched it as deep as Verify PV asks for.
    ask: bool,
    /// Its own nodes so far.
    nodes: u64,
}

/// Where a position to verify stands: the line's end and the moves from it.
type Way = (u64, Vec<String>);

/// The engine line of `end` that starts with `first`, as far as Verify PV
/// walks it (`av2_landing::verify`); no engine line: that move alone.
fn end_line(g: &dyn GraphRead, end: u64, first: Move) -> Vec<OnLine> {
    let first = first.to_uci();
    let found = av2_landing::verify::verify_candidates(g, PosId(end))
        .into_iter()
        .find(|c| c.pv.first().and_then(|m| m.as_str()) == Some(first.as_str()));
    let line: Vec<String> = match found {
        Some(c) => c.pv.iter().take(c.max_plies).map_while(|m| m.as_str().map(str::to_string)).collect(),
        None => vec![first],
    };
    let Some(mut fen) = g.fen(PosId(end)) else { return Vec::new() };
    let mut seen = HashSet::from([av2_chess::key_of(&fen)]);
    let mut at = Some(PosId(end));
    let mut edges = Vec::new();
    let mut out = Vec::new();
    for uci in line {
        if !av2_chess::legal_moves(&fen).is_ok_and(|l| l.contains(&uci)) {
            break;
        }
        let Ok(next) = av2_chess::apply_move(&fen, &uci) else { break };
        fen = av2_chess::canonical_fen(&next);
        if !seen.insert(av2_chess::key_of(&fen)) {
            break;
        }
        edges.clear();
        if let Some(p) = at {
            g.children(p, &mut edges);
        }
        at = edges.iter().find(|e| e.mv.to_uci() == uci).map(|e| e.child);
        let ext = at.and_then(|p| g.ext(p)).unwrap_or_default();
        let open = at.is_none_or(|p| g.core(p).status() == Status::Unknown);
        let deep = av2_queue::Ladder::from_ext(&ext).searched.is_some_and(|n| n >= CHECK_NODES);
        out.push(OnLine { uci, pos: at.map(|p| p.0), ask: open && !deep, nodes: ext.nodes_invested });
    }
    out
}

/// When a sweep was last walked; not kept in its file.
#[derive(Clone, Copy, Debug, Default)]
struct Pace {
    walked: Ms,
    took: Ms,
    /// The same for the last count of all that is left.
    counted: Ms,
    count_took: Ms,
    /// A result came in, or the last turn did not send everything.
    news: bool,
}

#[derive(Default)]
struct Sweeps {
    all: BTreeMap<u64, Sweep>,
    pace: BTreeMap<u64, Pace>,
}

pub type Clock = Arc<dyn Fn() -> Ms + Send + Sync>;

pub struct Sweeper {
    dir: PathBuf,
    svc: Arc<super::Svc>,
    reader: av2_store::Reader,
    queue: SharedQueue,
    people: Option<crate::people::SharedPeople>,
    clock: Clock,
    sweeps: Mutex<Sweeps>,
    /// One preview at a time: each may read many positions.
    looking: Mutex<()>,
    /// Held through a turn, so that a stop never crosses a send.
    turn: Mutex<()>,
}

fn hold<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Does a person wait for this position, or is it being searched?  Work the
/// server lined up for itself does not count: it may wait for days.
fn waited_for(q: &QueueState, pos: u64) -> bool {
    q.live_tasks_of(pos).iter().any(|t| t.source == Source::User || t.state == TState::Leased)
}

impl Sweeper {
    /// Opens the folder and takes up the sweeps in it.
    pub fn open(
        dir: &Path,
        svc: Arc<super::Svc>,
        reader: av2_store::Reader,
        queue: SharedQueue,
        people: Option<crate::people::SharedPeople>,
        clock: Clock,
    ) -> std::io::Result<Sweeper> {
        std::fs::create_dir_all(dir)?;
        let mut sweeps = Sweeps::default();
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            match std::fs::read(&path)
                .map_err(|e| e.to_string())
                .and_then(|b| serde_json::from_slice::<Sweep>(&b).map_err(|e| e.to_string()))
            {
                Ok(s) => {
                    sweeps.all.insert(s.id, s);
                }
                Err(e) => eprintln!("av2-server: line sweep {}: {e}: left out", path.display()),
            }
        }
        let sweeps = Mutex::new(sweeps);
        Ok(Sweeper { dir: dir.into(), svc, reader, queue, people, clock, sweeps, looking: Mutex::new(()), turn: Mutex::new(()) })
    }

    fn now(&self) -> Ms {
        (self.clock)()
    }

    fn save(&self, s: &Sweep) -> Result<(), String> {
        let (new, path) = (self.dir.join(format!("{}.new", s.id)), self.dir.join(format!("{}.json", s.id)));
        let write = || -> std::io::Result<()> {
            let mut f = std::fs::File::create(&new)?;
            std::io::Write::write_all(&mut f, &serde_json::to_vec(s)?)?;
            f.sync_all()?;
            std::fs::rename(&new, &path)
        };
        write().map_err(|e| format!("{}: {e}", path.display()))
    }

    /// The most requests the account may have waiting.
    pub fn queue_cap(&self, account: &str) -> usize {
        match &self.people {
            Some(p) => av2_queue::env::queue_cap_for(&p.read().unwrap_or_else(|e| e.into_inner()).trusted, account),
            None => av2_queue::consts::REQUEST_QUEUE_MAX,
        }
    }

    /// Places left in the account's queue for a sweep.
    fn room(&self, account: &str) -> usize {
        let waiting = {
            let q = self.queue.read().unwrap_or_else(|e| e.into_inner());
            q.state.user_pending_of(account)
        };
        self.queue_cap(account).saturating_sub(waiting + KEEP_FREE)
    }

    /// Walks until `enough` of what the last read found says so.  The walk
    /// goes best line first, so what an early end leaves out matters least.
    fn walk(&self, root: u64, goal: Goal, mut enough: impl FnMut(&[(Node, Ask)]) -> bool) -> Walk {
        let mut w = Walk::new(root, SWEEP_MAX_POSITIONS);
        loop {
            let batch = w.batch(READ);
            if batch.is_empty() {
                return w;
            }
            let before = w.found().len();
            w.absorb(self.reader.read(|g| step(g, &batch, goal)));
            if enough(&w.found()[before..]) {
                return w;
            }
        }
    }

    /// The walk of a running sweep: it ends early with a turn's worth of
    /// positions that the sweep may still ask for.
    fn walk_for(&self, s: &Sweep) -> Walk {
        let sent = s.known();
        let mut new = 0;
        self.walk(s.root, s.goal(), |found| {
            let q = self.queue.read().unwrap_or_else(|e| e.into_inner());
            new += found
                .iter()
                .filter(|(_, a)| match a {
                    Ask::Position(p) => !sent.contains(p) && !waited_for(&q.state, *p),
                    Ask::RepliesOf(p) => !s.grown.contains(p),
                    Ask::LineOf(p, first) => !s.is_lined(*p, *first),
                })
                .count();
            new > SEND_TURN
        })
    }

    fn stand(&self, root: u64) -> Stand {
        let mut w = Walk::new(root, STAND_PLIES);
        let mut last = root;
        loop {
            let batch = w.batch(1);
            let Some(n) = batch.first() else { break };
            last = n.pos;
            w.absorb(self.reader.read(|g| step(g, &batch, Goal::replies(None))));
        }
        self.reader.read(|g| Stand {
            eval: av2_rules::conv::best_known_eval(&g.core(PosId(root))),
            line: w.line(last).iter().map(|m| m.to_uci()).collect(),
            end: g.fen(PosId(last)).map(|f| av2_chess::key_of(&f).to_hex()).unwrap_or_default(),
        })
    }

    /// `None`: another preview is running.
    pub fn preview(&self, root: u64, goal: Goal) -> Option<Preview> {
        let _one = self.looking.try_lock().ok()?;
        Some(self.count(root, goal, PREVIEW_TIME, |_| false))
    }

    /// What is missing from `root` down, but what is `had` already; it walks
    /// for `time` and reads what it met for as long again.
    fn count(&self, root: u64, goal: Goal, time: std::time::Duration, had: impl Fn(&Ask) -> bool) -> Preview {
        let clock = std::time::Instant::now();
        let w = self.walk(root, goal, |_| clock.elapsed() > time);
        let mut p = Preview { under: w.under(), positions: w.positions(), complete: w.complete(), ..Default::default() };
        let mut asks = w.into_asks();
        asks.retain(|a| !had(a));
        let mut counted: HashSet<u64> = asks.iter().filter_map(|a| if let Ask::Position(p) = a { Some(*p) } else { None }).collect();
        let (mut replies_of, mut ends) = (Vec::new(), Vec::new());
        {
            let q = self.queue.read().unwrap_or_else(|e| e.into_inner());
            for a in asks {
                match a {
                    Ask::LineOf(pos, first) => ends.push((pos, first)),
                    Ask::Position(pos) if waited_for(&q.state, pos) => p.waiting += 1,
                    Ask::Position(_) => p.requests += 1,
                    Ask::RepliesOf(pos) => replies_of.push(pos),
                }
            }
        }
        for pos in replies_of {
            if clock.elapsed() > time * 2 {
                p.complete = false;
                break;
            }
            let fen = self.reader.read(|g| g.fen(PosId(pos))).unwrap_or_default();
            p.requests += av2_chess::legal_moves(&fen).map_or(0, |m| m.len());
        }
        p.ends = ends.len();
        let mut read = 0;
        for some in ends.chunks(READ / 10) {
            if clock.elapsed() > time * 2 {
                break;
            }
            let lines: Vec<OnLine> = self.reader.read(|g| some.iter().flat_map(|&(end, first)| end_line(g, end, first)).collect());
            let q = self.queue.read().unwrap_or_else(|e| e.into_inner());
            let missing = |x: &&OnLine| x.ask && x.pos.is_none_or(|p| counted.insert(p) && !waited_for(&q.state, p));
            p.checks += lines.iter().filter(missing).count();
            read += some.len();
        }
        // No time for the rest: as many each as the ones read.
        p.checks = if read == 0 { p.ends * LINE_GUESS } else { p.checks * p.ends / read };
        p
    }

    /// A few limits with the number of searches each would ask for now, so a
    /// person need not guess one (Max, 28-Dec-2026); with `leaves` the number
    /// of leaves below each.  And whether it saw everything: when not, asking
    /// again gets further, on what this one read.  `None`: another preview is
    /// running.
    pub fn limits(&self, root: u64, leaves: bool) -> Option<(Vec<(i32, usize)>, bool)> {
        let _one = self.looking.try_lock().ok()?;
        let goal = if leaves { Ladder::LEAVES } else { Ladder::GOAL };
        let clock = std::time::Instant::now();
        let mut l = Ladder::new(root, SWEEP_MAX_POSITIONS);
        while clock.elapsed() < PREVIEW_TIME {
            let batch = l.batch(READ);
            if batch.is_empty() {
                break;
            }
            l.absorb(self.reader.read(|g| step(g, &batch, goal)));
        }
        let mut found = Vec::new();
        let mut closed = Vec::new();
        {
            let q = self.queue.read().unwrap_or_else(|e| e.into_inner());
            for (a, need) in l.asks() {
                match a {
                    Ask::LineOf(..) => found.push((need, 1)),
                    _ if leaves => {}
                    Ask::Position(p) if waited_for(&q.state, p) => {}
                    Ask::Position(_) => found.push((need, 1)),
                    Ask::RepliesOf(p) => closed.push((need, p)),
                }
            }
        }
        closed.sort_unstable();
        let mut known_to = l.known_to();
        for (need, p) in closed {
            if clock.elapsed() > PREVIEW_TIME * 2 {
                known_to = Some(known_to.map_or(need, |k| k.min(need)));
                break;
            }
            let fen = self.reader.read(|g| g.fen(PosId(p))).unwrap_or_default();
            found.push((need, av2_chess::legal_moves(&fen).map_or(0, |m| m.len())));
        }
        Some((limits_for(found, known_to, &LIMIT_SIZES), known_to.is_none()))
    }

    /// Starts one; `Err` with the word for the page: `already-running`,
    /// `not-saved`.
    pub fn start(&self, account: &str, key: &str, root: u64, route: &str, goal: Goal, cap: usize) -> Result<Sweep, &'static str> {
        let now = self.now();
        let before = self.stand(root);
        let mut s = hold(&self.sweeps);
        if s.all.values().any(|x| x.running() && x.account == account) {
            return Err("already-running");
        }
        let id = s.all.keys().next_back().map_or(1, |k| k + 1);
        let new = Sweep {
            id,
            account: account.into(),
            key: key.into(),
            root,
            route: route.into(),
            limit: goal.limit,
            weak: goal.weak,
            ends_only: !goal.replies,
            cap: cap.clamp(1, self.queue_cap(account)),
            started: now,
            state: "running".into(),
            moved: now,
            before: Some(before),
            ..Default::default()
        };
        if let Err(e) = self.save(&new) {
            eprintln!("av2-server: line sweep: {e}");
            return Err("not-saved");
        }
        s.all.insert(id, new.clone());
        let ended: Vec<u64> =
            s.all.values().rev().filter(|x| !x.running() && x.account == account).skip(KEEP_ENDED).map(|x| x.id).collect();
        for old in ended {
            s.all.remove(&old);
            let _ = std::fs::remove_file(self.dir.join(format!("{old}.json")));
        }
        Ok(new)
    }

    /// The owner's stop button.  What it asked for stays in the queue.
    pub fn stop(&self, account: &str, id: u64) -> bool {
        let _turn = hold(&self.turn);
        let now = self.now();
        let of = |s: &Sweeps| s.all.get(&id).filter(|x| x.account == account && x.running()).map(|x| x.root);
        let Some(root) = of(&hold(&self.sweeps)) else { return false };
        let after = self.stand(root);
        let mut s = hold(&self.sweeps);
        let Some(x) = s.all.get_mut(&id).filter(|x| x.running()) else { return false };
        x.end("stopped", now);
        x.after = Some(after);
        let x = x.clone();
        s.pace.remove(&id);
        if let Err(e) = self.save(&x) {
            eprintln!("av2-server: line sweep: {e}");
        }
        true
    }

    /// The account's requests of this sweep that wait in its queue: each
    /// position with its task.
    fn waiting(&self, s: &Sweep) -> Vec<(u64, u64)> {
        if s.open.is_empty() {
            return Vec::new();
        }
        let q = self.queue.read().unwrap_or_else(|e| e.into_inner());
        let own = |t: &&av2_queue::Task| t.state == TState::Pending && t.source == Source::User && t.requested_by == s.account;
        s.open.iter().filter_map(|&p| q.state.live_tasks_of(p).into_iter().find(own).map(|t| (p, t.id))).collect()
    }

    pub fn waiting_of(&self, s: &Sweep) -> usize {
        self.waiting(s).len()
    }

    /// Stops the sweep and takes what it left waiting out of the queue
    /// (Max and seaside_cliff, 28-Dec-2026); how many.  Searches that run
    /// already go on.  `None`: not a sweep of this account.
    pub fn clear(&self, account: &str, id: u64) -> Option<Result<u64, String>> {
        self.stop(account, id);
        let _turn = hold(&self.turn);
        let s = hold(&self.sweeps).all.get(&id).filter(|x| x.account == account).cloned()?;
        let waits = self.waiting(&s);
        let tasks: Vec<u64> = waits.iter().map(|w| w.1).collect();
        let done = crate::queue_clear::batch(
            account,
            &tasks,
            false,
            || self.now(),
            |inputs| {
                let sent: Vec<_> = inputs.into_iter().map(|i| self.svc.submit(PipelineInput::Queue(Box::new(i)))).collect();
                sent.into_iter()
                    .map(|rx| match rx.recv().map_err(|e| e.to_string())?.map_err(|e| e.to_string())?.output {
                        PipelineOutput::Queue(o) => Ok(o),
                        other => Err(format!("unexpected writer output {other:?}")),
                    })
                    .collect()
            },
        );
        let r = match done {
            Ok(r) => r,
            Err(e) => return Some(Err(e)),
        };
        // Cut short: the rest still waits, and the button is still there.
        if r.error.is_none() {
            let gone: HashSet<u64> = waits.iter().map(|w| w.0).collect();
            let mut all = hold(&self.sweeps);
            if let Some(x) = all.all.get_mut(&id) {
                x.open.retain(|p| !gone.contains(p));
                x.checks.retain(|p, _| !gone.contains(p));
                if let Err(e) = self.save(x) {
                    eprintln!("av2-server: line sweep: {e}");
                }
            }
        }
        Some(Ok(r.withdrawn + r.handed))
    }

    /// The account's sweeps, the newest first.
    pub fn of(&self, account: &str) -> Vec<Sweep> {
        hold(&self.sweeps).all.values().rev().filter(|x| x.account == account).cloned().collect()
    }

    /// One turn of every running sweep.
    pub fn tick(&self) {
        let ids: Vec<u64> = hold(&self.sweeps).all.values().filter(|x| x.running()).map(|x| x.id).collect();
        for id in ids {
            let _turn = hold(&self.turn);
            let (mut s, mut pace) = {
                let all = hold(&self.sweeps);
                let Some(s) = all.all.get(&id).filter(|x| x.running()) else { continue };
                (s.clone(), all.pace.get(&id).copied().unwrap_or(Pace { news: true, ..Default::default() }))
            };
            let before = s.clone();
            if let Err(e) = self.turn_of(&mut s, &mut pace) {
                eprintln!("av2-server: line sweep {id}: {e}");
            }
            if !s.running() {
                s.after = Some(self.stand(s.root));
            }
            if s != before
                && let Err(e) = self.save(&s)
            {
                eprintln!("av2-server: line sweep: {e}");
            }
            let count = s.running() && s.more && self.now() - pace.counted >= COUNT_EVERY.max(pace.count_took * REST);
            {
                let mut all = hold(&self.sweeps);
                if s.running() {
                    all.pace.insert(id, pace);
                } else {
                    all.pace.remove(&id);
                }
                all.all.insert(id, s.clone());
            }
            if count {
                // A click on "Stop" does not wait for this one.
                drop(_turn);
                self.count_left(&s);
            }
        }
    }

    /// All that a running sweep has still to ask for.
    fn count_left(&self, s: &Sweep) {
        let clock = std::time::Instant::now();
        let known = s.known();
        let p = self.count(s.root, s.goal(), COUNT_TIME, |a| match a {
            Ask::Position(p) => known.contains(p),
            Ask::RepliesOf(p) => s.grown.contains(p),
            Ask::LineOf(p, first) => s.is_lined(*p, *first),
        });
        let mut all = hold(&self.sweeps);
        let all = &mut *all;
        if let (Some(x), Some(pace)) = (all.all.get_mut(&s.id).filter(|x| x.running()), all.pace.get_mut(&s.id)) {
            x.counted = Some((p.requests + p.checks, p.complete, s.asked()));
            (pace.counted, pace.count_took) = (self.now(), clock.elapsed().as_millis() as Ms);
        }
    }

    /// The results that came in since the last turn.
    fn collect(&self, s: &mut Sweep, now: Ms) -> bool {
        let mut done = HashSet::new();
        let mut solved = 0;
        for some in s.open.chunks(READ) {
            let seen: Vec<(u64, bool)> = self.reader.read(|g| {
                some.iter()
                    .filter_map(|&p| {
                        let closed = g.core(PosId(p)).status() != Status::Unknown;
                        let had = s.checks.get(&p);
                        let searched = g.ext(PosId(p)).is_some_and(|x| match had {
                            Some(&n) => x.nodes_invested > n,
                            None => x.nodes_invested != 0 || x.backed_nodes != 0,
                        });
                        (closed || searched).then_some((p, closed))
                    })
                    .collect()
            });
            solved += seen.iter().filter(|x| x.1).count();
            done.extend(seen.into_iter().map(|x| x.0));
        }
        if done.is_empty() {
            return false;
        }
        s.open.retain(|p| !done.contains(p));
        s.checks.retain(|p, _| !done.contains(p));
        s.done.extend(done);
        s.solved += solved;
        s.moved = now;
        true
    }

    fn turn_of(&self, s: &mut Sweep, pace: &mut Pace) -> Result<(), String> {
        let now = self.now();
        pace.news |= self.collect(s, now);
        if self.reader.read(|g| g.core(PosId(s.root)).status() != Status::Unknown) {
            s.end("solved", now);
            return Ok(());
        }
        if s.asked() >= s.cap {
            // Every request is out; it ends when they are back.
            if s.open.is_empty() || (now - s.moved >= QUIET && !self.any_waits(s)) {
                s.end("cap", now);
            }
            return Ok(());
        }
        let since = now - pace.walked;
        if since < WALK_EVERY.max(pace.took * REST) || (!pace.news && since < WALK_ANYWAY) {
            return Ok(());
        }
        let clock = std::time::Instant::now();
        // Also when this turn fails: the next one waits like any other.
        pace.walked = now;
        let mut w = self.walk_for(s);
        // What the tree lacks goes in it first: the replies of a Black
        // position, which the same walk then finds, and the engine lines at
        // the ends.
        let known = s.known();
        let room = s.cap - s.asked();
        let mut grown = std::mem::take(&mut s.grown);
        let mut lines: HashMap<(u64, Move), Vec<OnLine>> = HashMap::new();
        let mut added = 0;
        let opened = open_as_needed(&w.asks(), &known, &mut grown, room, |a| match a {
            Ask::Position(_) => Ok(Some(0)),
            Ask::RepliesOf(p) => self.add_replies(s, p, now).map(Some),
            Ask::LineOf(end, first) if s.is_lined(end, first) => Ok(Some(0)),
            Ask::LineOf(end, first) => {
                if added >= GROW_TURN || lines.len() >= LINES_TURN {
                    return Ok(None);
                }
                let mut line = self.reader.read(|g| end_line(g, end, first));
                if line.iter().any(|x| x.pos.is_none()) {
                    self.add_line(end, &line, now)?;
                    line = self.reader.read(|g| end_line(g, end, first));
                    added += 1;
                }
                let n = line.iter().filter(|x| x.ask && x.pos.is_some_and(|p| !known.contains(&p))).count();
                lines.insert((end, first), line);
                Ok(Some(n))
            }
        });
        s.grown = grown;
        let (grew, more) = opened?;
        if grew > 0 {
            w = self.walk_for(s);
        }
        let (mut asks, mut on_line): (Vec<u64>, HashMap<u64, (Way, u64)>) = Default::default();
        for a in w.asks() {
            match a {
                Ask::Position(p) => asks.push(p),
                Ask::RepliesOf(_) => {}
                Ask::LineOf(end, first) => {
                    let line = lines.get(&(end, first)).map_or(&[][..], |l| &l[..]);
                    for (i, x) in line.iter().enumerate().filter(|x| x.1.ask) {
                        let Some(p) = x.pos else { continue };
                        asks.push(p);
                        on_line.entry(p).or_insert_with(|| ((end, line[..=i].iter().map(|x| x.uci.clone()).collect()), x.nodes));
                    }
                }
            }
        }
        let mut sent = s.known();
        // A position the queue had no use for takes nothing from the cap.
        let cap = s.cap + s.passed.len();
        let new = {
            let q = self.queue.read().unwrap_or_else(|e| e.into_inner());
            s.elsewhere = asks.iter().filter(|&p| !sent.contains(p) && waited_for(&q.state, *p)).count();
            next_asks(&asks, &sent, |&p| waited_for(&q.state, p), cap)
        };
        (s.missing, s.under, s.positions) = (new.len(), w.under(), w.positions());
        let free = self.room(&s.account);
        s.full = free < new.len();
        for some in new.iter().take(free.min(SEND_TURN)).copied().collect::<Vec<u64>>().chunks(SEND_CHUNK) {
            sent.extend(some);
            let ok = self.send(s, some, &w, &on_line, now)?;
            if !ok {
                s.full = true;
                break;
            }
        }
        // An end is done with when nothing on its line is left to ask for.
        let known = s.known();
        for ((end, first), line) in &lines {
            if line.iter().all(|x| !x.ask || x.pos.is_some_and(|p| known.contains(&p))) {
                s.line_done(*end, *first);
            }
        }
        let left = new.len() > SEND_TURN || more || s.full || !w.complete();
        // What a person may still ask for (seaside_cliff, 28-Dec-2026).
        let out: HashSet<u64> = s.open.iter().chain(&s.passed).copied().collect();
        s.missing = new.iter().filter(|p| !out.contains(p)).count();
        s.more = more || !w.complete();
        *pace = Pace { walked: now, took: clock.elapsed().as_millis() as Ms, news: left, ..*pace };
        if new.is_empty() && !more && grew == 0 && w.complete() && (s.open.is_empty() || (now - s.moved >= QUIET && !self.any_waits(s))) {
            // What others wait for may still open new lines.
            let others = {
                let q = self.queue.read().unwrap_or_else(|e| e.into_inner());
                asks.iter().any(|&p| waited_for(&q.state, p))
            };
            if !others {
                s.end("finished", now);
            }
        }
        Ok(())
    }

    fn any_waits(&self, s: &Sweep) -> bool {
        let q = self.queue.read().unwrap_or_else(|e| e.into_inner());
        s.open.iter().any(|&p| !q.state.live_tasks_of(p).is_empty())
    }

    /// Asks for `some`; `false` when the account's queue is full.  The file
    /// names them before the writer does.
    fn send(&self, s: &mut Sweep, some: &[u64], w: &Walk, on_line: &HashMap<u64, (Way, u64)>, now: Ms) -> Result<bool, String> {
        s.open.extend(some);
        s.checks.extend(some.iter().filter_map(|p| on_line.get(p).map(|x| (*p, x.1))));
        s.moved = now;
        self.save(s)?;
        let from_start = s.key == av2_chess::root_key().to_hex();
        let answers: Vec<_> = some
            .iter()
            .map(|&pos| {
                let way = on_line.get(&pos).map(|x| &x.0);
                let mut line: Vec<String> = w.line(way.map_or(pos, |y| y.0)).iter().map(|m| m.to_uci()).collect();
                line.extend(way.into_iter().flat_map(|y| y.1.iter().cloned()));
                let line = line.join(",");
                let mut route = match (s.route.is_empty(), line.is_empty()) {
                    // From the start position the way here is the whole route.
                    (true, _) if from_start => line,
                    (true, _) => String::new(),
                    (_, true) => s.route.clone(),
                    _ => format!("{},{line}", s.route),
                };
                if route.split(',').count() > av2_view::routes::MAX_PLIES {
                    route.clear();
                }
                let req = RequestReq {
                    now,
                    account: s.account.clone(),
                    pos,
                    ip: String::new(),
                    route,
                    // On a line to verify, a shallow search is not enough.
                    budget_floor: way.map(|_| CHECK_NODES),
                    only_if_missing: way.is_some(),
                    one_search: true,
                    only_unexplored: way.is_none(),
                    background: true,
                    then_verify: false,
                    improve: false,
                    with_place: false,
                };
                (pos, self.svc.submit(PipelineInput::Queue(Box::new(Input::Request(req)))))
            })
            .collect();
        let (mut ok, mut failed) = (true, None);
        for (pos, rx) in answers {
            let status = match rx.recv().map_err(|e| e.to_string()).and_then(|r| r) {
                Ok(ack) => match ack.output {
                    PipelineOutput::Queue(Output::Request(o)) => o.status,
                    other => format!("unexpected writer output {other:?}"),
                },
                // The writer did not take it: a later turn asks again.
                Err(e) => {
                    s.not_open(pos);
                    failed = Some(e);
                    continue;
                }
            };
            match status.as_str() {
                "queued" | "already-queued" | "moved-to-front" => {}
                "already-analyzed" | "already-solved" => {
                    s.not_open(pos);
                    s.passed.push(pos);
                }
                "queue-full-account" => {
                    s.not_open(pos);
                    ok = false;
                }
                other => {
                    s.not_open(pos);
                    s.passed.push(pos);
                    failed = Some(format!("request on {pos}: {other}"));
                }
            }
        }
        match failed {
            Some(e) => Err(e),
            None => Ok(ok),
        }
    }

    /// Puts every legal reply of `pos` in the tree, as "Add all replies"
    /// does; how many it had.
    fn add_replies(&self, s: &Sweep, pos: u64, now: Ms) -> Result<usize, String> {
        let Some(fen) = self.reader.read(|g| g.fen(PosId(pos))) else { return Ok(0) };
        let ucis = av2_chess::legal_moves(&fen).map_err(|e| e.to_string())?;
        let wanted: Vec<PreparedMove> = super::site::prepare_moves(&fen, &ucis);
        let n = wanted.len();
        let site = SiteMoves {
            now,
            account: s.account.clone(),
            ip: String::new(),
            pos: PosId(pos),
            moves: av2_landing::link::prepare_moves(&fen).map_err(|e| e.to_string())?,
            wanted,
            on_line: Vec::new(),
            route: String::new(),
            chosen: None,
            unsearched: Vec::new(),
            search: false,
        };
        self.svc.submit_wait(PipelineInput::Api(Box::new(DoorInput::SiteMoves(Box::new(site)))))?;
        Ok(n)
    }

    /// Puts the moves of an end's line that the tree lacks in it.
    fn add_line(&self, end: u64, line: &[OnLine], now: Ms) -> Result<(), String> {
        let has = line.iter().take_while(|x| x.pos.is_some()).count();
        let pos = PosId(line[..has].last().and_then(|x| x.pos).unwrap_or(end));
        let Some(mut fen) = self.reader.read(|g| g.fen(pos)) else { return Ok(()) };
        let mut steps = Vec::new();
        for x in &line[has..] {
            let moves = av2_landing::link::prepare_moves(&fen).map_err(|e| e.to_string())?;
            let Some(m) = super::site::prepare_moves(&fen, std::slice::from_ref(&x.uci)).pop() else { break };
            fen = m.child.fen.clone();
            steps.push((m, moves));
        }
        self.svc.submit_wait(PipelineInput::Api(Box::new(DoorInput::SiteLine(Box::new(SiteLine { now, pos, steps })))))?;
        Ok(())
    }
}

/// The thread: a turn every `every`, for as long as the process lives.
pub fn spawn(sweeper: Arc<Sweeper>, every: std::time::Duration) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new().name("av2-line-sweep".into()).spawn(move || {
        loop {
            std::thread::sleep(every);
            sweeper.tick();
        }
    })
}

/// Opens the Black positions and the engine lines among `asks` (`open` says
/// how many searches one brought; `None`: no more lines this turn), in the
/// walk's order and only while the searches met so far do not fill `room`:
/// what the cap can not pay for stays out of the tree.  How many replies
/// that put in it.  At most [`GROW_TURN`] positions a turn; `true` when a
/// limit of the turn left some closed.
fn open_as_needed(
    asks: &[Ask],
    known: &HashSet<u64>,
    grown: &mut Vec<u64>,
    room: usize,
    mut open: impl FnMut(Ask) -> Result<Option<usize>, String>,
) -> Result<(usize, bool), String> {
    let (mut met, mut grew, mut turns) = (0, 0, 0);
    for a in asks {
        if met >= room {
            break;
        }
        match *a {
            Ask::Position(p) => met += usize::from(!known.contains(&p)),
            Ask::RepliesOf(p) if grown.contains(&p) => {}
            Ask::RepliesOf(_) if turns == GROW_TURN => return Ok((grew, true)),
            Ask::RepliesOf(p) => {
                turns += 1;
                grown.push(p);
                let n = open(*a)?.unwrap_or(0);
                met += n;
                grew += n;
            }
            Ask::LineOf(..) => match open(*a)? {
                Some(n) => met += n,
                None => return Ok((grew, true)),
            },
        }
    }
    Ok((grew, false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_are_opened_only_while_the_cap_can_pay() {
        let run = |asks: &[Ask], known: &[u64], room| {
            let (mut grown, mut opened) = (vec![90], Vec::new());
            let r = open_as_needed(asks, &known.iter().copied().collect(), &mut grown, room, |a| match a {
                Ask::Position(_) => unreachable!(),
                Ask::RepliesOf(p) => {
                    opened.push(p);
                    Ok(Some(20))
                }
                Ask::LineOf(p, _) => {
                    opened.push(p);
                    Ok((p < 1_000).then_some(7))
                }
            });
            (opened, r.unwrap())
        };
        use Ask::{Position as P, RepliesOf as R};
        let line = |p| Ask::LineOf(p, Move::parse("e2e4").unwrap());
        // A line takes room like the searches it brings, and is no reply.
        assert_eq!(run(&[line(5), R(3)], &[], 8), (vec![5, 3], (20, false)));
        assert_eq!(run(&[line(5), R(3)], &[], 7), (vec![5], (0, false)));
        assert_eq!(run(&[line(1_000), R(3)], &[], 7), (vec![1_000], (0, true)), "no more lines this turn");
        // Nothing is opened when the searches before it use the room.
        assert_eq!(run(&[P(1), P(2), R(3)], &[], 2), (vec![], (0, false)));
        assert_eq!(run(&[P(1), P(2), R(3), R(4)], &[], 3), (vec![3], (20, false)));
        // One that was asked for before takes no room; one opened before is not opened again.
        assert_eq!(run(&[P(1), P(2), R(90), R(3)], &[1, 2], 1), (vec![3], (20, false)));
        let many: Vec<Ask> = (100..100 + GROW_TURN as u64 + 1).map(R).collect();
        let (opened, (grew, more)) = run(&many, &[], usize::MAX);
        assert_eq!((opened.len(), grew, more), (GROW_TURN, 20 * GROW_TURN, true));
    }

    #[test]
    fn what_is_left_comes_from_the_last_count() {
        let s = |missing, more, counted| Sweep { missing, more, counted, done: (0..30).collect(), ..Default::default() };
        assert_eq!(s(12, false, None).left(), (12, false));
        assert_eq!(s(1_001, true, None).left(), (1_001, true));
        // 10 of the 5,000 have been asked for since the count.
        assert_eq!(s(1_001, true, Some((5_000, true, 20))).left(), (4_990, false));
        assert_eq!(s(1_001, true, Some((5_000, false, 20))).left(), (4_990, true));
        // An old count does not hide what the last walk saw.
        assert_eq!(s(1_001, true, Some((900, true, 0))).left(), (1_001, true));
        assert_eq!(s(12, false, Some((5_000, true, 20))).left(), (12, false));
    }

    #[test]
    fn a_new_main_line_is_told_from_a_longer_one() {
        let stand = |line: &str| Some(Stand { line: line.split(' ').map(str::to_string).collect(), ..Default::default() });
        let new = |was: &str, now: &str| {
            let s = Sweep { before: stand(was), after: stand(now), ..Default::default() };
            s.new_line().map(|(n, l)| (n, l.join(" ")))
        };
        assert_eq!(new("e2e4 e7e5", "e2e4 e7e5 d2d4"), None);
        assert_eq!(new("e2e4 e7e5 d2d4", "e2e4"), None);
        assert_eq!(new("e2e4 e7e5 d2d4", "e2e4 d7d5 e4d5"), Some((1, "d7d5 e4d5".into())));
        // A sweep from before this was kept says nothing.
        let old: Sweep = serde_json::from_value(
            serde_json::to_value(Sweep::default())
                .map(|mut v| {
                    v.as_object_mut().unwrap().retain(|k, _| k != "before" && k != "after");
                    v
                })
                .unwrap(),
        )
        .unwrap();
        assert!(old.new_line().is_none() && old.before.is_none());
    }
}
