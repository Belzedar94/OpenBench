//! The positions of a checked provari proof (`docs/FORMAT.md` of provari
//! 0.10.0, format versions 2 and 3, atomic only).
//!
//! `provari check` says that a proof holds and how many positions it has, not
//! which ones.  A proof holds only the winner's moves, as indices in an order
//! that depends on the position, so listing its positions means walking it
//! again.  [`walk`] does that with the checker's own rules, in the same order,
//! and refuses a file it does not read to the last index with the length of
//! its header.  It is no replacement for the check: call it on a proof that
//! provari accepted.
//!
//! Version 3 takes a position and its mirror image as one, and without pawns
//! and castling rights all eight ways to turn it ([`Turned`]).  A listing has
//! the positions as the lines meet them, each on its own.
//!
//! [`Walked::list`] then gives the positions from the root down, breadth
//! first, up to a number of positions with the winner to move, and
//! [`Walked::see`] what the proof plays from one of them.

use shakmaty::fen::Fen;
use shakmaty::san::SanPlus;
use shakmaty::variant::Atomic;
use shakmaty::{CastlingMode, Color, EnPassantMode, KnownOutcome, Move, MoveList, Outcome, Position, PositionError, Role, Setup, Square};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;

pub mod pack;

/// The format's last 50-move counter of an open position.
pub const LAST_COUNTER: u32 = 99;
/// Winner moves a proof may be long, as the checker's own limit on depth.
const MOST_MOVES: u32 = 10_000;
/// The walk recurses once a ply.
const STACK: usize = 512 << 20;

/// How the error of a walk begins when the tables do not answer (a missing or
/// unreadable file, not a fault of the proof).
pub const NO_VERDICT: &str = "no tablebase verdict for";

/// A tablebase verdict for the side to move (`Tablebases::probe_wdl`), by
/// FEN and the most pieces the proof allows.
pub type Probe<'a> = &'a (dyn Fn(&str, usize) -> Option<i32> + Sync);

/// How a position with the winner to move is won.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum How {
    /// The tablebases say so.
    Table = 0,
    /// The move ends the game.
    AtOnce = 1,
    /// The move is a check, and every reply loses at once.
    InTwo = 2,
    /// The proof goes on after the move.
    Move = 3,
}

/// What the proof says of one position with the winner to move.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    /// Winner moves to the end, at most (0 at a tablebase win).
    pub length: u32,
    /// The 50-move counter up to which this holds.
    pub holds: u32,
    pub how: How,
    /// The winner's move (`None` at a tablebase win).
    pub mv: Option<Move>,
}

/// A walked proof.
pub struct Walked {
    root: Atomic,
    pub attacker_white: bool,
    /// The header's length and tablebase pieces.
    pub moves: u32,
    pub tablebases: usize,
    /// Positions proved, a position met with two counters counted twice, as
    /// the checker's `won_positions` counts them.
    pub won: u64,
    images: bool,
    proven: HashMap<Setup, Step>,
}

/// One listed position.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    /// Canonical, as the tree keys it (no counters).
    pub fen: String,
    /// The proof's word on it; `None` with the loser to move.
    pub step: Option<Step>,
    /// The proof's moves out of it with the row they reach.
    pub next: Vec<(String, usize)>,
}

/// The positions of a proof from its root down.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Listing {
    pub rows: Vec<Row>,
    /// Rows with the winner to move.
    pub winner_rows: usize,
    /// Every position of the proof is listed.
    pub complete: bool,
}

/// What a proof plays from one position ([`Walked::see`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Seen {
    pub winner_to_move: bool,
    /// Winner moves to the end of the proof, at most.
    pub length: u32,
    /// The 50-move counter up to which this holds.
    pub holds: u32,
    /// The tablebases decide this position: the proof ends here.
    pub table: bool,
    /// The winner's move, or every reply, the longest first.  None where the
    /// proof ends.
    pub moves: Vec<Played>,
}

