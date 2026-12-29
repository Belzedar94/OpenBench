//! Moves to mate for the atomic endings of 3 and 4 men (jean, 27-Dec-2026).
//!
//! The Syzygy tables say who wins, not how long it takes.  These tables hold
//! the length: one byte a position, `0` a draw, `n + 1` a mate in `n` plies
//! (odd `n`: the side to move wins), [`ILLEGAL`] no position.  They are made
//! by retrograde analysis with this module's own moves, and `av2-dtm` compares
//! every position with Syzygy and a sample with shakmaty's moves.
//!
//! The length counts no 50-move rule, as Syzygy's sign does not either.  A
//! position with a castling right or an en passant square is not in a table.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering::Relaxed};

pub const ILLEGAL: u8 = 255;
const LONGEST: u8 = 253;

pub const P: u8 = 0;
pub const N: u8 = 1;
pub const B: u8 = 2;
pub const R: u8 = 3;
pub const Q: u8 = 4;
pub const K: u8 = 5;
const LETTERS: &[u8; 6] = b"PNBRQK";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Man {
    pub black: bool,
    pub kind: u8,
    pub at: u8,
}

/// A position of at most `M` men: the white king, the black king, the rest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pos<const M: usize = 4> {
    pub men: [Man; M],
    pub n: usize,
    pub black: bool,
}

/// White's men besides the king and Black's, strongest first.
pub type Class = (Vec<u8>, Vec<u8>);

pub fn name(c: &Class) -> String {
    let side = |v: &[u8]| v.iter().map(|k| LETTERS[*k as usize] as char).collect::<String>();
    format!("K{}vK{}", side(&c.0), side(&c.1))
}

/// Every class of `men` men, with White the stronger side.
pub fn classes(men: usize) -> Vec<Class> {
    let mut out = Vec::new();
    match men {
        3 => out.extend((P..K).map(|a| (vec![a], vec![]))),
        4 => {
            for a in P..K {
                for b in P..=a {
                    out.push((vec![a, b], vec![]));
                    out.push((vec![a], vec![b]));
                }
            }
        }
        _ => {}
    }
    // A capture has fewer men, a promotion fewer pawns.
    out.sort_by_key(|c| c.0.iter().chain(&c.1).filter(|k| **k == P).count());
    out
}

const fn steps(d: &[(i32, i32)]) -> [u64; 64] {
    let mut t = [0u64; 64];
    let mut s = 0;
    while s < 64 {
        let mut i = 0;
        while i < d.len() {
            let (f, r) = (s as i32 % 8 + d[i].0, s as i32 / 8 + d[i].1);
            if f >= 0 && f < 8 && r >= 0 && r < 8 {
                t[s] |= 1 << (r * 8 + f);
            }
            i += 1;
        }
        s += 1;
    }
    t
}
static NEAR: [u64; 64] = steps(&[(1, 0), (1, 1), (0, 1), (-1, 1), (-1, 0), (-1, -1), (0, -1), (1, -1)]);
static JUMP: [u64; 64] = steps(&[(1, 2), (2, 1), (2, -1), (1, -2), (-1, -2), (-2, -1), (-2, 1), (-1, 2)]);
static PAWN: [[u64; 64]; 2] = [steps(&[(1, 1), (-1, 1)]), steps(&[(1, -1), (-1, -1)])];
const LINES: [(i32, i32); 8] = [(1, 0), (0, 1), (-1, 0), (0, -1), (1, 1), (-1, 1), (-1, -1), (1, -1)];

fn bit(s: u8) -> u64 {
    1 << s
}

/// The squares a man of `kind` reaches from `at` (a pawn: what it attacks).
pub(crate) fn reach(kind: u8, black: bool, at: u8, occ: u64) -> u64 {
    let lines = match kind {
        P => return PAWN[black as usize][at as usize],
        N => return JUMP[at as usize],
        K => return NEAR[at as usize],
        B => &LINES[4..],
        R => &LINES[..4],
        _ => &LINES[..],
    };
    let mut out = 0;
    for (df, dr) in lines {
        let (mut f, mut r) = (at as i32 % 8 + df, at as i32 / 8 + dr);
        while (0..8).contains(&f) && (0..8).contains(&r) {
            let s = bit((r * 8 + f) as u8);
            out |= s;
            if occ & s != 0 {
                break;
            }
            (f, r) = (f + df, r + dr);
        }
    }
    out
}

