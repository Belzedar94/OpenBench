//! The positions of the accepted provari proofs, written into the tree
//! (jean, 27-Dec-2026: the ones the tree already has, and the longest line to
//! the mate unless the tree knows a shorter one; the rest would be branches
//! below a solved position, and stays in the stored proof).
//!
//! What the page says of a position has to follow from its moves (cz_eclipsia,
//! 1-Jan-2027: M11, and below it only the engine's old move with M15).  So a
//! position that takes its length from the proof gets the proof's move too
//! ([`bare`]), and the line that the page shows from the proof's own position
//! goes on to the mate where it comes back to the proof by another way than
//! its longest line ([`stops`]).
//!
//! An accepted upload closes its own position at once (`av2_closure::provari`)
//! and is logged (`PROVARI_ACCEPTED`).  This job looks for accepted uploads
//! without a [`EVENT`] receipt, in the order of [`turn`], walks the stored proof off the
//! writer (`av2_prepare::provari_walk`) and writes its positions from the ends
//! up, [`Config::part`] rows a writer input (`av2_closure::proof_rows`).  A
//! proof with more than [`Config::most`] positions with the winner to move is
//! read from its root down to that many.
//!
//! A proof too large to walk here (more than [`Config::walk`]: most are the
//! ones people work on for hours) writes the replies the tree has and the
//! longest line that `provari line` names, in a process of its own
//! ([`line_rows`]; Moky, 31-Dec-2026).
//!
//! Before the first row the whole list is compared with the tree: a proof that
//! contradicts a proven result writes nothing, and its receipt names the
//! positions.
//!
//! [`Config::at_once`] proofs are written at a time: most of the time of a
//! small one is spent waiting for the writer, and a large one must not hold
//! up the rest (31-Dec-2026).  The workers find 150 large ones in ten minutes
//! since provari 0.12 (1-Jan-2027), so several of those are written at a time
//! too ([`MOST_AT_ONCE`]).
//!
//! A run cut by a restart leaves no receipt: the next one starts the proof
//! again and finds the rows already there.  A proof that cannot be walked gets
//! a receipt with the reason, and is not tried again; nor is one with [`TRIES`]
//! walks that started and never ended (the server went down in them).  What fails for another reason
//! (no tables, a writer that says no) is tried again after a restart.

use super::{Ctx, EventLog, LoggedEvent, MaintInput, MaintOutput, read};
use av2_closure::proof_rows::{ProofRow, RowsOut, settled};
use av2_closure::provari::OPERATOR_SOURCE;
use av2_expand::NewPosition;
use av2_model::record::NO_MATE;
use av2_model::{BlobRef, Closure, Core, GraphRead, Key, Move, PosId, Status};
use av2_prepare::provari_walk::{How, Listing, NO_VERDICT, Seen, tablebases, uci, walk};
use av2_prepare::tb::ProofTables;
use av2_rules::conv::is_verified;
use av2_rules::exact::{Board, edge_slack};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The receipt of a written proof.
pub const EVENT: &str = "PROOF_POSITIONS";
/// Logged before a walk, and with `ended` after it: a walk that ends the
/// server must not start for ever.
pub const STARTED: &str = "PROOF_POSITIONS_STARTED";
pub const TRIES: i64 = 5;
/// In every receipt: how the proof was written.  Before 3 (1-Jan-2027) the
/// line on the page could leave the proof.  The proofs of people that have an
/// older receipt are written again, one at a time and after all others; the
/// tens of thousands of the workers and the operator are not.
const LIST: (&str, i64) = ("list", 3);
/// The log is read again this often during a run, for a proof that came
/// meanwhile.
const AGAIN: Duration = Duration::from_secs(10);
/// How the walk says that a proof is too large.
const TOO_LARGE: &str = "more than ";
/// Longest lines a proof gets at most, its own among them.
const LINES: usize = 16;
/// How long `provari line` may take: 200 s for 42 million positions.
pub const LINE_WALL: Duration = Duration::from_secs(1_800);
/// Keys looked up per read of the tree.
const LOOK: usize = 2_000;
/// A proof with more positions than this says in the log that its walk starts
/// and ends.  Several are written at a time only while their positions fit in
/// [`MOST_AT_ONCE`] and two threads are left for the small ones.
const LARGE: u64 = 100_000;
/// Positions that the large proofs being written may have together: what one
/// of them may have alone ([`Config::walk`]), for the memory.
const MOST_AT_ONCE: u64 = 4_000_000;
/// How long a thread without a proof waits for the others.
const IDLE: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, Debug)]
pub struct Config {
    /// Positions with the winner to move looked up per proof.
    pub most: usize,
    /// Positions a proof may have to be walked at all (its memory).
    pub walk: usize,
    /// Rows a writer input.
    pub part: usize,
    /// Positions already in the tree a writer input may change: each is
    /// climbed from.
    pub climbs: usize,
    /// Proofs at a time.
    pub at_once: usize,
}

