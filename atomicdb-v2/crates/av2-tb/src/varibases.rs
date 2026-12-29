//! How many plies a won ending takes, by aiorla's tables (varibases, `dtw`:
//! <https://github.com/aiorla/varibases>; jean asked for lengths on
//! 27-Dec-2026, the tables came on 29-Dec-2026).
//!
//! The Syzygy tables say who wins, not how long it takes.  `reader` is
//! aiorla's own file, unchanged; what a table leaves out for Atomic
//! (captures, promotions to a queen, a game that is over) follows varibases'
//! `tables.rs` and `rules.rs`.
//!
//! The length counts no 50-move rule, as Syzygy's sign does not either.

#[rustfmt::skip]
#[allow(clippy::all)]
pub mod reader;

use memmap2::Mmap;
use reader::{Counts, Dtw, Kind, Table};
use shakmaty::variant::Atomic;
use shakmaty::{Color, Position, Role};
use std::collections::HashMap;
use std::io;
use std::path::Path;

/// How many endings of so many men there are.
const ENDINGS: [(usize, usize); 4] = [(3, 5), (4, 30), (5, 110), (6, 365)];

/// The tables of a folder.
pub struct Lengths {
    tables: HashMap<Counts, (Table, Mmap)>,
}

impl Lengths {
    /// Every `*.atomic.dtw.vbt` of `dir`.  One that is damaged is an error.
    pub fn open(dir: &Path) -> io::Result<Lengths> {
        let mut tables = HashMap::new();
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            if !entry.file_name().to_string_lossy().ends_with(".atomic.dtw.vbt") {
                continue;
            }
            let bad = |e: String| io::Error::new(io::ErrorKind::InvalidData, format!("{}: {e}", entry.path().display()));
            // SAFETY: the table files are installed once, read-only, and never
            // modified or truncated while the service runs.
            let bytes = unsafe { Mmap::map(&std::fs::File::open(entry.path())?)? };
            let table = Table::open(&bytes).map_err(bad)?;
            if (table.game.as_str(), table.kind) != ("atomic", Kind::Dtw) {
                return Err(bad("a table of another kind".into()));
            }
            tables.insert(table.counts, (table, bytes));
        }
        Ok(Lengths { tables })
    }

    pub fn len(&self) -> usize {
        self.tables.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    /// Every ending of up to so many men is here.
    pub fn men(&self) -> usize {
        let men = |c: &Counts| c.as_flattened().iter().map(|&n| usize::from(n)).sum::<usize>();
        let here = |n: usize| self.tables.keys().filter(|c| men(c) == n).count();
        ENDINGS.iter().take_while(|&&(n, all)| here(n) == all).last().map_or(0, |e| e.0)
    }

    /// The plies to mate of a won or lost position (odd: the side to move
    /// wins); `None` for a draw, for what no table holds and for a position
    /// with a castling right or an en passant square, as with Syzygy.
    pub fn mate(&self, fen: &str) -> Option<u16> {
        if !crate::is_applicable(fen, reader::MOST_PIECES) {
            return None;
        }
        match self.look(&crate::atomic_position(fen)?)? {
            Dtw::Win(n) => u16::try_from(2 * n - 1).ok(),
            Dtw::Loss(n) => u16::try_from(2 * n).ok(),
            Dtw::Draw => None,
        }
    }

    fn look(&self, pos: &Atomic) -> Option<Dtw> {
        let moves = pos.legal_moves();
        if pos.is_variant_end() || moves.is_empty() && pos.is_check() {
            return Some(Dtw::Loss(0));
        }
        if moves.is_empty() || pos.board().occupied() == pos.board().kings() {
            return Some(Dtw::Draw);
        }
        let mut best = Dtw::Loss(0);
        let mut told = false;
        for &m in &moves {
            // A table does not tell what these settle.
            if m.is_capture() || m.promotion() == Some(Role::Queen) {
                let mut after = pos.clone();
                after.play_unchecked(m);
                best = better(best, before(self.look(&after)?));
            } else if !told {
                best = better(best, self.told(pos)?);
                told = true;
            }
        }
        Some(best)
    }

    fn told(&self, pos: &Atomic) -> Option<Dtw> {
        let board = pos.board();
        let set = |side: usize, kind: usize| u64::from(board.by_piece(Role::ALL[kind].of(Color::from_white(side == 0))));
        let counts: Counts = std::array::from_fn(|side| std::array::from_fn(|kind| set(side, kind).count_ones() as u8));
        let (counts, to_move, swapped) = reader::upright(&counts, usize::from(pos.turn().is_black()));
        let (table, bytes) = self.tables.get(&counts)?;
        Some(Dtw::of(table.sides[to_move].get(bytes, swapped, |side, kind| set(side ^ usize::from(swapped), kind))))
    }
}