pub(crate) fn squares(mut b: u64) -> impl Iterator<Item = u8> {
    std::iter::from_fn(move || {
        let s = (b != 0).then(|| b.trailing_zeros() as u8)?;
        b &= b - 1;
        Some(s)
    })
}

/// What a move leads to.
pub(crate) enum Next<const M: usize = 4> {
    /// The other king is gone.
    Won,
    /// A position, and the square a pawn has just passed over.
    To(Pos<M>, Option<u8>),
}

impl<const M: usize> Pos<M> {
    pub(crate) fn men(&self) -> &[Man] {
        &self.men[..self.n]
    }
    pub(crate) fn occ(&self) -> u64 {
        self.men().iter().fold(0, |o, m| o | bit(m.at))
    }
    /// Kings side by side give no check: the capture would take both.
    pub(crate) fn in_check(&self, black: bool) -> bool {
        let (k, other) = (self.men[black as usize].at, self.men[!black as usize].at);
        NEAR[k as usize] & bit(other) == 0
            && self.men()[2..].iter().any(|m| m.black != black && reach(m.kind, m.black, m.at, self.occ()) & bit(k) != 0)
    }
    /// The men on distinct squares, no pawn on an end rank, and the side that
    /// has just moved not in check.
    pub fn legal(&self) -> bool {
        self.occ().count_ones() as usize == self.n
            && self.men().iter().all(|m| m.kind != P || (8..56).contains(&m.at))
            && !self.in_check(!self.black)
    }
    /// Man `i` takes man `j` (which may stand beside `to`: en passant).
    fn take(&self, i: usize, j: usize, to: u8) -> Option<Next<M>> {
        let gone = |k: usize| k == i || k == j || (self.men[k].kind != P && NEAR[to as usize] & bit(self.men[k].at) != 0);
        if gone(self.black as usize) {
            return None;
        }
        if gone(!self.black as usize) {
            return Some(Next::Won);
        }
        let mut p = Pos { men: [Man::default(); M], n: 0, black: !self.black };
        for k in (0..self.n).filter(|k| !gone(*k)) {
            p.men[p.n] = self.men[k];
            p.n += 1;
        }
        (!p.in_check(self.black)).then_some(Next::To(p, None))
    }
    /// Every legal move.
    pub(crate) fn each(&self, mut f: impl FnMut(Next<M>)) {
        self.each_while(true, |n| {
            f(n);
            true
        });
    }
    /// The legal moves until `f` says `false`; without `quiet` only the
    /// captures and the pawn moves.
    pub(crate) fn each_while(&self, quiet: bool, mut f: impl FnMut(Next<M>) -> bool) {
        let occ = self.occ();
        for (i, m) in self.men().iter().enumerate().filter(|(_, m)| m.black == self.black) {
            if m.kind == K && !quiet {
                continue;
            }
            let mut go = |to: u8, kind: u8, over: Option<u8>| {
                let mut p = Pos { black: !self.black, ..*self };
                p.men[i] = Man { at: to, kind, ..*m };
                p.in_check(self.black) || f(Next::To(p, over))
            };
            let to = reach(m.kind, m.black, m.at, occ);
            if m.kind == P {
                let on = |s: u8| if m.black { s - 8 } else { s + 8 };
                let one = on(m.at);
                if occ & bit(one) == 0 {
                    if (8..56).contains(&one) {
                        let two = m.at / 8 == if m.black { 6 } else { 1 } && occ & bit(on(one)) == 0;
                        if !go(one, P, None) || two && !go(on(one), P, Some(one)) {
                            return;
                        }
                    } else if !(N..K).rev().all(|k| go(one, k, None)) {
                        return;
                    }
                }
            } else if quiet && !squares(to & !occ).all(|s| go(s, m.kind, None)) {
                return;
            }
            if m.kind != K {
                for s in squares(to & occ) {
                    let j = self.men().iter().position(|o| o.at == s).unwrap_or(i);
                    if self.men[j].black != self.black && !self.take(i, j, s).is_none_or(&mut f) {
                        return;
                    }
                }
            }
        }
    }
    /// The en passant captures over `over`.
    pub(crate) fn each_passing(&self, over: u8, mut f: impl FnMut(Next<M>)) {
        let taken = if self.black { over + 8 } else { over - 8 };
        let Some(j) = self.men().iter().position(|m| m.at == taken) else { return };
        for (i, m) in self.men().iter().enumerate() {
            if m.black == self.black && m.kind == P && PAWN[m.black as usize][m.at as usize] & bit(over) != 0 {
                self.take(i, j, over).into_iter().for_each(&mut f);
            }
        }
    }
    /// The position for shakmaty, if it takes it.
    pub(crate) fn shakmaty(&self) -> Option<shakmaty::variant::Atomic> {
        use shakmaty::{Bitboard, ByColor, Color, Piece, PositionError, Role, Setup, Square, variant::Atomic};
        let role = |k: u8| [Role::Pawn, Role::Knight, Role::Bishop, Role::Rook, Role::Queen, Role::King][k as usize];
        let mut s = Setup::empty();
        s.board = shakmaty::Board::empty();
        for m in self.men() {
            s.board.set_piece_at(Square::new(m.at.into()), Piece { color: Color::from_black(m.black), role: role(m.kind) });
        }
        s.turn = Color::from_black(self.black);
        s.promoted = Bitboard::EMPTY;
        s.remaining_checks = None::<ByColor<_>>;
        let pos: Result<Atomic, PositionError<Atomic>> = s.position(shakmaty::CastlingMode::Standard);
        pos.or_else(PositionError::ignore_impossible_check).or_else(PositionError::ignore_too_much_material).ok()
    }
    /// The position of a FEN of 3 to `M` men without castling or en passant.
    pub fn of_fen(fen: &str) -> Option<Pos<M>> {
        Pos::read(fen).filter(Pos::legal)
    }
    /// The same, legal or not.
    pub(crate) fn read(fen: &str) -> Option<Pos<M>> {
        let part: Vec<&str> = fen.split_whitespace().collect();
        if part.len() < 4 || part[2] != "-" || part[3] != "-" {
            return None;
        }
        let (mut men, mut at) = (Vec::new(), 56i32);
        for c in part[0].bytes() {
            match c {
                b'/' => at -= 16,
                b'1'..=b'8' => at += i32::from(c - b'0'),
                _ => {
                    let kind = LETTERS.iter().position(|l| *l == c.to_ascii_uppercase())? as u8;
                    men.push(Man { black: c.is_ascii_lowercase(), kind, at: u8::try_from(at).ok().filter(|s| *s < 64)? });
                    at += 1;
                }
            }
        }
        men.sort_by_key(|m| (m.kind != K, m.black));
        let kings = men.iter().filter(|m| m.kind == K).count() == 2;
        if !kings || !(3..=M).contains(&men.len()) || men[0].black || !men[1].black {
            return None;
        }
        let mut p = Pos { men: [Man::default(); M], n: men.len(), black: part[1] == "b" };
        p.men[..men.len()].copy_from_slice(&men);
        Some(p)
    }
}