impl Default for Config {
    fn default() -> Self {
        Config { most: 4_000_000, walk: 4_000_000, part: 500, climbs: 4, at_once: 1 }
    }
}

/// The rows of one proof, shared with the writer.
pub struct Rows(pub Vec<ProofRow>);

impl std::fmt::Debug for Rows {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} rows", self.0.len())
    }
}

/// One part of a proof for the writer: `rows[from..to]`.
#[derive(Clone, Debug)]
pub struct Part {
    pub win: Status,
    pub rows: Arc<Rows>,
    pub from: usize,
    pub to: usize,
    /// The positions of the earlier rows this part leads to.
    pub known: Vec<(u32, PosId)>,
    pub proof: BlobRef,
    pub climbs: usize,
    /// See `av2_closure::proof_rows::write_rows`.
    pub root_margin: bool,
}

/// The listing as rows, children before parents, each with its bound and its
/// margin.  Every line of a listing shortens the win, so the length orders it.
pub fn rows(l: &Listing, tables: bool) -> Result<Vec<ProofRow>, String> {
    let length = |i: usize| l.rows[i].step.map_or(0, |s| s.length);
    let rank = |i: usize| match l.rows[i].step {
        Some(s) => 2 * s.length,
        None => 2 * l.rows[i].next.iter().map(|(_, j)| length(*j)).max().unwrap_or(0) + 1,
    };
    let mut order: Vec<usize> = (0..l.rows.len()).collect();
    order.sort_by_key(|&i| rank(i));
    let mut at = vec![0u32; order.len()];
    let mut out: Vec<ProofRow> = Vec::with_capacity(order.len());
    for (new, &old) in order.iter().enumerate() {
        at[old] = new as u32;
        let r = &l.rows[old];
        let mv = |m: &str| Move::parse(m).map_err(|_| format!("move {m}"));
        let next: Vec<(Move, u32)> = r.next.iter().map(|(m, j)| Ok((mv(m)?, at[*j]))).collect::<Result<_, String>>()?;
        if next.iter().any(|(_, j)| *j as usize >= new) {
            return Err(format!("{}: a move does not shorten the win", r.fen));
        }
        let kid = |j: u32| &out[j as usize];
        let (mate, slack) = match r.step {
            Some(s) => {
                let mate = match (s.how, next.first()) {
                    (How::Table, _) => None,
                    (How::Move, Some((_, j))) => kid(*j).mate.map(|m| m + 1),
                    // Without its move listed, or won in two by a check: the
                    // tables may have ended a line of it.
                    (How::Move | How::InTwo, _) if tables => None,
                    _ => Some((2 * s.length).saturating_sub(1).min(u32::from(u16::MAX) - 1) as u16),
                };
                (mate, s.holds.min(100) as u8)
            }
            None => {
                let board = Board::parse(&r.fen).ok_or("a bad board")?;
                let mate = next.iter().map(|(_, j)| kid(*j).mate).collect::<Option<Vec<u16>>>().and_then(|m| m.into_iter().max());
                let slack = next.iter().map(|(m, j)| edge_slack(board.is_zeroing(*m), Some(kid(*j).slack))).min();
                (mate.map(|m| m + 1), slack.unwrap_or(0))
            }
        };
        let best = r.step.and_then(|s| s.mv).map(uci);
        let best = best.as_deref().map(mv).transpose()?.unwrap_or(Move::NONE);
        let new = NewPosition { key: Key::of_canonical_fen(&r.fen), fen: r.fen.clone(), terminal: None };
        out.push(ProofRow { new, mate, slack, best, whole: r.step.is_none() && !next.is_empty(), next });
    }
    Ok(out)
}

/// A position won in `plies`; `best` is the winner's move, where it is known.
fn row(fen: String, plies: usize, best: Move) -> ProofRow {
    let new = NewPosition { key: Key::of_canonical_fen(&fen), fen, terminal: None };
    // A mate in N plies holds while N more do not pass the 100 of the rule.
    let slack = 100usize.saturating_sub(plies) as u8;
    ProofRow { new, mate: Some(plies.min(usize::from(NO_MATE) - 1) as u16), slack, best, next: Vec::new(), whole: false }
}

/// The row of one position from what an open proof says of it (the proof
/// cache), for the writer; `tables`: the proof ends in them, so its length is
/// no mate.  `None` where the game is over.
pub fn seen_row(fen: &str, seen: &Seen, tables: bool) -> Option<ProofRow> {
    let first = seen.moves.first()?;
    let best = if seen.winner_to_move { Move::parse(&first.uci).ok()? } else { Move::NONE };
    let plies = 2 * seen.length as usize - usize::from(seen.winner_to_move);
    let mut r = row(fen.to_string(), plies, best);
    r.mate = r.mate.filter(|_| !tables);
    r.slack = seen.holds.min(100) as u8;
    Some(r)
}

