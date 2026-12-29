//! The men of an ending and their moves, for the tables of `sure` (at most a
//! few men, no castling).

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