/// The class of a position and its place in the table, colours turned round
/// when Black is the stronger side.  `None` for two bare kings.
fn place(p: &Pos) -> Option<(usize, usize)> {
    let mut m = p.men;
    let rest = &mut m[2..p.n];
    // White first, strongest first.
    let weight = |m: &Man| (m.black, std::cmp::Reverse(m.kind));
    if rest.len() == 2 && weight(&rest[1]) < weight(&rest[0]) {
        rest.swap(0, 1);
    }
    let turn = match rest {
        [] => return None,
        [a] => a.black,
        [a, b] => a.black || (b.black && b.kind > a.kind),
        _ => return None,
    };
    if turn {
        m.swap(0, 1);
        m[..p.n].iter_mut().for_each(|x| (x.black, x.at) = (!x.black, x.at ^ 56));
        if p.n == 4 && m[2].black && !m[3].black {
            m.swap(2, 3);
        }
    }
    let at = m[..p.n].iter().rev().fold((p.black ^ turn) as usize, |i, x| i << 6 | x.at as usize);
    let one = |x: &Man| x.kind as usize + 1;
    let class = if p.n == 3 { one(&m[2]) } else { one(&m[2]) * 8 + one(&m[3]) + if m[3].black { 64 } else { 0 } };
    Some((class, at))
}