/// Who wins and the rows of a proof from what `provari line` says of it: the
/// replies to its first move, each with its length, and the longest line.
/// Children before parents, as [`rows`].
pub fn line_rows(said: &Value) -> Result<(Status, Vec<ProofRow>), String> {
    let text = |k: &str| said.get(k).and_then(Value::as_str).ok_or_else(|| format!("no {k}"));
    let legal = |fen: &str| av2_chess::legal_moves(fen).map_err(|e| e.to_string());
    let after = |fen: &str, uci: &str| av2_chess::apply_move(fen, uci).map_err(|e| e.to_string());
    let find = |fen: &str, san: &str| -> Result<String, String> {
        let san = san.trim_end_matches(['+', '#']);
        let mut moves = legal(fen)?.into_iter();
        moves.find(|m| av2_chess::san(fen, m).is_ok_and(|s| s == san)).ok_or_else(|| format!("{san} is not a move in {fen}"))
    };
    let mv = |m: &str| Move::parse(m).map_err(|_| format!("move {m}"));
    let root = av2_chess::canonical_fen(text("fen")?);
    let (mut line, mut fen) = (Vec::new(), root.clone());
    // `12.` and `12...` are not moves.
    for san in text("line")?.split_whitespace().filter(|t| !t.ends_with('.')) {
        let m = find(&fen, san)?;
        let next = after(&fen, &m)?;
        line.push((std::mem::replace(&mut fen, next), m));
    }
    // The winner moves first when the proof names a move.
    let first = usize::from(said.get("move").is_some());
    let moves = said.get("moves").and_then(Value::as_u64).ok_or("no moves")? as usize;
    let plies = line.len();
    if plies == 0 || plies + first != 2 * moves || av2_chess::terminal_status(&fen).map_err(|e| e.to_string())?.is_none() {
        return Err(format!("a line of {plies} plies for a mate in {moves}"));
    }
    let white = (root.split(' ').nth(1) == Some("w")) == (first == 1);
    let mut out: Vec<ProofRow> = Vec::new();
    for (i, (fen, m)) in line.iter().enumerate().rev() {
        let winner = (plies - i) % 2 == 1;
        let mut r = row(fen.clone(), plies - i, if winner { mv(m)? } else { Move::NONE });
        // A mate in one has no row after it.
        if let Some(j) = out.len().checked_sub(1) {
            r.next.push((mv(m)?, j as u32));
        }
        if i == first {
            for d in said.get("defences").and_then(Value::as_array).into_iter().flatten() {
                let (Some(san), Some(n)) = (d[0].as_str(), d[1].as_u64().filter(|n| *n > 0)) else { return Err(format!("the reply {d}")) };
                let reply = find(fen, san)?;
                if reply != *m {
                    r.next.push((mv(&reply)?, out.len() as u32));
                    out.push(row(after(fen, &reply)?, 2 * n as usize - 1, Move::NONE));
                }
            }
            r.whole = r.next.len() == legal(fen)?.len();
        }
        out.push(r);
    }
    Ok((if white { Status::WhiteWin } else { Status::BlackWin }, out))
}

/// What the tree says of a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Here {
    No,
    Yes,
    /// It has the position, and no move that leads to the proof's length.
    Bare,
}

/// Whether the tree has a position of the proof, with the winner to move, and
/// no move there that is as good as the proof's, while the proof closes it or
/// says its length.
fn bare(g: &dyn GraphRead, id: PosId, win: Status, row: &ProofRow) -> bool {
    let c = g.core(id);
    if row.best.is_none() || row.next.is_empty() || matches!(c.closure(), Closure::Terminal | Closure::Tb) {
        return false;
    }
    let shown = match (c.is_open(), row.mate, c.mate()) {
        (true, ..) => true,
        (false, Some(m), known) => c.status() == win && known.is_none_or(|k| m <= k),
        (false, None, _) => false,
    };
    let mut edges = Vec::new();
    g.children(id, &mut edges);
    let as_good = |c: Core| c.status() == win && row.mate.is_none_or(|m| c.mate().is_some_and(|k| k < m));
    shown && !edges.iter().any(|e| as_good(g.core(e.child)))
}

