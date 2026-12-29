//! Endings with more men than the Syzygy tables: which positions White wins
//! for sure (Max, 29-Dec-2026).
//!
//! An ending is its men and the files of its pawns.  A capture takes at least
//! two men, so from 7 men it lands in the Syzygy tables of 5, and from 8 in
//! those of 6, where a table that is not there counts as unknown; from 9 and
//! 10 (only pawns) in our own tables of 7 and 8 ([`Sure::lower`]); a pawn move
//! stays in the ending, nearer to the end; a promotion leaves for an ending
//! that nobody has.  What a promotion leads to is looked at for a few plies,
//! and a position that stays unknown counts as [`Sure::unknown`] says: `false`
//! gives the positions White wins whatever the unknown ones are, `true` all
//! those White could win, so that the others are no win.
//!
//! The 50-move rule counts as in Syzygy: a win reaches its next capture or
//! pawn move within 100 plies.

use crate::dtm::{B, K, Man, N, Next, P, Pos, Q, R, reach, squares};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};

pub mod promotions;
pub mod trades;

const MEN: usize = 10;
pub(crate) type At = Pos<MEN>;
const ILLEGAL: u8 = 255;
/// Black to move has a capture or a pawn move that does not lose for sure.
const NEVER: u8 = 254;
const LONGEST: usize = 250;
/// Syzygy has every ending of so many men, and its tables are all here.
pub(crate) const SYZYGY_MEN: usize = 5;

/// The results of the Syzygy probes of a slice: they repeat a lot.
type Seen = RefCell<Vec<(u64, bool)>>;

/// The bits of a slice, made here or in a file.
enum Slice {
    Made(Box<[u64]>),
    File(Arc<memmap2::Mmap>, usize),
}

impl Slice {
    fn has(&self, i: usize) -> bool {
        match self {
            Slice::Made(b) => b[i / 64] >> (i % 64) & 1 != 0,
            Slice::File(m, from) => m[from + i / 8] >> (i % 8) & 1 != 0,
        }
    }
}

/// Where a promotion leads: the ending among [`Sure::others`], where its men
/// stand in this one, and whether it is the mirror image.
#[derive(Clone, Copy)]
struct Link {
    other: usize,
    from: [u8; MEN],
    mirror: u8,
}

pub struct Sure {
    /// The kings and the men that are no pawns; then the pawns, with files.
    pub(crate) whole: Vec<(bool, u8)>,
    pub(crate) pawns: Vec<(bool, u8)>,
    /// What an ending that nobody has counts as.
    pub unknown: bool,
    /// Plies looked at after a promotion.
    pub depth: u8,
    /// A win may take more than 100 plies to its next capture or pawn move.
    pub any_length: bool,
    /// Look at promotions as if Syzygy had none of them, to check that.
    pub blind: bool,
    /// One bit a position, a slice for every place of the pawns.
    won: Vec<OnceLock<Slice>>,
    /// Endings after a promotion that have a table, and the way to them for
    /// each pawn and each man it becomes.
    others: Vec<Sure>,
    /// Positions after a promotion that a search found won.
    pub known: std::collections::HashSet<u128>,
    /// Those where a search found no win: they count as none.
    pub banned: std::collections::HashSet<u128>,
    links: Vec<[Option<Link>; 6]>,
    /// The endings of 7 and 8 men that a capture leads to, with the pawns in
    /// the order they have here.
    pub lower: Vec<Sure>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Count {
    pub positions: [u64; 2],
    pub won: [u64; 2],
    pub over_fifty: u64,
    pub longest: usize,
    /// In an ending that Syzygy has: positions where the two differ.
    pub wrong: u64,
}

impl Count {
    fn plus(self, o: Count) -> Count {
        let two = |a: [u64; 2], b: [u64; 2]| [a[0] + b[0], a[1] + b[1]];
        Count {
            positions: two(self.positions, o.positions),
            won: two(self.won, o.won),
            over_fifty: self.over_fifty + o.over_fifty,
            longest: self.longest.max(o.longest),
            wrong: self.wrong + o.wrong,
        }
    }
}

impl Sure {
    /// `KPPPvKBP`, and the files of the pawns, White's first: `agh/b`.
    pub fn new(name: &str, files: &str) -> Option<Sure> {
        let (mut whole, mut pawns) = (vec![(false, K), (true, K)], Vec::new());
        let (sides, files) = (name.split_once('v')?, files.split_once('/')?);
        for (black, side, files) in [(false, sides.0, files.0), (true, sides.1, files.1)] {
            let mut file = files.bytes().map(|f| f.wrapping_sub(b'a'));
            for c in side.bytes().skip(1) {
                match c {
                    b'P' => pawns.push((black, file.next().filter(|f| *f < 8)?)),
                    _ => whole.push((black, [(b'N', N), (b'B', B), (b'R', R), (b'Q', Q)].iter().find(|k| k.0 == c)?.1)),
                }
            }
            if file.next().is_some() {
                return None;
            }
        }
        let slices = 6usize.pow(pawns.len() as u32);
        let won = (0..slices).map(|_| OnceLock::new()).collect();
        let links = vec![[None; 6]; pawns.len()];
        (whole.len() + pawns.len() <= MEN).then_some(Sure {
            whole,
            pawns,
            unknown: false,
            depth: 1,
            any_length: false,
            blind: false,
            won,
            others: Vec::new(),
            known: Default::default(),
            banned: Default::default(),
            links,
            lower: Vec::new(),
        })
    }