fn slot(c: &Class) -> usize {
    match (&c.0[..], &c.1[..]) {
        ([a], []) => *a as usize + 1,
        ([a, b], []) => (*a as usize + 1) * 8 + *b as usize + 1,
        ([a], [b]) => (*a as usize + 1) * 8 + *b as usize + 1 + 64,
        _ => usize::MAX,
    }
}

fn unplace(c: &Class, i: usize) -> Pos {
    let mut p = Pos { men: [Man::default(); 4], n: 2 + c.0.len() + c.1.len(), black: false };
    let kinds = [(false, K), (true, K)].into_iter().chain(c.0.iter().map(|k| (false, *k))).chain(c.1.iter().map(|k| (true, *k)));
    for (j, (black, kind)) in kinds.enumerate() {
        p.men[j] = Man { black, kind, at: (i >> (6 * j) & 63) as u8 };
    }
    p.black = i >> (6 * p.n) != 0;
    p
}

enum Bytes {
    Made(Vec<u8>),
    File(memmap2::Mmap),
}

impl std::ops::Deref for Bytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Bytes::Made(v) => v,
            Bytes::File(m) => m,
        }
    }
}

/// The tables made or opened so far.
#[derive(Default)]
pub struct Dtm {
    tables: BTreeMap<usize, Bytes>,
}

/// What the moves of a position give its side to move, as far as known.
#[derive(Clone, Copy, Default)]
struct Best {
    /// The shortest mate it can force (plies after its move), if any.
    win: Option<u8>,
    /// The longest mate it runs into.
    lost: u8,
    /// A move that is a draw, or not known yet.
    open: bool,
    moves: u32,
}

impl Best {
    /// A move to a position of this value for the other side.
    fn add(&mut self, v: u8) {
        self.moves += 1;
        match v {
            0 => self.open = true,
            v if v % 2 == 1 => self.win = Some(self.win.map_or(v - 1, |w| w.min(v - 1))),
            v => self.lost = self.lost.max(v - 1),
        }
    }
    /// The value with every move known.
    fn value(&self, check: bool) -> u8 {
        match self {
            Best { moves: 0, .. } => u8::from(check),
            Best { win: Some(w), .. } => w + 2,
            Best { open: true, .. } => 0,
            _ => self.lost + 2,
        }
    }
}

impl Dtm {
    fn get(&self, p: &Pos, own: Option<(usize, &[AtomicU8])>) -> u8 {
        let Some((class, at)) = place(p) else { return 0 };
        match own {
            Some((c, t)) if c == class => t[at].load(Relaxed),
            _ => self.tables.get(&class).map_or_else(|| panic!("the table of {p:?} is missing"), |t| t[at]),
        }
    }

    /// The value of a move for the side that answers it.
    fn answer(&self, next: &Next, own: Option<(usize, &[AtomicU8])>) -> u8 {
        let Next::To(p, over) = next else { return 1 };
        let v = self.get(p, own);
        let Some(over) = over else { return v };
        // The table does not know the en passant captures.
        let mut extra = Best::default();
        p.each_passing(*over, |n| extra.add(self.answer(&n, own)));
        if extra.moves == 0 {
            return v;
        }
        let mut others = 0;
        p.each(|_| others += 1);
        let e = extra.value(false);
        match (v, e) {
            _ if others == 0 => e,
            (v, e) if v != 0 && v % 2 == 0 && e != 0 && e % 2 == 0 => v.min(e),
            (v, _) if v != 0 && v % 2 == 0 => v,
            (_, e) if e != 0 && e % 2 == 0 => e,
            (0, _) | (_, 0) => 0,
            (v, e) => v.max(e),
        }
    }