/// Down from `at` by the moves that the page shows first, the winner's with
/// the shortest mate and the loser's with the longest: the position whose
/// length none of its moves bears out (also where the moves end).  Among
/// equals the page shows the position's own move, then the first by name.
pub fn stops(g: &dyn GraphRead, mut at: PosId, win: Status) -> Option<PosId> {
    let mut edges = Vec::new();
    while let Some(mate) = g.core(at).mate().filter(|m| *m > 0) {
        edges.clear();
        g.children(at, &mut edges);
        let own = g.core(at);
        let losing = own.black_to_move() == (win == Status::WhiteWin);
        let won = edges.iter().map(|e| (g.core(e.child), e)).filter(|(c, _)| c.status() == win);
        let won = won.filter_map(|(c, e)| Some((c.mate()?, e)));
        match won.min_by_key(|(m, e)| (if losing { u16::MAX - m } else { *m }, e.mv != own.best_move, e.mv.to_uci())) {
            Some((m, e)) if m + 1 == mate => at = e.child,
            _ => return Some(at),
        }
    }
    None
}

/// Marks the longest line from row `i`: the winner's moves and the reply with
/// the longest mate, one the tree has where two are as long.
fn mark_line(rows: &[ProofRow], here: &[Here], i: usize, kept: &mut [bool]) {
    let mut next = Some(i);
    while let Some(i) = next {
        kept[i] = true;
        next = rows[i].next.iter().map(|(_, j)| *j as usize).max_by_key(|&j| (rows[j].mate, here[j] != Here::No));
    }
}

/// The marked rows.  A move to a row left out is dropped.
fn pick(rows: &[ProofRow], kept: &[bool]) -> Vec<ProofRow> {
    let mut at = vec![None; rows.len()];
    let mut out: Vec<ProofRow> = Vec::new();
    for (i, r) in rows.iter().enumerate().filter(|(i, _)| kept[*i]) {
        let next: Vec<(Move, u32)> = r.next.iter().filter_map(|(m, j)| Some((*m, at[*j as usize]?))).collect();
        at[i] = Some(out.len() as u32);
        out.push(ProofRow { whole: r.whole && next.len() == r.next.len(), next, ..r.clone() });
    }
    out
}

/// The rows to write: the ones the tree has, the proof's move where the tree
/// has none as good, and with `line` the longest line from the root, the last
/// row.
pub fn keep(rows: &[ProofRow], here: &[Here], line: bool) -> Vec<ProofRow> {
    assert_eq!(rows.len(), here.len(), "one answer a row");
    let mut kept: Vec<bool> = here.iter().map(|h| *h != Here::No).collect();
    for (r, _) in rows.iter().zip(here).filter(|(_, h)| **h == Here::Bare) {
        r.next.iter().for_each(|(_, j)| kept[*j as usize] = true);
    }
    if let Some(root) = rows.len().checked_sub(1).filter(|_| line) {
        mark_line(rows, here, root, &mut kept);
    }
    pick(rows, &kept)
}

/// The rows the tree says already first (`there`), without their moves, and
/// their positions; then the others in their order.
pub fn settled_first(rows: Vec<ProofRow>, there: &[Option<PosId>]) -> (Vec<ProofRow>, Vec<PosId>) {
    assert_eq!(rows.len(), there.len(), "one answer a row");
    let ids: Vec<PosId> = there.iter().flatten().copied().collect();
    let (mut first, mut rest) = (Vec::with_capacity(rows.len()), Vec::new());
    let mut at = Vec::with_capacity(rows.len());
    for (mut r, id) in rows.into_iter().zip(there) {
        let (part, n) = if id.is_some() { (&mut first, 0) } else { (&mut rest, ids.len()) };
        at.push((n + part.len()) as u32);
        r.next = if id.is_some() { Vec::new() } else { r.next.iter().map(|(m, j)| (*m, at[*j as usize])).collect() };
        part.push(r);
    }
    first.append(&mut rest);
    (first, ids)
}

/// What was written of one proof.
#[derive(Default)]
struct Sum {
    positions: usize,
    settled: usize,
    out: RowsOut,
}

/// Why a proof was not written.
enum Stop {
    /// It never will be: the receipt.
    Never(Value),
    /// Something else failed: again after a restart.
    Now(String),
}

fn never(e: impl std::fmt::Display) -> Stop {
    Stop::Never(json!({"error": e.to_string()}))
}

/// The stored proof an event is about.
fn blob_of(payload: &Value) -> Option<u64> {
    payload.get("proof_blob").and_then(Value::as_u64)
}

/// Whose proof is written first, the lowest: a person's, who looks at the page
/// (Moky, 31-Dec-2026: a win whose first move was still "not analysed", 19
/// minutes behind the operator's); a worker's; the operator's, that come by
/// the ten thousand.
fn turn(payload: &Value) -> u8 {
    match payload.get("source").and_then(Value::as_str) {
        None => 0,
        Some(OPERATOR_SOURCE) => 2,
        Some(_) => 1,
    }
}

