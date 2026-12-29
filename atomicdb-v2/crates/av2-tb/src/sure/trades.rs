//! What a promotion is worth without an engine (jean, 29-Dec-2026): White
//! often gives the new queen for a pawn, and what is left is a smaller ending
//! that a table knows.
//!
//! A small and-or search, a few plies deep: any White move, every Black move.
//! It ends at a finished game, in Syzygy, or in one of our tables of pawns.
//! It only ever says "won for sure" or nothing.

use super::*;
use shakmaty::variant::Atomic;
use shakmaty::{Color, EnPassantMode, Move, Position};

/// The tables of kings and pawns of some folders, by the files of the pawns.
pub struct Trades<'a> {
    own: HashMap<(u32, u32), Sure>,
    tb: &'a crate::Tablebases,
}

/// Four bits a file: how many pawns stand on it.
fn files(squares: impl Iterator<Item = u8>) -> u32 {
    squares.fold(0, |n, at| n + (1 << (4 * (at % 8))))
}

fn turned(files: u32) -> u32 {
    (0..8).fold(0, |n, f| n | (files >> (4 * f) & 15) << (4 * (7 - f)))
}

impl<'a> Trades<'a> {
    /// Every `K…PvK…P_files.sure` of the folders; the first one counts.
    pub fn open(dirs: &[&std::path::Path], tb: &'a crate::Tablebases) -> std::io::Result<Self> {
        let mut own = HashMap::new();
        for dir in dirs {
            for path in std::fs::read_dir(dir)?.map(|e| e.map(|e| e.path())) {
                let path = path?;
                let Some((name, at)) = path.file_name().and_then(|n| n.to_str()?.strip_suffix(".sure")?.split_once('_')) else { continue };
                if !name.bytes().all(|c| matches!(c, b'K' | b'P' | b'v')) {
                    continue;
                }
                let s = Sure::open(name, &at.replace('-', "/"), &path)?;
                let of = |black: bool| files(s.pawns.iter().filter(|p| p.0 == black).map(|p| p.1));
                own.entry((of(false), of(true))).or_insert(s);
            }
        }
        Ok(Trades { own, tb })
    }

    pub fn len(&self) -> usize {
        self.own.len()
    }

    pub fn is_empty(&self) -> bool {
        self.own.is_empty()
    }

    /// Whether White wins, where that is known without a move.
    fn leaf(&self, p: &Atomic) -> Option<bool> {
        let board = p.board();
        for (color, wins) in [(Color::White, false), (Color::Black, true)] {
            if (board.kings() & board.by_color(color)).is_empty() {
                return Some(wins);
            }
        }
        if p.ep_square(EnPassantMode::Legal).is_some() {
            return None;
        }
        let men = board.occupied().count();
        if men == 2 {
            return Some(false);
        }
        if men <= SYZYGY_MEN + 1 {
            let wdl = self.tb.tables.as_ref()?.probe_wdl_after_zeroing(p).map(i32::from).ok()?;
            return Some(wdl == if p.turn() == Color::Black { -2 } else { 2 });
        }
        if men > MEN || board.occupied() != board.pawns() | board.kings() {
            return None;
        }
        let of = |color: Color| files((board.pawns() & board.by_color(color)).into_iter().map(|s| s as u8));
        let (w, b) = (of(Color::White), of(Color::Black));
        let table = self.own.get(&(w, b)).or_else(|| self.own.get(&(turned(w), turned(b))))?;
        let mut q = Pos { men: [Man::default(); MEN], n: men, black: p.turn() == Color::Black };
        for (i, at) in board.occupied().into_iter().enumerate() {
            let black = board.by_color(Color::Black).contains(at);
            q.men[i] = Man { black, kind: if board.kings().contains(at) { K } else { P }, at: at as u8 };
        }
        // "Not sure" is no answer.
        table.has(&table.fit(&q)?).then_some(true)
    }

    fn wins(&self, p: &Atomic, plies: u8, left: &mut u32) -> bool {
        if let Some(v) = self.leaf(p) {
            return v;
        }
        if plies == 0 || *left == 0 {
            return false;
        }
        *left -= 1;
        let white = p.turn() == Color::White;
        let mut moves = p.legal_moves();
        if moves.is_empty() {
            return !white && p.is_check();
        }
        if white {
            moves.sort_by_key(|m| !m.is_capture());
        }
        let after = |m: Move| {
            let mut q = p.clone();
            q.play_unchecked(m);
            q
        };
        for m in moves {
            let q = after(m);
            // White's last move has to take something or give check.
            let idle = white && plies == 1 && !m.is_capture() && !q.is_check();
            let won = !idle && if white && plies == 1 { self.now(&q) } else { self.wins(&q, plies - 1, left) };
            if won == white {
                return white;
            }
        }
        !white
    }

    /// Won already, with Black to move: known, or mate.
    fn now(&self, q: &Atomic) -> bool {
        self.leaf(q).unwrap_or_else(|| q.is_check() && q.legal_moves().is_empty())
    }

    /// The plies White needs at most to reach what is known as won: `None`
    /// when `most` plies or `nodes` positions show nothing.
    pub fn won(&self, fen: &str, most: u8, nodes: u32) -> Option<u8> {
        let p = crate::atomic_position(fen)?;
        let mut left = nodes;
        (0..=most).find(|plies| self.wins(&p, *plies, &mut left))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_files_of_pawns_turn_around() {
        let abh = files([8u8, 9, 15].into_iter());
        assert_eq!(turned(abh), files([8u8, 14, 15].into_iter()));
        assert_eq!(turned(turned(abh)), abh);
    }

    #[test]
    fn a_mate_counts_and_a_loss_does_not() {
        let tb = crate::Tablebases::open::<&str>(&[]);
        let t = Trades::open(&[], &tb).expect("no folder");
        // The queen takes the pawn next to the king, with too many men for a table.
        let won = "k7/1p6/8/8/8/pp6/PP6/K6Q w - - 0 1";
        assert_eq!(t.won(won, 2, 1000), Some(1));
        // Black takes first.
        let lost = "7q/1p6/k7/8/8/pp6/PP6/K7 b - - 0 1";
        assert_eq!(t.won(lost, 2, 1000), None);
    }
}