    /// Make the table of a class; the ones it leads to must be there.
    pub fn make(&mut self, c: &Class, threads: usize) {
        let n = 2 + c.0.len() + c.1.len();
        let size = 2usize << (6 * n);
        let bytes = || (0..size).map(|_| AtomicU8::new(0)).collect::<Vec<_>>();
        // The value, and when a position is worth a look: the ply its last
        // answer in this class got a value, and those the other classes give.
        let (value, mark, win_at, lost_at) = (bytes(), bytes(), bytes(), bytes());
        let me = slot(c);
        // A pawn that has just moved two squares changes its answers without
        // a mark, so with pawns on both sides every open position is looked at.
        let all = c.0.contains(&P) && c.1.contains(&P);
        let known = self.tables.values().flat_map(|t| t.iter()).filter(|v| **v != ILLEGAL).max().copied().unwrap_or(0);
        let last = AtomicU8::new(if all { known + 3 } else { 0 });
        let this = &*self;
        let run = |f: &(dyn Fn(usize) -> bool + Sync)| -> usize {
            let (next, found) = (AtomicUsize::new(0), AtomicUsize::new(0));
            std::thread::scope(|s| {
                for _ in 0..threads {
                    s.spawn(|| {
                        loop {
                            let from = next.fetch_add(1 << 14, Relaxed);
                            if from >= size {
                                break;
                            }
                            found.fetch_add((from..(from + (1 << 14)).min(size)).filter(|i| f(*i)).count(), Relaxed);
                        }
                    });
                }
            });
            found.into_inner()
        };
        // Ply 0: the positions that are none, the mates, and what the moves
        // that leave the class are worth.
        run(&|i| {
            let p = unplace(c, i);
            if !p.legal() {
                value[i].store(ILLEGAL, Relaxed);
                return false;
            }
            let (mut out, mut moves) = (Best::default(), 0);
            p.each(|n| {
                moves += 1;
                let left = match &n {
                    Next::Won => true,
                    Next::To(q, _) => place(q).is_none_or(|(class, _)| class != me),
                };
                if left {
                    out.add(this.answer(&n, None));
                }
            });
            if moves == 0 {
                if p.in_check(p.black) {
                    value[i].store(1, Relaxed);
                    return true;
                }
                return false;
            }
            if let Some(w) = out.win {
                win_at[i].store(w + 1, Relaxed);
                last.fetch_max(w + 1, Relaxed);
            }
            if out.lost > 0 {
                lost_at[i].store(out.lost + 1, Relaxed);
                last.fetch_max(out.lost + 1, Relaxed);
            }
            false
        });
        let mut found = 1;
        for d in 1u8.. {
            assert!(d < LONGEST, "a mate longer than a byte");
            if found > 0 && !all {
                // The positions with a quiet move to one that has just got its
                // value.
                run(&|i| {
                    if value[i].load(Relaxed) != d {
                        return false;
                    }
                    let q = unplace(c, i);
                    let occ = q.occ();
                    for (j, m) in q.men().iter().enumerate().filter(|(_, m)| m.black != q.black) {
                        let from = if m.kind != P {
                            reach(m.kind, m.black, m.at, occ) & !occ
                        } else {
                            let back = |s: u8| if m.black { s + 8 } else { s - 8 };
                            let one = back(m.at);
                            let mut b = bit(one) & !occ;
                            if b != 0 && m.at / 8 == if m.black { 4 } else { 3 } {
                                b |= bit(back(one)) & !occ;
                            }
                            b
                        };
                        for s in squares(from) {
                            let at = i & !(63 << (6 * j)) | (s as usize) << (6 * j);
                            mark[at ^ (1 << (6 * n))].store(d, Relaxed);
                        }
                    }
                    false
                });
            }
            found = run(&|i| {
                let look = all || [&mark, &win_at, &lost_at].iter().any(|t| t[i].load(Relaxed) == d);
                if !look || value[i].load(Relaxed) != 0 {
                    return false;
                }
                let p = unplace(c, i);
                let mut b = Best::default();
                p.each(|n| {
                    let v = this.answer(&n, Some((me, &value)));
                    // Longer mates of other classes come later.
                    b.add(if v > d { 0 } else { v });
                });
                if b.moves == 0 {
                    return false;
                }
                let v = b.value(false);
                if v == d + 1 {
                    value[i].store(v, Relaxed);
                }
                v == d + 1
            });
            if found == 0 && d >= last.load(Relaxed) {
                break;
            }
        }
        self.tables.insert(me, Bytes::Made(value.into_iter().map(AtomicU8::into_inner).collect()));
    }

    pub fn table(&self, c: &Class) -> Option<&[u8]> {
        self.tables.get(&slot(c)).map(|t| &t[..])
    }

    /// Open the tables in a directory; how many there were.
    pub fn open(dir: &Path) -> std::io::Result<Dtm> {
        let mut d = Dtm::default();
        for c in [classes(3), classes(4)].concat() {
            let Ok(f) = std::fs::File::open(dir.join(name(&c) + ".dtm")) else { continue };
            // SAFETY: installed once, read-only, like the Syzygy files.
            let m = unsafe { memmap2::Mmap::map(&f)? };
            if m.len() == 2 << (6 * (2 + c.0.len() + c.1.len())) {
                d.tables.insert(slot(&c), Bytes::File(m));
            }
        }
        Ok(d)
    }