/// The positions of the proof, as far as the event says (none: the most).
fn size(payload: &Value) -> u64 {
    let n = |k: &str| payload.get(k).and_then(Value::as_u64);
    n("positions").max(n("won_positions")).unwrap_or(MOST_AT_ONCE)
}

/// What the log says so far: each run reads only the events after the last
/// one it saw, for the proofs come by the ten thousand.
#[derive(Default)]
struct Book {
    /// The last event read of each kind.
    seen: HashMap<&'static str, i64>,
    /// Proofs with a receipt.
    done: HashSet<u64>,
    /// Proofs with a receipt from before [`LIST`].
    old: HashSet<u64>,
    /// Accepted proofs, each once.
    listed: HashSet<u64>,
    /// Those without a receipt yet, oldest first.
    waiting: Vec<(u64, LoggedEvent)>,
    /// Proofs that failed since the start of the server.
    failed: HashSet<u64>,
    /// Walks that started and did not end.
    started: HashMap<u64, i64>,
    /// Being written now, with their sizes.
    busy: HashMap<u64, u64>,
    /// When the log was read.
    looked: Option<Instant>,
}

impl Book {
    /// The proof to write now, by one of `threads`: the first in turn, and
    /// where that is a large one without room yet, a small one.  No large one
    /// passes it: a person's with 3 million positions would never get room.
    fn next(&self, threads: usize) -> Option<(u64, LoggedEvent)> {
        let again = self.busy.keys().any(|b| self.old.contains(b));
        let open = self.waiting.iter().enumerate().filter(|(_, (b, _))| !self.failed.contains(b) && !self.busy.contains_key(b));
        let open = open.filter(|(_, (b, _))| !(again && self.old.contains(b)));
        let place = |(i, (b, e)): &(usize, &(u64, LoggedEvent))| (self.old.contains(b), turn(&e.payload), *i);
        let first = |large: bool| open.clone().filter(|(_, (_, e))| (size(&e.payload) > LARGE) == large).min_by_key(place);
        let busy: Vec<u64> = self.busy.values().copied().filter(|n| *n > LARGE).collect();
        let most = threads.saturating_sub(2).max(1);
        let room = |n: u64| busy.is_empty() || (busy.len() < most && busy.iter().sum::<u64>() + n <= MOST_AT_ONCE);
        let large = first(true).filter(|(_, (_, e))| room(size(&e.payload)));
        large.into_iter().chain(first(false)).min_by_key(place).map(|(_, p)| p.clone())
    }

    fn new_events(&mut self, log: &dyn EventLog, kind: &'static str, now: i64) -> Result<Vec<LoggedEvent>, String> {
        let events = log.since(kind, self.seen.get(kind).copied(), 0, now)?;
        if let Some(e) = events.last() {
            self.seen.insert(kind, e.id);
        }
        Ok(events)
    }

    /// `lines`: proofs left out for their size are written now.
    fn update(&mut self, log: &dyn EventLog, now: i64, lines: bool) -> Result<(), String> {
        let receipts = self.new_events(log, EVENT, now)?;
        let left = |p: &Value| p.get("error").and_then(Value::as_str).is_some_and(|e| e.starts_with(TOO_LARGE));
        for e in receipts.iter().filter(|e| !(lines && left(&e.payload))) {
            let now = e.payload.get(LIST.0).and_then(Value::as_i64) == Some(LIST.1);
            let book = if now { &mut self.done } else { &mut self.old };
            book.extend(blob_of(&e.payload));
        }
        for e in self.new_events(log, "PROVARI_ACCEPTED", now)? {
            if let Some(b) = blob_of(&e.payload).filter(|b| self.listed.insert(*b)) {
                if self.old.contains(&b) && turn(&e.payload) > 0 {
                    self.done.insert(b);
                }
                self.waiting.push((b, e));
            }
        }
        self.waiting.retain(|(b, _)| !self.done.contains(b));
        for e in self.new_events(log, STARTED, now)? {
            let ended = e.payload.get("ended").and_then(Value::as_bool).unwrap_or(false);
            *self.started.entry(blob_of(&e.payload).unwrap_or(0)).or_default() += if ended { -1 } else { 1 };
        }
        Ok(())
    }
}

/// A proof one thread writes, until this is dropped.
struct Taken<'a>(&'a ProofPositions, u64);

impl Drop for Taken<'_> {
    fn drop(&mut self) {
        self.0.book().busy.remove(&self.1);
    }
}

/// What `provari line` says of a stored proof.
pub type LineOf = Box<dyn Fn(&[u8]) -> Result<Value, String> + Send + Sync>;

pub struct ProofPositions {
    pub cfg: Config,
    /// For a proof too large to walk; without it such a proof writes nothing.
    pub line: Option<LineOf>,
    book: std::sync::Mutex<Book>,
    tables: Option<Arc<ProofTables>>,
}