    fn n(&self) -> usize {
        self.whole.len() + self.pawns.len()
    }

    /// The endings with only pawns, too big for Syzygy, that a pawn taking a
    /// pawn leads to: both go.
    pub fn after_captures(&self) -> Vec<(String, String)> {
        let mut all = std::collections::BTreeSet::new();
        if self.whole.len() == 2 && self.n() > SYZYGY_MEN + 3 {
            for (i, a) in self.pawns.iter().enumerate().filter(|(_, p)| !p.0) {
                for (j, _) in self.pawns.iter().enumerate().filter(|(_, p)| p.0 && p.1.abs_diff(a.1) == 1) {
                    let files = |black: bool| -> String {
                        let left = self.pawns.iter().enumerate().filter(|(k, p)| *k != i && *k != j && p.0 == black);
                        left.map(|(_, p)| (b'a' + p.1) as char).collect()
                    };
                    let (w, b) = (files(false), files(true));
                    all.insert((format!("K{}vK{}", "P".repeat(w.len()), "P".repeat(b.len())), format!("{w}/{b}")));
                }
            }
        }
        all.into_iter().collect()
    }

    /// The answer of one of [`Sure::lower`].
    fn lower(&self, p: &At) -> Option<bool> {
        let w = self.whole.len();
        let same = |t: &&Sure| t.n() == p.n && t.pawns.iter().zip(&p.men[w..p.n]).all(|(a, m)| m.kind == P && (m.black, m.at % 8) == *a);
        self.lower.iter().find(same).map(|t| t.has(p))
    }

    /// The men of the Syzygy endings that a capture leads to.
    fn syzygy(&self) -> usize {
        if self.n() > SYZYGY_MEN + 2 { SYZYGY_MEN + 1 } else { SYZYGY_MEN }
    }

    /// Position `i` of slice `s`: the side to move over 6 bits a man.
    fn at(&self, s: usize, i: usize) -> At {
        let mut p = Pos { men: [Man::default(); MEN], n: self.n(), black: i >> (6 * self.whole.len()) != 0 };
        for (j, &(black, kind)) in self.whole.iter().enumerate() {
            p.men[j] = Man { black, kind, at: (i >> (6 * j) & 63) as u8 };
        }
        let mut s = s;
        for (j, &(black, file)) in self.pawns.iter().enumerate() {
            p.men[self.whole.len() + j] = Man { black, kind: P, at: 8 + 8 * (s % 6) as u8 + file };
            s /= 6;
        }
        p
    }