/// One move of [`Seen`].
#[derive(Clone, Debug, PartialEq)]
pub struct Played {
    pub uci: String,
    pub san: String,
    /// The position after it, with its counters.
    pub fen: String,
    /// Winner moves to the end after it.
    pub length: u32,
}

struct Header {
    root: String,
    attacker: Color,
    tablebases: usize,
    moves: u32,
    positions: usize,
    /// Version 3: the images of a position count as one.
    images: bool,
}

fn header(line: &[u8]) -> Result<Header, String> {
    let head: serde_json::Value = serde_json::from_slice(line).map_err(|e| format!("not a proof: {e}"))?;
    let images = match head["provari"].as_u64() {
        Some(2) => false,
        Some(3) => true,
        _ => return Err("not a proof of format version 2 or 3".into()),
    };
    if head["variant"] != "atomic" {
        return Err("not an atomic proof".into());
    }
    let number = |key: &str| head[key].as_u64().ok_or(format!("a bad {key}"));
    let root = head["root"].as_str().ok_or("a bad root")?.to_owned();
    let to_move = if root.split(' ').nth(1) == Some("b") { Color::Black } else { Color::White };
    let attacker = match head.get("attacker").map(|a| a.as_str()) {
        None => to_move,
        Some(Some("white")) => Color::White,
        Some(Some("black")) => Color::Black,
        Some(_) => return Err("a bad attacker".into()),
    };
    let moves = u32::try_from(number("moves")?).ok().filter(|m| *m <= MOST_MOVES).ok_or("too many moves")?;
    Ok(Header { root, attacker, tablebases: number("tablebases")? as usize, moves, positions: number("positions")? as usize, images })
}

/// The pieces of the tablebases a proof stands on (0: none, or no proof).
pub fn tablebases(bytes: &[u8]) -> usize {
    bytes.iter().position(|b| *b == b'\n').and_then(|end| header(&bytes[..end]).ok()).map_or(0, |h| h.tablebases)
}

/// The header and the written indices.
fn decode(bytes: &[u8], most: usize) -> Result<(Header, Vec<u32>), String> {
    let end = bytes.iter().position(|b| *b == b'\n').ok_or("not a proof: no header line")?;
    let h = header(&bytes[..end])?;
    if h.positions > most {
        return Err(format!("more than {most} moves written"));
    }
    let damaged = |e: String| format!("a damaged proof: {e}");
    let frame = ruzstd::decoding::StreamingDecoder::new(&bytes[end + 1..]).map_err(|e| damaged(e.to_string()))?;
    let mut body = Vec::new();
    frame.take(h.positions as u64 * 5 + 1).read_to_end(&mut body).map_err(|e| damaged(e.to_string()))?;
    let mut indices = Vec::with_capacity(h.positions.min(body.len()));
    let (mut value, mut shift) = (0u32, 0);
    for b in body {
        value |= u32::from(b & 127).checked_shl(shift).ok_or("a damaged proof: a move too large")?;
        if b < 128 {
            indices.push(value);
            (value, shift) = (0, 0);
        } else {
            shift += 7;
        }
    }
    if shift > 0 || indices.len() != h.positions {
        return Err(damaged("its moves do not match its header".into()));
    }
    Ok((h, indices))
}

/// A position without its counters, the en passant square only where a
/// capture is legal: what the format compares.
fn place(pos: &Atomic) -> Setup {
    let mut setup = pos.to_setup(EnPassantMode::Legal);
    setup.halfmoves = 0;
    setup.fullmoves = std::num::NonZeroU32::MIN;
    setup
}

/// One of the eight ways to turn a board: left for right, then upside down,
/// then along the long diagonal, a bit each.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Turned(u8);

impl Turned {
    fn square(self, mut sq: Square) -> Square {
        if self.0 & 1 != 0 {
            sq = sq.flip_horizontal();
        }
        if self.0 & 2 != 0 {
            sq = sq.flip_vertical();
        }
        if self.0 & 4 != 0 { sq.flip_diagonal() } else { sq }
    }