impl ProofPositions {
    pub fn new(cfg: Config, tables: Option<Arc<ProofTables>>) -> ProofPositions {
        ProofPositions { cfg, line: None, book: Default::default(), tables: tables.filter(|t| t.syzygy.is_open()) }
    }

    /// Write every accepted proof that has no receipt.
    pub fn run(&self, ctx: &Ctx) -> Result<String, String> {
        let Some(log) = ctx.host.log() else { return Ok("no event log".into()) };
        {
            let mut book = self.book();
            (book.looked, book.busy) = (None, HashMap::new());
        }
        // How many, and the last receipt.
        let told = std::sync::Mutex::new((0, String::new()));
        std::thread::scope(|s| {
            let others: Vec<_> = (1..self.cfg.at_once).map(|_| s.spawn(|| self.work(ctx, log, &told))).collect();
            let mine = self.work(ctx, log, &told);
            others.into_iter().map(|t| t.join().unwrap_or_else(|p| std::panic::resume_unwind(p))).fold(mine, Result::and)
        })?;
        let (written, last) = told.into_inner().unwrap_or_else(|e| e.into_inner());
        Ok(format!("{written} proofs written {last}").trim_end().into())
    }

    fn book(&self) -> std::sync::MutexGuard<'_, Book> {
        self.book.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One thread of a run, until no proof waits and none is being written.
    fn work(&self, ctx: &Ctx, log: &dyn EventLog, told: &std::sync::Mutex<(usize, String)>) -> Result<(), String> {
        loop {
            if ctx.stopping() {
                return Err("stopping".into());
            }
            let mut book = self.book();
            if book.looked.is_none_or(|t| t.elapsed() >= AGAIN) {
                book.update(log, ctx.host.now_ms(), self.line.is_some())?;
                book.looked = Some(Instant::now());
            }
            let Some((blob, e)) = book.next(self.cfg.at_once) else {
                if book.busy.is_empty() {
                    return Ok(());
                }
                drop(book);
                std::thread::sleep(IDLE);
                continue;
            };
            let size = size(&e.payload);
            book.busy.insert(blob, size);
            let tries = book.started.get(&blob).copied().unwrap_or(0);
            drop(book);
            let _taken = Taken(self, blob);
            let t = Instant::now();
            let write = if tries >= TRIES {
                Err(never(format!("started {TRIES} times and never ended")))
            } else {
                let is = |k: &str, v: Value| e.payload.get(k) == Some(&v);
                let root_margin = is("outcome", json!("improved")) && !is("margin_proved", json!(true));
                self.write(ctx, BlobRef(blob), root_margin, size > LARGE)
            };
            let mut receipt = match write {
                Ok(v) | Err(Stop::Never(v)) => v,
                Err(Stop::Now(_)) if ctx.stopping() => return Err("stopping".into()),
                Err(Stop::Now(why)) => {
                    eprintln!("av2-server: proof positions: event {}: {why}; again after a restart", e.id);
                    self.book().failed.insert(blob);
                    continue;
                }
            };
            receipt["proof_blob"] = json!(blob);
            receipt[LIST.0] = json!(LIST.1);
            receipt["accepted"] = json!(e.id);
            receipt["key"] = e.payload.get("key").cloned().unwrap_or(Value::Null);
            receipt["seconds"] = json!((t.elapsed().as_secs_f64() * 10.0).round() / 10.0);
            let said = receipt.to_string();
            eprintln!("av2-server: proof positions: {said}");
            ctx.submit(MaintInput::Record { now: ctx.host.now_ms(), kind: EVENT.into(), payload: receipt })?;
            // The log may show the receipt a little later.
            let mut book = self.book();
            book.done.insert(blob);
            book.waiting.retain(|(b, _)| *b != blob);
            drop(book);
            ctx.metrics.checked.inc(1);
            let mut told = told.lock().unwrap_or_else(|e| e.into_inner());
            *told = (told.0 + 1, said);
        }
    }