    /// Where a position of this ending is, its men in this ending's order.
    fn place(&self, p: &At) -> (usize, usize) {
        let w = self.whole.len();
        let i = p.men[..w].iter().rev().fold(p.black as usize, |i, m| i << 6 | m.at as usize);
        (p.men[w..p.n].iter().rev().fold(0, |s, m| s * 6 + m.at as usize / 8 - 1), i)
    }

    /// Whether White wins for sure, for a position of this ending.
    pub(crate) fn has(&self, p: &At) -> bool {
        let (s, i) = self.place(p);
        self.won[s].get().expect("a slice nearer to the end").has(i)
    }

    /// The table of an ending as [`Sure::write`] left it.
    pub fn open(name: &str, files: &str, path: &std::path::Path) -> std::io::Result<Sure> {
        let bad = |why: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("{name} {files}: {why}"));
        let s = Sure::new(name, files).ok_or_else(|| bad("no such ending"))?;
        // SAFETY: written once and then only read.
        let map = Arc::new(unsafe { memmap2::Mmap::map(&std::fs::File::open(path)?)? });
        let size = (2usize << (6 * s.whole.len())) / 8;
        if map.len() != size * s.won.len() {
            return Err(bad("another size"));
        }
        for (i, slice) in s.won.iter().enumerate() {
            let _ = slice.set(Slice::File(map.clone(), i * size));
        }
        Ok(s)
    }

    /// Reads what promotions lead to from the table of that ending.  `false`:
    /// no promotion leads there.
    pub fn read_from(&mut self, other: Sure) -> bool {
        let mut used = false;
        for j in 0..self.pawns.len() {
            for (kind, mirror) in [N, B, R, Q].into_iter().flat_map(|k| [(k, 0u8), (k, 7)]) {
                // This ending's men with the pawn turned, as the other has them.
                let pawns = self.pawns.iter().enumerate();
                let pawns = pawns.map(|(i, p)| if i == j { (p.0, kind, None) } else { (p.0, P, Some(p.1 ^ mirror)) });
                let men: Vec<(bool, u8, Option<u8>)> = self.whole.iter().map(|m| (m.0, m.1, None)).chain(pawns).collect();
                let theirs = other.whole.iter().map(|m| (m.0, m.1, None)).chain(other.pawns.iter().map(|p| (p.0, P, Some(p.1))));
                let (mut from, mut taken, mut fits) = ([0u8; MEN], [false; MEN], men.len() == other.n());
                for (i, want) in theirs.enumerate() {
                    match (0..men.len()).find(|&k| !taken[k] && men[k] == want) {
                        Some(k) => (from[i], taken[k]) = (k as u8, true),
                        None => fits = false,
                    }
                }
                if fits {
                    self.links[j][kind as usize] = Some(Link { other: self.others.len(), from, mirror });
                    used = true;
                }
            }
        }
        self.others.push(other);
        used
    }

    /// What a search said of a position after a promotion.
    fn searched(&self, q: &At) -> Option<bool> {
        if self.known.is_empty() && self.banned.is_empty() {
            return None;
        }
        let k = promotions::key(q);
        if self.known.contains(&k) { Some(true) } else { self.banned.contains(&k).then_some(false) }
    }

    /// What the table of another ending says of a position after a promotion.
    fn elsewhere(&self, q: &At) -> Option<bool> {
        let w = self.whole.len();
        let mut turned = q.men[w..q.n].iter().enumerate().filter(|(_, m)| m.kind != P);
        let (j, m) = turned.next()?;
        if turned.next().is_some() {
            return None;
        }
        let l = self.links[j][m.kind as usize]?;
        let mut p = *q;
        for (i, k) in l.from[..q.n].iter().enumerate() {
            let m = q.men[*k as usize];
            p.men[i] = Man { at: m.at ^ l.mirror, ..m };
        }
        Some(self.others[l.other].has(&p))
    }

    /// The answer for a FEN of this ending or of its mirror image.
    pub fn ask(&self, fen: &str) -> Option<bool> {
        self.fit(&At::of_fen(fen)?).map(|q| self.has(&q))
    }