    /// The square that [`Turned::square`] took there.
    fn back(self, mut sq: Square) -> Square {
        if self.0 & 4 != 0 {
            sq = sq.flip_diagonal();
        }
        if self.0 & 2 != 0 {
            sq = sq.flip_vertical();
        }
        if self.0 & 1 != 0 { sq.flip_horizontal() } else { sq }
    }

    fn setup(self, mut s: Setup) -> Setup {
        if self.0 & 1 != 0 {
            s.board.flip_horizontal();
        }
        if self.0 & 2 != 0 {
            s.board.flip_vertical();
        }
        if self.0 & 4 != 0 {
            s.board.flip_diagonal();
        }
        s.ep_square = s.ep_square.map(|sq| self.square(sq));
        s
    }
}

/// A move with its squares somewhere else.  No position with castling rights
/// is ever turned, so castling stays as it is.
fn moved(m: Move, to: impl Fn(Square) -> Square) -> Move {
    match m {
        Move::Normal { role, from, capture, to: at, promotion } => Move::Normal { role, from: to(from), capture, to: to(at), promotion },
        Move::EnPassant { from, to: at } => Move::EnPassant { from: to(from), to: to(at) },
        other => other,
    }
}

/// What a walk knows a position by, and how the position was turned for it.
fn known_by(pos: &Atomic, images: bool) -> (Setup, Turned) {
    normal(place(pos), images)
}

/// The same for a [`place`].
fn normal(place: Setup, images: bool) -> (Setup, Turned) {
    let ways = match images {
        false => 1,
        true if place.castling_rights.any() => 1,
        true if place.board.pawns().any() => 2,
        true => 8,
    };
    let order = |s: &Setup| {
        let b = &s.board;
        (Role::ALL.map(|r| u64::from(b.by_role(r))), u64::from(b.white()), s.ep_square)
    };
    (0..ways).map(Turned).map(|t| (t.setup(place.clone()), t)).min_by_key(|(s, _)| order(s)).expect("the position itself")
}

fn position(fen: &str) -> Option<Atomic> {
    let fen: Fen = fen.parse().ok()?;
    fen.into_position(CastlingMode::Standard).or_else(PositionError::ignore_too_much_material).ok()
}

fn show(pos: &Atomic) -> String {
    Fen::from_position(pos, EnPassantMode::Legal).to_string()
}

/// A move's square number: the square it leaves, the square it reaches (the
/// rook's, castling), its promotion.
fn number(m: Move) -> u32 {
    let from = m.from().map_or(64, |sq| sq as u32);
    (from * 64 + m.to() as u32) * 8 + m.promotion().map_or(0, |r| r as u32 - 1)
}

fn after(pos: &Atomic, m: Move) -> Atomic {
    let mut next = pos.clone();
    next.play_unchecked(m);
    next
}

fn in_order(pos: &Atomic) -> MoveList {
    let mut moves = pos.legal_moves();
    moves.sort_unstable_by_key(|&m| number(m));
    moves
}

#[derive(PartialEq, Eq)]
enum Game {
    Open,
    Won(Color),
    Drawn,
}

fn game(pos: &Atomic, moves: usize) -> Game {
    match pos.variant_outcome() {
        Outcome::Known(KnownOutcome::Decisive { winner }) => Game::Won(winner),
        Outcome::Known(KnownOutcome::Draw) => Game::Drawn,
        Outcome::Unknown if moves > 0 => Game::Open,
        Outcome::Unknown if pos.is_check() => Game::Won(!pos.turn()),
        Outcome::Unknown => Game::Drawn,
    }
}

type Found = (u32, u32);