    fn write(&self, ctx: &Ctx, blob: BlobRef, root_margin: bool, large: bool) -> Result<Value, Stop> {
        let bytes = read(ctx.host, |g| g.blob(blob).map(|b| b.to_vec())).ok_or_else(|| never("the proof is not stored"))?;
        if tablebases(&bytes) > 0 && self.tables.is_none() {
            return Err(Stop::Now("the proof needs tablebases and none are open".into()));
        }
        let probe = |fen: &str, men: usize| self.tables.as_ref().and_then(|t| t.verdict(fen, men));
        let log = |payload: Value| {
            if !large {
                return Ok(());
            }
            let kind = STARTED.into();
            ctx.submit(MaintInput::Record { now: ctx.host.now_ms(), kind, payload }).map(drop).map_err(Stop::Now)
        };
        log(json!({"proof_blob": blob.0}))?;
        let w = walk(&bytes, self.tables.is_some().then_some(&probe), self.cfg.walk);
        let ended = || log(json!({"proof_blob": blob.0, "ended": true}));
        let (win, winner_rows, complete, rows) = match (w, &self.line) {
            (Ok(w), _) => {
                let win = if w.attacker_white { Status::WhiteWin } else { Status::BlackWin };
                let tables = w.tablebases > 0;
                let l = w.list(self.cfg.most);
                drop(w);
                let (winner_rows, complete) = (l.winner_rows, l.complete);
                let rows = rows(&l, tables);
                drop(l);
                // The list is the last large thing in memory.
                ended()?;
                (win, winner_rows, complete, rows.map_err(never)?)
            }
            // Lines that end in the tables have no length.
            (Err(e), Some(line)) if e.starts_with(TOO_LARGE) && tablebases(&bytes) == 0 => {
                ended()?;
                let (win, rows) = line(&bytes).and_then(|said| line_rows(&said)).map_err(|e| never(format!("provari's line: {e}")))?;
                (win, rows.iter().filter(|r| r.mate.is_some_and(|m| m % 2 == 1)).count(), false, rows)
            }
            (Err(e), _) => {
                ended()?;
                return Err(if e.starts_with(NO_VERDICT) { Stop::Now(e) } else { never(e) });
            }
        };
        let (mut here, mut against) = (Vec::with_capacity(rows.len()), Vec::new());
        for part in rows.chunks(LOOK) {
            if ctx.stopping() {
                return Err(Stop::Now("stopping".into()));
            }
            // Lists of its own for each run: a read can run again.
            let (found, bad) = read(ctx.host, |g| {
                let (mut found, mut bad) = (Vec::with_capacity(part.len()), Vec::new());
                for r in part {
                    let id = g.lookup(&r.new.key.fingerprint());
                    found.push(match id {
                        None => Here::No,
                        Some(p) if bare(g, p, win, r) => Here::Bare,
                        Some(_) => Here::Yes,
                    });
                    if let Some(p) = id {
                        let c = g.core(p);
                        if !c.is_open() && c.status() != win && is_verified(&c) {
                            bad.push(super::hex_of(g, p));
                        }
                    }
                }
                (found, bad)
            });
            here.extend(found);
            against.extend(bad);
        }
        if !against.is_empty() {
            return Err(Stop::Never(json!({"error": "the tree has another proven result", "conflicts": against.len(),
                                          "conflict_keys": against[..against.len().min(20)]})));
        }
        // The line shown is the shortest mate's: a longer one of the proof can
        // run for hundreds of moves that nobody follows.
        let line = rows.last().is_some_and(|root| {
            let known = read(ctx.host, |g| g.lookup(&root.new.key.fingerprint()).and_then(|p| g.core(p).mate()));
            known.is_none_or(|k| root.mate.is_some_and(|m| m <= k))
        });
        let mut sum = Sum::default();
        self.put(ctx, blob, win, keep(&rows, &here, line), Some(root_margin), &mut sum)?;
        // The rest of the line that the page shows, where that one comes back
        // to the proof somewhere else.
        let mut from = HashSet::new();
        while let Some(root) = rows.last().filter(|_| from.len() + 1 < LINES) {
            let end = read(ctx.host, |g| {
                let end = stops(g, g.lookup(&root.new.key.fingerprint())?, win)?;
                Some((super::hex_of(g, end), g.core(end).mate()))
            });
            let Some((key, mate)) = end.and_then(|(k, m)| Some((Key::from_hex(&k).ok()?, m))) else { break };
            let row = rows.iter().position(|r| r.new.key == key).filter(|&i| rows[i].mate == mate && !rows[i].next.is_empty());
            let Some(i) = row.filter(|&i| from.insert(i)) else { break };
            let mut kept = vec![false; rows.len()];
            mark_line(&rows, &here, i, &mut kept);
            self.put(ctx, blob, win, pick(&rows, &kept), None, &mut sum)?;
        }
        let named: Vec<String> = sum.out.conflicts.iter().take(20).map(|&p| read(ctx.host, |g| super::hex_of(g, p))).collect();
        Ok(json!({"positions": sum.positions, "settled": sum.settled, "listed": rows.len(), "winner_positions": winner_rows,
                  "complete": complete, "created": sum.out.created, "closed": sum.out.closed, "improved": sum.out.improved,
                  "lines": from.len(), "conflicts": sum.out.conflicts.len(), "conflict_keys": named}))
    }