    /// A position of this ending or of its mirror image, with its men in
    /// this table's order.
    pub(crate) fn fit(&self, p: &At) -> Option<At> {
        [0u8, 7].iter().find_map(|&mirror| {
            let mut left: Vec<Man> = p.men().iter().map(|m| Man { at: m.at ^ mirror, ..*m }).collect();
            let mut q = Pos { men: [Man::default(); MEN], n: p.n, black: p.black };
            for (j, &(black, x)) in self.whole.iter().chain(&self.pawns).enumerate() {
                let pawn = j >= self.whole.len();
                let fits = |m: &Man| m.black == black && if pawn { m.kind == P && m.at % 8 == x } else { m.kind == x };
                q.men[j] = left.swap_remove(left.iter().position(fits)?);
            }
            left.is_empty().then_some(q)
        })
    }

    /// Whether White wins for sure, from this table, those of the endings
    /// after a promotion, and Syzygy.  `None`: nobody has that ending.
    fn known(&self, q: &shakmaty::variant::Atomic, tb: &crate::Tablebases) -> Option<bool> {
        use shakmaty::{Color, EnPassantMode, Position, fen::Fen};
        let board = q.board();
        for (color, wins) in [(Color::White, false), (Color::Black, true)] {
            if (board.kings() & board.by_color(color)).is_empty() {
                return Some(wins);
            }
        }
        if q.ep_square(EnPassantMode::Legal).is_some() {
            return self.by_moves(q, tb);
        }
        if board.occupied().count() == 2 {
            return Some(false);
        }
        if board.occupied().count() <= self.syzygy() {
            let wdl = tb.tables.as_ref()?.probe_wdl_after_zeroing(q).map(i32::from).ok()?;
            return Some(wdl == if q.turn() == Color::Black { -2 } else { 2 });
        }
        let fen = Fen::from_position(q, EnPassantMode::Legal).to_string();
        std::iter::once(self).chain(&self.others).chain(&self.lower).find_map(|t| t.ask(&fen))
    }

    /// The same from the moves that shakmaty finds in the position.
    fn by_moves(&self, p: &shakmaty::variant::Atomic, tb: &crate::Tablebases) -> Option<bool> {
        use shakmaty::{Color, Position};
        let white = p.turn() == Color::White;
        let (mut moves, mut unknown) = (0, false);
        for m in p.legal_moves() {
            let mut q = p.clone();
            q.play_unchecked(m);
            moves += 1;
            match self.known(&q, tb) {
                Some(v) if v == white => return Some(white),
                None => unknown = true,
                _ => {}
            }
        }
        if unknown {
            return None;
        }
        Some(!white && (moves > 0 || p.is_check()))
    }

    /// A second opinion on a position of this ending: the answer of the
    /// table, and what its moves say by shakmaty's rules.  `None`: not a
    /// position of it.
    pub fn check(&self, fen: &str, tb: &crate::Tablebases) -> Option<(bool, Option<bool>)> {
        Some((self.ask(fen)?, self.by_moves(&At::of_fen(fen)?.shakmaty()?, tb)))
    }

    /// Position `i` of the table, legal or not; past the end it begins again.
    pub(crate) fn nth(&self, i: u64) -> At {
        let size = 2u64 << (6 * self.whole.len());
        self.at((i / size % self.won.len() as u64) as usize, (i % size) as usize)
    }

    /// Position `i` of the table as a FEN, if it is one.
    pub fn fen(&self, i: u64) -> Option<String> {
        use shakmaty::{EnPassantMode, fen::Fen};
        let p = self.nth(i);
        p.legal().then(|| p.shakmaty().map(|q| Fen::from_position(&q, EnPassantMode::Legal).to_string())).flatten()
    }