struct Walker<'a> {
    attacker: Color,
    probe: Option<Probe<'a>>,
    pieces: usize,
    images: bool,
    indices: &'a [u32],
    read: usize,
    /// Every counter a position was proven at, with what held there.
    proven: HashMap<Setup, Vec<(u32, Step)>>,
    line: HashSet<Setup>,
    won: u64,
    most: u64,
}

/// The counter up to which a proof holds through a move to `next`.
fn through(next: &Atomic, holds: u32) -> u32 {
    if next.halfmoves() == 0 { LAST_COUNTER } else { holds.saturating_sub(1) }
}

/// Did the move to `next` win the game for `winner`?
fn won_at_once(winner: Color, next: &Atomic, check: bool) -> bool {
    // Only a check mates: the replies of other positions are not listed.
    let moves = if check { next.legal_moves().len() } else { 1 };
    game(next, moves) == Game::Won(winner)
}

impl Walker<'_> {
    fn won_at_once(&self, next: &Atomic, check: bool) -> bool {
        won_at_once(self.attacker, next, check)
    }

    fn open(&self, pos: &Atomic, moves: usize) -> bool {
        game(pos, moves) == Game::Open && pos.halfmoves() <= LAST_COUNTER
    }

    /// The tables' word where the proof lets them decide.
    fn verdict(&self, pos: &Atomic) -> Result<Option<i32>, String> {
        if self.pieces == 0 || pos.halfmoves() != 0 || pos.castles().any() || pos.board().occupied().count() > self.pieces {
            return Ok(None);
        }
        let fen = show(pos);
        let probe = self.probe.ok_or("the proof needs tablebases")?;
        probe(&fen, self.pieces).map(Some).ok_or(format!("{NO_VERDICT} {fen}"))
    }

    fn attacks(&mut self, pos: &Atomic, budget: u32) -> Result<Found, String> {
        let legal = pos.legal_moves();
        if game(pos, legal.len()) != Game::Open {
            return Err(format!("{}: the game ends before the win", show(pos)));
        }
        let counter = pos.halfmoves();
        if counter > LAST_COUNTER {
            return Err(format!("{}: past the 50-move limit", show(pos)));
        }
        let (place, turned) = known_by(pos, self.images);
        // Version 2 takes a win up to the counter it was met at, the first of
        // the shortest; version 3 as far as it holds, the one that holds
        // furthest.
        let known = self.proven.get(&place).and_then(|at| {
            let fits = at.iter().filter(|(c, s)| if self.images { s.holds } else { *c } >= counter && s.length <= budget);
            let best = fits.min_by_key(|(_, s)| (s.length, Reverse(if self.images { s.holds } else { 0 })));
            best.map(|(_, s)| (s.length, s.holds))
        });
        if let Some(found) = known {
            return Ok(found);
        }
        if self.won >= self.most {
            return Err(format!("more than {} positions", self.most));
        }
        // The writers of version 2 never came back to a position.
        if !self.images && !self.line.insert(place.clone()) {
            return Err(format!("{}: a line repeats it", show(pos)));
        }
        let mut step = self.proves(pos, legal, budget)?;
        self.line.remove(&place);
        step.mv = step.mv.map(|m| moved(m, |sq| turned.square(sq)));
        self.won += 1;
        self.proven.entry(place).or_default().push((counter, step));
        Ok((step.length, step.holds))
    }

    fn proves(&mut self, pos: &Atomic, legal: MoveList, budget: u32) -> Result<Step, String> {
        if self.verdict(pos)? == Some(2) {
            return Ok(Step { length: 0, holds: 0, how: How::Table, mv: None });
        }
        if budget == 0 {
            return Err(format!("{}: its line has no move left", show(pos)));
        }
        let mut moves = Vec::with_capacity(legal.len());
        for m in legal {
            let next = after(pos, m);
            let check = next.is_check();
            if self.won_at_once(&next, check) {
                return Ok(Step { length: 1, holds: LAST_COUNTER, how: How::AtOnce, mv: Some(m) });
            }
            moves.push((!check, number(m), m, next));
        }
        // The checks first, each group by square number.
        moves.sort_unstable_by_key(|(quiet, number, ..)| (*quiet, *number));
        for (_, _, m, next) in moves.iter().take_while(|(quiet, ..)| !quiet) {
            if let Some((length, holds)) = self.wins_in_two(next)?
                && length <= budget
            {
                return Ok(Step { length, holds: through(next, holds), how: How::InTwo, mv: Some(*m) });
            }
        }
        let index = if moves.len() == 1 {
            0
        } else {
            self.read += 1;
            *self.indices.get(self.read - 1).ok_or("the proof's moves run out")? as usize
        };
        if index >= moves.len() {
            return Err(format!("{}: move {index} of {}", show(pos), moves.len()));
        }
        let (_, _, m, next) = moves.swap_remove(index);
        drop(moves);
        let (length, holds) = self.defends(&next, budget - 1)?;
        Ok(Step { length: 1 + length, holds: through(&next, holds), how: How::Move, mv: Some(m) })
    }

    /// The check reaching `pos` leaves the defender lost whatever it plays.
    fn wins_in_two(&self, pos: &Atomic) -> Result<Option<Found>, String> {
        let replies = pos.legal_moves();
        if !self.open(pos, replies.len()) {
            return Ok(None);
        }
        if self.verdict(pos)? == Some(-2) {
            return Ok(Some((1, 0)));
        }
        let (mut longest, mut holds) = (0, LAST_COUNTER);
        for reply in replies {
            let next = after(pos, reply);
            let answers = next.legal_moves();
            if !self.open(&next, answers.len()) {
                return Ok(None);
            }
            if self.verdict(&next)? == Some(2) {
                continue;
            }
            let wins = answers.iter().any(|&m| {
                let last = after(&next, m);
                self.won_at_once(&last, last.is_check())
            });
            if !wins {
                return Ok(None);
            }
            longest = 1;
            holds = holds.min(through(&next, LAST_COUNTER));
        }
        Ok(Some((1 + longest, holds)))
    }

    fn defends(&mut self, pos: &Atomic, budget: u32) -> Result<Found, String> {
        let replies = in_order(pos);
        match game(pos, replies.len()) {
            Game::Won(winner) if winner == self.attacker => return Ok((0, LAST_COUNTER)),
            Game::Open => {}
            _ => return Err(format!("{}: the game ends without the win", show(pos))),
        }
        if pos.halfmoves() > LAST_COUNTER {
            return Err(format!("{}: past the 50-move limit", show(pos)));
        }
        if self.verdict(pos)? == Some(-2) {
            return Ok((0, 0));
        }
        let place = place(pos);
        if !self.images && !self.line.insert(place.clone()) {
            return Err(format!("{}: a line repeats it", show(pos)));
        }
        let (mut longest, mut holds) = (0, LAST_COUNTER);
        for reply in replies {
            let next = after(pos, reply);
            let (length, held) = self.attacks(&next, budget)?;
            longest = longest.max(length);
            holds = holds.min(through(&next, held));
        }
        self.line.remove(&place);
        Ok((longest, holds))
    }
}