    /// Writes rows of a proof, children before parents.  `root`: the last is
    /// the proof's own position (its `root_margin`).
    fn put(&self, ctx: &Ctx, blob: BlobRef, win: Status, rows: Vec<ProofRow>, root: Option<bool>, all: &mut Sum) -> Result<(), Stop> {
        // Most of them are solved, often all but a few: only the rest goes to
        // the writer, and the proof's own position always.
        let mut there: Vec<Option<PosId>> = Vec::with_capacity(rows.len());
        for part in rows.chunks(LOOK) {
            if ctx.stopping() {
                return Err(Stop::Now("stopping".into()));
            }
            there.extend(read(ctx.host, |g| {
                let id = |r: &ProofRow| g.lookup(&r.new.key.fingerprint()).filter(|p| settled(g, win, r, *p));
                part.iter().map(id).collect::<Vec<_>>()
            }));
        }
        if let Some(own) = there.last_mut().filter(|_| root.is_some()) {
            *own = None;
        }
        let root_margin = root.unwrap_or(false);
        let (rows, mut ids) = settled_first(rows, &there);
        all.settled += ids.len();
        let rows = Arc::new(Rows(rows));
        let sum = &mut all.out;
        while ids.len() < rows.0.len() {
            let from = ids.len();
            let to = (from + self.cfg.part).min(rows.0.len());
            let mut known: Vec<(u32, PosId)> = rows.0[from..to]
                .iter()
                .flat_map(|r| r.next.iter().map(|(_, j)| *j))
                .filter(|j| (*j as usize) < from)
                .map(|j| (j, ids[j as usize]))
                .collect();
            known.sort_unstable();
            known.dedup();
            let part = Part { win, rows: rows.clone(), from, to, known, proof: blob, climbs: self.cfg.climbs, root_margin };
            let out = match ctx.submit(MaintInput::ProofRows { now: ctx.host.now_ms(), part }).map_err(Stop::Now)? {
                MaintOutput::ProofRows(o) => o,
                other => return Err(Stop::Now(format!("unexpected output {other:?}"))),
            };
            if out.ids.is_empty() && !out.against {
                return Err(Stop::Now("the writer took no row".into()));
            }
            ctx.metrics.written.inc(out.created + out.closed + out.improved);
            sum.created += out.created;
            sum.closed += out.closed;
            sum.improved += out.improved;
            sum.conflicts.extend(out.conflicts);
            ids.extend(out.ids);
            if out.against {
                break;
            }
        }
        if ids.len() < rows.0.len() {
            let named: Vec<String> = sum.conflicts.iter().take(20).map(|&p| read(ctx.host, |g| super::hex_of(g, p))).collect();
            return Err(Stop::Never(json!({"error": "the tree got another proven result", "written": ids.len(),
                                          "conflicts": sum.conflicts.len(), "conflict_keys": named})));
        }
        all.positions += rows.0.len();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The proof of a person with 3 million positions waits for room, and no
    /// other large one goes before it meanwhile; the small ones do.
    #[test]
    fn no_large_proof_passes_the_first_one() {
        let mut book = Book::default();
        let sizes = [(1, 1_500_000, "worker"), (2, 200_000, "worker"), (3, 3_000_000, "person"), (4, 50, "worker"), (5, 60, "operator")];
        for (b, positions, source) in sizes {
            let mut payload = json!({"positions": positions});
            if source != "person" {
                payload["source"] = json!(source);
            }
            book.waiting.push((b, LoggedEvent { id: b as i64, ts: 0, payload }));
        }
        let mut next = |done: Option<u64>| {
            if let Some(b) = done {
                book.busy.remove(&b);
                book.waiting.retain(|(w, _)| *w != b);
            }
            let b = book.next(5).map(|(b, e)| (b, size(&e.payload)));
            b.map(|(b, n)| (book.busy.insert(b, n), b).1)
        };
        // The person's first, then whatever fits with it, in turn.
        assert_eq!([next(None), next(None), next(None), next(None)], [Some(3), Some(4), Some(5), None]);
        assert_eq!([next(Some(3)), next(None), next(None)], [Some(1), Some(2), None]);

        // The worker's came first and is being written: the person's waits,
        // and the other large one too.
        let event = |b: i64, n: u64, source: Value| LoggedEvent { id: b, ts: 0, payload: json!({"positions": n, "source": source}) };
        let mut book = Book { busy: HashMap::from([(1, 1_500_000)]), ..Default::default() };
        book.waiting.push((2, event(2, 200_000, json!("worker"))));
        book.waiting.push((3, event(3, 3_000_000, Value::Null)));
        assert!(book.next(5).is_none());
        book.waiting.push((4, event(4, 50, json!("operator"))));
        assert_eq!(book.next(5).unwrap().0, 4);
        book.busy.clear();
        assert_eq!(book.next(5).unwrap().0, 3);
    }
}