/// What a position is worth to the side that moves there.
fn before(d: Dtw) -> Dtw {
    match d {
        Dtw::Win(n) => Dtw::Loss(n),
        Dtw::Draw => Dtw::Draw,
        Dtw::Loss(n) => Dtw::Win(n + 1),
    }
}

/// The better for the side to move: the quicker win, the slower loss.
fn better(a: Dtw, b: Dtw) -> Dtw {
    let worth = |d: Dtw| match d {
        Dtw::Win(n) => i64::from(u32::MAX) - i64::from(n),
        Dtw::Draw => 0,
        Dtw::Loss(n) => i64::from(n) - i64::from(u32::MAX),
    };
    if worth(a) < worth(b) { b } else { a }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shakmaty::{CastlingMode, EnPassantMode, Setup, Square, fen::Fen};

    fn three() -> Lengths {
        Lengths::open(Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/varibases"))).unwrap()
    }

    #[test]
    fn known_endings() {
        let t = three();
        assert_eq!((t.len(), t.men()), (5, 3));
        // The same position with the colours turned round, and its mirror image.
        let m = t.mate("7k/8/8/8/8/8/8/KQ6 w - - 0 1");
        assert!(m.is_some_and(|m| m % 2 == 1), "{m:?}");
        assert_eq!(t.mate("kq6/8/8/8/8/8/8/7K b - - 0 1"), m);
        assert_eq!(t.mate("k7/8/8/8/8/8/8/6QK w - - 0 1"), m);
        assert_eq!(t.mate("8/8/8/8/8/8/1k6/K6N w - - 0 1"), None, "a draw");
        assert_eq!(t.mate("7k/8/8/8/8/8/N7/KQ6 w - - 0 1"), None, "no table");
        assert_eq!(t.mate("8/8/8/8/8/8/1k6/K6Q w K - 0 1"), None);
        assert_eq!(t.mate("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w - - 0 1"), None);
    }

    /// Positions of a queen or a pawn against the bare king: the value is the
    /// best of the moves', each looked up by itself.
    #[test]
    fn each_position_follows_from_its_moves() {
        let t = three();
        let (mut won, mut longest) = (0, 0);
        for role in [Role::Queen, Role::Pawn] {
            for i in (0..2 * 64 * 64 * 64u32).step_by(7) {
                let [a, b, c] = [i / 2 % 64, i / 128 % 64, i / 8192].map(Square::new);
                if a == b || b == c || a == c {
                    continue;
                }
                let mut s = Setup::empty();
                s.turn = Color::from_white(i % 2 == 0);
                s.board.set_piece_at(a, Role::King.of(Color::White));
                s.board.set_piece_at(b, Role::King.of(Color::Black));
                s.board.set_piece_at(c, role.of(Color::White));
                let Ok(pos) = s.position::<Atomic>(CastlingMode::Standard) else { continue };
                let fen = Fen::from_position(&pos, EnPassantMode::Legal).to_string();
                let mut best = None;
                for m in pos.legal_moves() {
                    let mut after = pos.clone();
                    after.play_unchecked(m);
                    let v = before(t.look(&after).unwrap());
                    best = Some(best.map_or(v, |x| better(x, v)));
                }
                let end = if pos.is_check() { Dtw::Loss(0) } else { Dtw::Draw };
                assert_eq!(t.look(&pos).unwrap(), best.unwrap_or(end), "{fen}");
                let plies = t.mate(&fen);
                won += u32::from(plies.is_some());
                longest = longest.max(plies.unwrap_or(0));
            }
        }
        assert!(won > 20_000 && (20..40).contains(&longest), "{won} {longest}");
    }
}