/// Walk a proof provari accepted.  `most` bounds the winner's positions.
pub fn walk(bytes: &[u8], probe: Option<Probe>, most: usize) -> Result<Walked, String> {
    let (h, indices) = decode(bytes, most)?;
    let fen: Fen = h.root.parse().map_err(|e| format!("a bad root: {e}"))?;
    let root: Atomic = fen
        .into_position(CastlingMode::Standard)
        .or_else(PositionError::ignore_too_much_material)
        .map_err(|e| format!("a bad root: {e}"))?;
    let mut w = Walker {
        attacker: h.attacker,
        probe,
        pieces: h.tablebases,
        images: h.images,
        indices: &indices,
        read: 0,
        proven: HashMap::new(),
        line: HashSet::new(),
        won: 0,
        most: most as u64,
    };
    let run = || {
        let (length, _) = if root.turn() == h.attacker { w.attacks(&root, h.moves)? } else { w.defends(&root, h.moves)? };
        if w.read != indices.len() {
            return Err(format!("the walk reads {} of the {} moves written", w.read, indices.len()));
        }
        if length != h.moves {
            return Err(format!("the proof's length is {length}, not the header's {}", h.moves));
        }
        Ok((w.won, std::mem::take(&mut w.proven)))
    };
    let (won, proven) = std::thread::scope(|s| {
        let t = std::thread::Builder::new().name("provari-walk".into()).stack_size(STACK).spawn_scoped(s, run);
        t.map_err(|e| e.to_string())?.join().map_err(|_| "the walk panicked".to_string())?
    })?;
    // A position met twice: the shortest win.  The lengths then fall along
    // every listed line, so the listing has no loop.
    let proven = proven
        .into_iter()
        .filter_map(|(p, at)| Some((p, at.into_iter().map(|(_, s)| s).min_by_key(|s| (s.length, LAST_COUNTER.saturating_sub(s.holds)))?)))
        .collect();
    Ok(Walked { root, attacker_white: h.attacker == Color::White, moves: h.moves, tablebases: h.tablebases, won, images: h.images, proven })
}