    fn probe(&self, p: &At, tb: &crate::Tablebases, seen: &Seen) -> bool {
        if p.n == 2 {
            return false;
        }
        if p.n > self.syzygy() {
            return self.lower(p).unwrap_or(self.unknown);
        }
        let key =
            p.men().iter().fold(1u64 << 1 | p.black as u64, |k, m| k << 10 | (m.black as u64) << 9 | (m.kind as u64) << 6 | m.at as u64);
        let slot = (key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 48) as usize;
        let old = seen.borrow()[slot];
        if old.0 == key {
            return old.1;
        }
        let pos = p.shakmaty().unwrap_or_else(|| panic!("shakmaty refuses {p:?}"));
        let t = tb.tables.as_ref().expect("the Syzygy tables");
        let v = match t.probe_wdl_after_zeroing(&pos).map(i32::from) {
            Ok(wdl) => wdl == if p.black { -2 } else { 2 },
            Err(_) if p.n > SYZYGY_MEN => self.unknown,
            Err(e) => panic!("{p:?}: {e}"),
        };
        seen.borrow_mut()[slot] = (key, v);
        v
    }

    /// Whether White wins for sure after a move of the side `black`.
    fn after(&self, next: &Next<MEN>, black: bool, depth: u8, tb: &crate::Tablebases, seen: &Seen) -> bool {
        let Next::To(q, over) = next else { return !black };
        let v = if q.n < self.n() || q.n <= SYZYGY_MEN && !self.blind && q.men[self.whole.len()..q.n].iter().any(|m| m.kind != P) {
            self.probe(q, tb, seen)
        } else if q.men[self.whole.len()..q.n].iter().all(|m| m.kind == P) {
            self.has(q)
        } else if let Some(v) = self.searched(q) {
            v
        } else {
            self.elsewhere(q).unwrap_or_else(|| self.look(q, depth, tb, seen))
        };
        let Some(over) = over else { return v };
        let (mut any, mut all) = (false, true);
        q.each_passing(*over, |n| {
            let w = self.after(&n, q.black, depth, tb, seen);
            (any, all) = (any || w, all && w);
        });
        if !q.black {
            return v || any;
        }
        if all && !any {
            return v;
        }
        let mut others = 0;
        q.each(|_| others += 1);
        all && (v || others == 0)
    }

    /// A position after a promotion, looked at for `depth` quiet plies.
    fn look(&self, q: &At, depth: u8, tb: &crate::Tablebases, seen: &Seen) -> bool {
        // White needs one move that wins, Black must have none that does not.
        let (mut moves, mut stop) = (false, false);
        q.each_while(q.black || depth > 0 || self.unknown, |n| {
            moves = true;
            let quiet = matches!(&n, Next::To(r, _) if r.n == q.n);
            let w = if quiet && depth == 0 { self.unknown } else { self.after(&n, q.black, depth - quiet as u8, tb, seen) };
            stop = w != q.black;
            !stop
        });
        if q.black && !moves { q.in_check(true) } else { stop != q.black }
    }