    pub fn len(&self) -> usize {
        self.tables.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    /// The plies to mate of a won or lost position (odd: the side to move
    /// wins); `None` for a draw and for what no table holds.
    pub fn mate(&self, fen: &str) -> Option<u8> {
        let (class, at) = place(&Pos::of_fen(fen)?)?;
        match self.tables.get(&class)?[at] {
            0 | ILLEGAL => None,
            v => Some(v - 1),
        }
    }

    /// Every position of a class that White, to move and not in check, wins
    /// (jean_heibig, 28-Dec-2026: is a pawn move better than a king move?):
    /// `[only king moves win, only pawn moves, both and the pawn mates sooner,
    /// both and the king does, both the same, neither]`.  Captures are left
    /// out.  First with every white pawn below the 7th rank, then the rest.
    pub fn king_or_pawn(&self, c: &Class) -> [[u64; 6]; 2] {
        let mut r = [[0; 6]; 2];
        for (i, &v) in self.tables[&slot(c)].iter().enumerate() {
            // Even and not 0: the side to move wins.
            if v == 0 || v % 2 == 1 {
                continue;
            }
            let p = unplace(c, i);
            if p.black || p.in_check(false) {
                continue;
            }
            let (mut king, mut pawn, mut all) = (Best::default(), Best::default(), Best::default());
            p.each(|n| {
                let a = self.answer(&n, None);
                all.add(a);
                if let Next::To(q, _) = &n
                    && q.n == p.n
                {
                    if q.men[0].at != p.men[0].at {
                        king.add(a)
                    } else if (2..p.n).any(|j| p.men[j].kind == P && q.men[j] != p.men[j]) {
                        pawn.add(a)
                    }
                }
            });
            assert_eq!(all.win.map(|w| w + 2), Some(v), "{p:?}");
            let what = match (king.win, pawn.win) {
                (Some(_), None) => 0,
                (None, Some(_)) => 1,
                (Some(k), Some(w)) if w < k => 2,
                (Some(k), Some(w)) if k < w => 3,
                (Some(_), Some(_)) => 4,
                (None, None) => 5,
            };
            let last = p.men().iter().any(|m| !m.black && m.kind == P && m.at >= 48);
            r[usize::from(last)][what] += 1;
        }
        r
    }

    /// Every position of a class against Syzygy, and one in `every` against
    /// its own answers with shakmaty's moves.
    pub fn check(&self, c: &Class, tb: &crate::Tablebases, every: usize, threads: usize) -> Checked {
        use shakmaty::{EnPassantMode, Position};
        let table = &self.tables[&slot(c)][..];
        let syzygy = tb.tables.as_ref();
        let next = AtomicUsize::new(0);
        let part = || {
            let mut r = Checked::default();
            loop {
                let from = next.fetch_add(1 << 12, Relaxed);
                if from >= table.len() {
                    return r;
                }
                for (i, &v) in table.iter().enumerate().skip(from).take(1 << 12) {
                    let p = unplace(c, i);
                    if p.occ().count_ones() as usize != p.n {
                        continue;
                    }
                    let pos = p.shakmaty();
                    let bad = |r: &mut Checked, why: &str| {
                        r.wrong += 1;
                        if r.first.len() < 3 {
                            r.first.push(format!("{why}: value {v}, {p:?}"));
                        }
                    };
                    let Some(pos) = pos else {
                        if v != ILLEGAL {
                            bad(&mut r, "not a position for shakmaty");
                        }
                        continue;
                    };
                    if v == ILLEGAL {
                        bad(&mut r, "a position for shakmaty");
                        continue;
                    }
                    r.positions += 1;
                    r.longest = r.longest.max(v.saturating_sub(1));
                    if let Some(t) = syzygy {
                        match t.probe_wdl_after_zeroing(&pos).map(i32::from) {
                            Ok(w) => {
                                r.probed += 1;
                                r.over_fifty += u64::from(w.abs() == 1);
                                let ours = if v == 0 {
                                    0
                                } else if v % 2 == 0 {
                                    1
                                } else {
                                    -1
                                };
                                if ours != w.signum() {
                                    bad(&mut r, "Syzygy");
                                }
                            }
                            Err(e) => bad(&mut r, &format!("no probe ({e})")),
                        }
                    }
                    if i % every == 0 {
                        r.sampled += 1;
                        let mut b = Best::default();
                        for m in pos.legal_moves() {
                            let mut q = pos.clone();
                            q.play_unchecked(m);
                            b.add(self.after(&q, EnPassantMode::Legal));
                        }
                        if b.value(pos.is_check()) != v {
                            bad(&mut r, "its own answers");
                        }
                    }
                }
            }
        };
        std::thread::scope(|s| {
            let all: Vec<_> = (0..threads).map(|_| s.spawn(part)).collect();
            all.into_iter().fold(Checked::default(), |a, h| a.plus(h.join().expect("a checking thread")))
        })
    }

    /// The value of a shakmaty position, en passant captures played out.
    fn after(&self, q: &shakmaty::variant::Atomic, ep: shakmaty::EnPassantMode) -> u8 {
        use shakmaty::{Color, Position};
        let kings = q.board().kings();
        if (kings & q.board().by_color(q.turn())).is_empty() {
            return 1;
        }
        if q.board().occupied().count() == 2 {
            return 0;
        }
        if q.ep_square(ep).is_some() {
            let mut b = Best::default();
            for m in q.legal_moves() {
                let mut z = q.clone();
                z.play_unchecked(m);
                b.add(self.after(&z, ep));
            }
            return b.value(q.is_check());
        }
        let mut men: Vec<Man> = Vec::new();
        for (s, p) in q.board().iter() {
            let kind = [P, N, B, R, Q, K][p.role as usize - 1];
            men.push(Man { black: p.color == Color::Black, kind, at: u8::from(s) });
        }
        men.sort_by_key(|m| (m.kind != K, m.black));
        let mut p = Pos { men: [Man::default(); 4], n: men.len(), black: q.turn() == Color::Black };
        p.men[..men.len()].copy_from_slice(&men);
        self.get(&p, None)
    }
}

/// What [`Dtm::check`] found.
#[derive(Clone, Debug, Default)]
pub struct Checked {
    pub positions: u64,
    pub probed: u64,
    pub sampled: u64,
    /// Wins and losses that Syzygy calls a draw by the 50-move rule.
    pub over_fifty: u64,
    pub longest: u8,
    pub wrong: u64,
    pub first: Vec<String>,
}

impl Checked {
    fn plus(mut self, o: Checked) -> Checked {
        self.positions += o.positions;
        self.probed += o.probed;
        self.sampled += o.sampled;
        self.over_fifty += o.over_fifty;
        self.longest = self.longest.max(o.longest);
        self.wrong += o.wrong;
        self.first.extend(o.first);
        self.first.truncate(3);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_men_agree_with_the_moves_of_shakmaty() {
        let mut d = Dtm::default();
        for c in classes(3) {
            d.make(&c, 4);
        }
        let none = crate::Tablebases::open::<&str>(&[]);
        for c in classes(3) {
            let r = d.check(&c, &none, 1, 4);
            assert_eq!((r.wrong, r.sampled), (0, r.positions), "{} {:?}", name(&c), r.first);
        }
        // A queen beside the king it guards, a stalemate, and a bare knight.
        assert_eq!(d.mate("7k/8/8/8/8/8/8/KQ6 w - - 0 1").map(|m| m % 2), Some(1));
        assert_eq!(d.mate("7K/8/8/8/8/8/8/kq6 b - - 0 1"), d.mate("KQ6/8/8/8/8/8/8/7k w - - 0 1"));
        assert_eq!(d.mate("8/8/8/8/8/8/1k6/K6N w - - 0 1"), None);
        assert_eq!(d.mate("8/8/8/8/8/8/1k6/K6Q w K - 0 1"), None);
    }

    #[test]
    fn a_place_and_its_position_agree() {
        for c in [classes(3), classes(4)].concat() {
            for i in (0..2usize << (6 * (2 + c.0.len() + c.1.len()))).step_by(100_003) {
                let p = unplace(&c, i);
                let same = c.0.len() == 2 && c.0[0] == c.0[1];
                let (class, at) = place(&p).unwrap();
                assert_eq!(class, slot(&c));
                assert!(at == i || same || (c.0 == c.1), "{} {i} {at}", name(&c));
            }
        }
    }
}