impl Walked {
    /// What the proof says of a position with the winner to move, its move as
    /// the position stands.
    fn step(&self, pos: &Atomic) -> Option<Step> {
        let (key, turned) = known_by(pos, self.images);
        let s = self.proven.get(&key)?;
        Some(Step { mv: s.mv.map(|m| moved(m, |sq| turned.back(sq))), ..*s })
    }

    /// The position the proof is of.
    pub fn root_fen(&self) -> String {
        show(&self.root)
    }

    fn attacker(&self) -> Color {
        if self.attacker_white { Color::White } else { Color::Black }
    }

    /// What the proof plays from a position: the winner's move, or every
    /// reply with the moves that are left after it.  `None` for a position it
    /// says nothing of.
    pub fn see(&self, fen: &str) -> Option<Seen> {
        Book { attacker: self.attacker(), tablebases: self.tablebases, step: &|p| self.step(p) }.see(&position(fen)?)
    }

    /// Distinct positions with the winner to move; images count as one in
    /// version 3.
    pub fn distinct(&self) -> usize {
        self.proven.len()
    }

    /// The proof's positions from the root down, breadth first, with at most
    /// `most` positions with the winner to move.  A move of the winner is
    /// followed only when every reply to it fits, so a listed position with
    /// the loser to move always has all of its replies.
    pub fn list(&self, most: usize) -> Listing {
        let mut l =
            Lister { walked: self, at: HashMap::new(), queue: VecDeque::new(), out: Listing { complete: true, ..Listing::default() } };
        if self.root.turn() == self.attacker() {
            l.winner(self.root.clone());
        } else {
            l.loser(&self.root);
        }
        while let Some((pos, i)) = l.queue.pop_front() {
            let Some(Step { how: How::Move, mv: Some(m), .. }) = l.out.rows[i].step else { continue };
            let next = after(&pos, m);
            let j = match l.at.get(&place(&next)) {
                Some(&j) => j,
                None => {
                    let new: HashSet<Setup> =
                        next.legal_moves().into_iter().map(|r| place(&after(&next, r))).filter(|p| !l.at.contains_key(p)).collect();
                    if l.out.winner_rows + new.len() > most {
                        l.out.complete = false;
                        continue;
                    }
                    l.loser(&next)
                }
            };
            l.out.rows[i].next.push((uci(m), j));
        }
        l.out
    }
}

/// The steps of a proof, in memory or in a file.
struct Book<'a> {
    attacker: Color,
    tablebases: usize,
    step: &'a dyn Fn(&Atomic) -> Option<Step>,
}