    /// One place of the pawns: retrograde from the captures and pawn moves.
    fn slice(&self, s: usize, tb: &crate::Tablebases) -> (Box<[u64]>, Count) {
        let seen: Seen = RefCell::new(vec![(0, false); 1 << 16]);
        let w = self.whole.len();
        let size = 2usize << (6 * w);
        let mut v = vec![0u8; size];
        // `v` is the plies to the next capture or pawn move of a win, plus 1.
        let mut level: Vec<Vec<u32>> = vec![Vec::new(); LONGEST + 2];
        let mut c = Count::default();
        for (i, v) in v.iter_mut().enumerate() {
            let p = self.at(s, i);
            if !p.legal() {
                *v = ILLEGAL;
                continue;
            }
            c.positions[p.black as usize] += 1;
            let same = |n: &Next<MEN>| matches!(n, Next::To(q, _) if q.n == p.n && q.men[w..p.n] == p.men[w..p.n]);
            // The captures and pawn moves: White needs one that wins, Black
            // must have none that does not.
            let (mut moves, mut stop) = (false, false);
            p.each_while(false, |n| {
                moves = true;
                stop = self.after(&n, p.black, self.depth, tb, &seen) != p.black;
                !stop
            });
            let plies = if !p.black {
                stop.then_some(1)
            } else if stop {
                *v = NEVER;
                None
            } else {
                let mut quiet = false;
                p.each_while(true, |n| {
                    quiet = same(&n);
                    !quiet
                });
                match (quiet, moves) {
                    (true, _) => None,
                    (_, true) => Some(1),
                    _ => p.in_check(true).then_some(0),
                }
            };
            if let Some(plies) = plies {
                *v = plies as u8 + 1;
                level[plies].push(i as u32);
            }
        }
        for t in 0..LONGEST {
            for i in std::mem::take(&mut level[t]) {
                let p = self.at(s, i as usize);
                c.won[p.black as usize] += u64::from(t <= 100);
                c.over_fifty += u64::from(t > 100);
                c.longest = c.longest.max(t);
                let occ = p.occ();
                for (k, m) in p.men[..w].iter().enumerate().filter(|(_, m)| m.black != p.black) {
                    for from in squares(reach(m.kind, m.black, m.at, occ) & !occ) {
                        let j = i as usize ^ usize::from(m.at ^ from) << (6 * k) ^ 1 << (6 * w);
                        if v[j] != 0 {
                            continue;
                        }
                        // White has a move to a win; Black needs all to lose.
                        let mut all = true;
                        if m.black {
                            self.at(s, j).each_while(true, |n| {
                                if let Next::To(q, _) = &n
                                    && q.n == p.n
                                    && q.men[w..p.n] == p.men[w..p.n]
                                {
                                    all = matches!(v[self.place(q).1], 1..NEVER);
                                }
                                all
                            });
                        }
                        if all {
                            v[j] = t as u8 + 2;
                            level[t + 1].push(j as u32);
                        }
                    }
                }
            }
        }
        let top = if self.any_length { NEVER - 1 } else { 101 };
        let mut bits = vec![0u64; size.div_ceil(64)].into_boxed_slice();
        for (i, v) in v.iter().enumerate() {
            bits[i / 64] |= u64::from((1..=top).contains(v)) << (i % 64);
        }
        if self.n() <= SYZYGY_MEN && tb.is_open() {
            let differs = |i: &usize| {
                if v[*i] == ILLEGAL {
                    return false;
                }
                let (ours, theirs) = ((1..=top).contains(&v[*i]), self.probe(&self.at(s, *i), tb, &seen));
                // Without the promotions: too few wins, or too many.
                if self.blind { ours != self.unknown && theirs == self.unknown } else { ours != theirs }
            };
            c.wrong = (0..size).filter(differs).count() as u64;
        }
        (bits, c)
    }

    /// Make every slice, those nearest to promotion first.
    pub fn make(&self, tb: &crate::Tablebases, threads: usize) -> Count {
        let steps = |s: usize| {
            let men = self.at(s, 0);
            men.men[self.whole.len()..men.n].iter().map(|m| if m.black { 7 - m.at / 8 } else { m.at / 8 }).sum::<u8>()
        };
        let clock = std::time::Instant::now();
        let mut total = Count::default();
        for level in (0..=6 * self.pawns.len() as u8).rev() {
            let todo: Vec<usize> = (0..self.won.len()).filter(|s| steps(*s) == level).collect();
            let next = AtomicUsize::new(0);
            let part = || {
                let mut c = Count::default();
                while let Some(&s) = todo.get(next.fetch_add(1, Relaxed)) {
                    let (bits, one) = self.slice(s, tb);
                    assert!(self.won[s].set(Slice::Made(bits)).is_ok(), "one maker a slice");
                    c = c.plus(one);
                }
                c
            };
            total = std::thread::scope(|x| {
                let all: Vec<_> = (0..threads.min(todo.len())).map(|_| x.spawn(part)).collect();
                all.into_iter().fold(total, |a, h| a.plus(h.join().expect("a making thread")))
            });
            if !todo.is_empty() && self.whole.len() > 3 {
                eprintln!("{} slices {level} steps on: {:.0} s", todo.len(), clock.elapsed().as_secs_f32());
            }
        }
        total
    }

    /// The bits of every slice, one after the other.
    pub fn write(&self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        for s in self.won.iter().filter_map(OnceLock::get) {
            match s {
                Slice::Made(b) => b.iter().try_for_each(|b| out.write_all(&b.to_le_bytes()))?,
                Slice::File(m, from) => out.write_all(&m[*from..from + (2usize << (6 * self.whole.len())) / 8])?,
            }
        }
        Ok(())
    }
}

/// The men that are no pawns and the pawns with their files, in one order.
pub(crate) type Shape = (Vec<(bool, u8)>, Vec<(bool, u8)>);

pub(crate) fn shape(whole: impl Iterator<Item = (bool, u8)>, pawns: impl Iterator<Item = (bool, u8)>) -> Shape {
    let (mut w, mut p): Shape = (whole.collect(), pawns.collect());
    w.sort_unstable();
    p.sort_unstable();
    (w, p)
}

/// The tables of a directory, one an ending: `KPPPvKBP_agh-b.sure`, as
/// `av2-sure --dir` writes them.
#[derive(Default)]
pub struct SureSet {
    tables: HashMap<Shape, Sure>,
}

impl SureSet {
    /// Every `.sure` file of `dir`.  A name or a size that is not an
    /// ending's is an error: half a set must not look like a whole one.
    pub fn open(dir: &std::path::Path) -> std::io::Result<SureSet> {
        let mut tables = HashMap::new();
        for f in std::fs::read_dir(dir)? {
            let path = f?.path();
            if path.extension().is_none_or(|e| e != "sure") {
                continue;
            }
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
            let (ending, files) = stem.split_once('_').unwrap_or((stem, ""));
            let t = Sure::open(ending, &files.replace('-', "/"), &path)?;
            tables.insert(shape(t.whole.iter().copied(), t.pawns.iter().copied()), t);
        }
        Ok(SureSet { tables })
    }

    pub fn len(&self) -> usize {
        self.tables.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    /// White wins this position for sure.  `false`: no table holds it, or its
    /// table does not know.
    pub fn white_wins(&self, fen: &str) -> bool {
        let Some(p) = At::of_fen(fen) else { return false };
        [0u8, 7].iter().any(|&mirror| {
            let whole = p.men().iter().filter(|m| m.kind != P).map(|m| (m.black, m.kind));
            let pawns = p.men().iter().filter(|m| m.kind == P).map(|m| (m.black, (m.at ^ mirror) % 8));
            self.tables.get(&shape(whole, pawns)).is_some_and(|t| t.ask(fen) == Some(true))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// King and queen against king needs no other table: made, kept in a
    /// directory, and found again by the men of a position.
    #[test]
    fn a_directory_of_tables_answers_by_the_men() {
        let dir = std::env::temp_dir().join(format!("av2-sure-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let t = Sure::new("KQvK", "/").unwrap();
        let c = t.make(&crate::Tablebases::open::<&str>(&[]), 2);
        assert!(c.won[0] > 100_000 && c.won[1] > 0, "{c:?}");
        let mut out = std::fs::File::create(dir.join("KQvK_-.sure")).unwrap();
        t.write(&mut out).unwrap();
        drop(out);
        let set = SureSet::open(&dir).unwrap();
        assert_eq!(set.len(), 1);
        let same = ["7k/8/8/8/8/8/8/KQ6 w - - 0 1", "7k/8/8/8/8/8/8/KQ6 b - - 0 1", "8/8/8/8/8/8/1k6/K6Q w - - 0 1"];
        for fen in same {
            assert_eq!(Some(set.white_wins(fen)), t.ask(fen), "{fen}");
        }
        assert!(set.white_wins(same[0]));
        // Black's queen, another man, no position at all.
        for fen in ["kq6/8/8/8/8/8/8/7K b - - 0 1", "7k/8/8/8/8/8/8/KR6 w - - 0 1", "7k/7p/8/8/8/8/8/KQ6 w - - 0 1", "junk"] {
            assert!(!set.white_wins(fen), "{fen}");
        }
        drop(set);
        std::fs::write(dir.join("KRvK_-.sure"), b"short").unwrap();
        assert!(SureSet::open(&dir).is_err(), "a file of another size");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