impl Book<'_> {
    /// The step of a position with the winner to move that a line of the
    /// proof can reach: also the wins at once, which a proof does not write
    /// down below a check that wins in two.
    fn wins(&self, pos: &Atomic) -> Option<Step> {
        (self.step)(pos).or_else(|| {
            let ends = |m: &Move| {
                let next = after(pos, *m);
                let check = next.is_check();
                won_at_once(self.attacker, &next, check)
            };
            let mv = in_order(pos).into_iter().find(ends)?;
            Some(Step { length: 1, holds: LAST_COUNTER, how: How::AtOnce, mv: Some(mv) })
        })
    }

    fn see(&self, pos: &Atomic) -> Option<Seen> {
        let played = |m: Move, length: u32| {
            let next = after(pos, m);
            Played { uci: uci(m), san: SanPlus::from_move(pos.clone(), m).to_string(), fen: show(&next), length }
        };
        if pos.turn() == self.attacker {
            let step = self.wins(pos)?;
            let moves = step.mv.map(|m| played(m, step.length - 1)).into_iter().collect();
            return Some(Seen { winner_to_move: true, length: step.length, holds: step.holds, table: step.how == How::Table, moves });
        }
        let replies = in_order(pos);
        let seen = |length, holds, table, moves| Some(Seen { winner_to_move: false, length, holds, table, moves });
        if game(pos, replies.len()) == Game::Won(self.attacker) {
            return seen(0, LAST_COUNTER, false, Vec::new());
        }
        let mut holds = LAST_COUNTER;
        let mut reply = |m: Move| {
            let next = after(pos, m);
            let step = self.wins(&next)?;
            holds = holds.min(through(&next, step.holds));
            Some(played(m, step.length))
        };
        let left: Option<Vec<Played>> = replies.into_iter().map(&mut reply).collect();
        match left {
            Some(mut moves) if !moves.is_empty() => {
                moves.sort_by_key(|p| Reverse(p.length));
                seen(moves[0].length, holds, false, moves)
            }
            // A line ends in the tables with either side to move.
            _ if pos.board().occupied().count() <= self.tablebases && !pos.castles().any() => seen(0, 0, true, Vec::new()),
            _ => None,
        }
    }
}

/// A move as the tree writes it.
pub fn uci(m: Move) -> String {
    m.to_uci(CastlingMode::Standard).to_string()
}

struct Lister<'a> {
    walked: &'a Walked,
    at: HashMap<Setup, usize>,
    queue: VecDeque<(Atomic, usize)>,
    out: Listing,
}

impl Lister<'_> {
    fn row(&mut self, pos: &Atomic, key: Setup, step: Option<Step>) -> usize {
        self.out.rows.push(Row { fen: av2_chess::canonical_fen(&show(pos)), step, next: Vec::new() });
        self.at.insert(key, self.out.rows.len() - 1);
        self.out.rows.len() - 1
    }

    /// A position with the winner to move, queued for its own move.
    fn winner(&mut self, pos: Atomic) -> usize {
        let key = place(&pos);
        if let Some(&i) = self.at.get(&key) {
            return i;
        }
        let step = self.walked.step(&pos);
        let i = self.row(&pos, key, step);
        self.out.winner_rows += 1;
        self.queue.push_back((pos, i));
        i
    }

    /// A position with the loser to move, with all of its replies.  It has
    /// none where the tablebases ended the line.
    fn loser(&mut self, pos: &Atomic) -> usize {
        let i = self.row(pos, place(pos), None);
        let replies: Vec<(Move, Atomic)> = in_order(pos).into_iter().map(|m| (m, after(pos, m))).collect();
        if replies.iter().all(|(_, next)| self.walked.step(next).is_some()) {
            for (m, next) in replies {
                let j = self.winner(next);
                self.out.rows[i].next.push((uci(m), j));
            }
        }
        i
    }
}
