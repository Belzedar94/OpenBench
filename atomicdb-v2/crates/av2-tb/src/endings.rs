//! The finished tables of endings as the site shows them (Max, 29-Dec-2026):
//! the list, and for a position what becomes of it when one of its men
//! stands somewhere else, or after each of its moves.
//!
//! An ending is finished when both of its files are there: `.sure`, the
//! positions White wins for sure, and `.could`, those White wins if every
//! promotion to an ending that nobody has goes White's way.  A third file,
//! `.share`, holds the part of the positions that White wins, and a position
//! to begin with (`av2-sure --shares DIR` writes it), so that the list reads
//! no table.

use crate::Tablebases;
use crate::dtm::{Man, P, Pos};
use crate::sure::{At, SYZYGY_MEN, Shape, Sure, shape};
use shakmaty::variant::Atomic;
use shakmaty::{Color, EnPassantMode, Position, fen::Fen, san::SanPlus};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::OnceLock;

/// What the tables say of a position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Say {
    Wins,
    /// White does not win.
    No,
    /// It hangs on an ending that nobody has.
    Unknown,
    /// No such position: two men on a square, or the side to move could take
    /// the king.
    Illegal,
    /// No table holds it.
    NoTable,
}

impl Say {
    pub fn letter(self) -> char {
        match self {
            Say::Wins => 'w',
            Say::No => 'n',
            Say::Unknown => '?',
            Say::Illegal => '.',
            Say::NoTable => '-',
        }
    }
}

pub struct Ending {
    /// `KPPPvKBP`.
    pub name: String,
    /// The files of the pawns, White's first: `agh/b`.
    pub files: String,
    sure: Sure,
    could: Sure,
    share: OnceLock<f64>,
    /// The position to begin with, from its file.
    start: Option<String>,
}

/// A position, and for each of its men (by its square, a1 = 0) the answer
/// with that man on each of the 64 squares, as [`Say::letter`].
#[derive(Debug, PartialEq, Eq)]
pub struct Look {
    pub now: Say,
    pub men: Vec<(u8, String)>,
    /// Its legal moves; of the promotions on a square, the best for the
    /// side that moves.
    pub play: Vec<Move>,
}

/// A legal move, and the position after it.
#[derive(Debug, PartialEq, Eq)]
pub struct Move {
    pub from: u8,
    pub to: u8,
    pub say: Say,
    pub fen: String,
    pub san: String,
}

/// Positions looked at for the share of an ending, and for its start.
const SAMPLE: usize = 1 << 18;
const STARTS: usize = 1500;

/// Numbers that look random and are the same every time.
fn numbers(seed: u64) -> impl FnMut() -> u64 {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 16
    }
}

impl Ending {
    /// `KPPPvKBP_agh-b`, as in the names of its files.
    pub fn slug(&self) -> String {
        format!("{}_{}", self.name, self.files.replace('/', "-"))
    }

    /// The pawns: black or white, and the file from 0.
    pub fn pawns(&self) -> impl Iterator<Item = (bool, u8)> + '_ {
        self.sure.pawns.iter().copied()
    }

    /// The part of the positions that White wins, from a sample: the one of
    /// its file, or counted once.
    pub fn share(&self) -> f64 {
        *self.share.get_or_init(|| {
            let (mut next, mut all, mut won) = (numbers(1), 0u32, 0u32);
            for _ in 0..SAMPLE {
                let p = self.sure.nth(next());
                if p.legal() {
                    all += 1;
                    won += u32::from(self.sure.has(&p));
                }
            }
            f64::from(won) / f64::from(all.max(1))
        })
    }
}

/// An environment variable that says something.
fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|d| !d.trim().is_empty())
}

/// The finished endings of a directory.
#[derive(Default)]
pub struct Endings {
    /// By name, then by files.
    pub list: Vec<Ending>,
    at: HashMap<Shape, usize>,
    /// Syzygy, for what is left after a capture.
    tables: Option<Tablebases>,
}

impl Endings {
    /// The tables of `AV2_ENDGAMES_DIR`; without it, or when they cannot be
    /// read, none.  `AV2_ENDGAMES_SYZYGY` names the Syzygy tables of up to 5
    /// men, `;` between two directories.
    pub fn from_env() -> Option<Endings> {
        let dir = var("AV2_ENDGAMES_DIR")?;
        Endings::with_syzygy(dir.trim().as_ref()).map_err(|e| eprintln!("endings: {dir}: {e}")).ok()
    }

    fn with_syzygy(dir: &Path) -> std::io::Result<Endings> {
        let tables = var("AV2_ENDGAMES_SYZYGY").map(|p| Tablebases::open_list(&p)).filter(Tablebases::is_open);
        Ok(Endings { tables, ..Endings::open(dir)? })
    }

    pub fn open(dir: &Path) -> std::io::Result<Endings> {
        let mut list = Vec::new();
        for f in std::fs::read_dir(dir)? {
            let path = f?.path();
            let sure = path.with_extension("sure");
            if path.extension().is_none_or(|e| e != "could") || !sure.exists() {
                continue;
            }
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
            let (name, files) = stem.split_once('_').unwrap_or((stem, ""));
            let files = files.replace('-', "/");
            let kept = std::fs::read_to_string(path.with_extension("share")).unwrap_or_default();
            let known = kept.lines().next().and_then(|s| s.trim().parse::<f64>().ok());
            list.push(Ending {
                sure: Sure::open(name, &files, &sure)?,
                could: Sure::open(name, &files, &path)?,
                name: name.to_string(),
                files,
                share: known.map_or_else(OnceLock::new, OnceLock::from),
                start: kept.lines().nth(1).map(String::from),
            });
        }
        list.sort_by(|a, b| (&a.name, &a.files).cmp(&(&b.name, &b.files)));
        let at = list.iter().enumerate().map(|(i, e)| (shape(e.sure.whole.iter().copied(), e.sure.pawns.iter().copied()), i)).collect();
        Ok(Endings { list, at, tables: None })
    }

    /// Write the `.share` file of every ending of `dir` without one.
    pub fn write_shares(dir: &Path) -> std::io::Result<usize> {
        let mut n = 0;
        let all = Endings::with_syzygy(dir)?;
        for e in &all.list {
            let path = dir.join(e.slug()).with_extension("share");
            if e.start.is_none() {
                // From one end to the other first: the sample jumps about.
                for table in ["sure", "could"] {
                    std::io::copy(&mut std::fs::File::open(path.with_extension(table))?, &mut std::io::sink())?;
                }
                std::fs::write(&path, format!("{:.4}\n{}\n", e.share(), all.best_of(e, STARTS).unwrap_or_default()))?;
                n += 1;
            }
        }
        Ok(n)
    }

    pub fn by_slug(&self, slug: &str) -> Option<&Ending> {
        self.list.iter().find(|e| e.slug() == slug)
    }

    /// The ending of a position, or of its mirror image.
    fn ending(&self, p: &At) -> Option<&Ending> {
        [0u8, 7].iter().find_map(|&mirror| {
            let whole = p.men().iter().filter(|m| m.kind != P).map(|m| (m.black, m.kind));
            let pawns = p.men().iter().filter(|m| m.kind == P).map(|m| (m.black, (m.at ^ mirror) % 8));
            self.at.get(&shape(whole, pawns)).map(|i| &self.list[*i])
        })
    }

    fn say(&self, p: &At) -> Say {
        if !p.legal() {
            return Say::Illegal;
        }
        if p.n <= SYZYGY_MEN + 1
            && let Some(tables) = self.tables.as_ref().and_then(|t| t.tables.as_ref())
            && let Some(w) = p.shakmaty().and_then(|q| tables.probe_wdl_after_zeroing(&q).ok()).map(i32::from)
        {
            return if w == if p.black { -2 } else { 2 } { Say::Wins } else { Say::No };
        }
        let Some((e, q)) = self.ending(p).and_then(|e| Some((e, e.sure.fit(p)?))) else { return Say::NoTable };
        match (e.sure.has(&q), e.could.has(&q)) {
            (true, _) => Say::Wins,
            (_, false) => Say::No,
            _ => Say::Unknown,
        }
    }

    fn around(&self, p: &At) -> Look {
        let with = |i: usize, at: u8| {
            let mut q = *p;
            q.men[i] = Man { at, ..q.men[i] };
            self.say(&q)
        };
        let men = (0..p.n).map(|i| (p.men[i].at, (0..64).map(|s| with(i, s).letter()).collect())).collect();
        Look { now: self.say(p), men, play: Vec::new() }
    }

    /// What becomes of a position that a move led to; a position that no
    /// table holds is looked at for `depth` moves.
    fn known(&self, q: &Atomic, depth: u8) -> Say {
        let board = q.board();
        for (color, say) in [(Color::White, Say::No), (Color::Black, Say::Wins)] {
            if (board.kings() & board.by_color(color)).is_empty() {
                return say;
            }
        }
        if board.occupied().count() == 2 {
            return Say::No;
        }
        // The tables know nothing of a pawn that can be taken in passing.
        let passing = q.ep_square(EnPassantMode::Legal).is_some();
        if !passing {
            let p: Option<At> = Pos::read(&Fen::from_position(q, EnPassantMode::Legal).to_string());
            match p.map_or(Say::NoTable, |p| self.say(&p)) {
                Say::NoTable if depth > 0 => {}
                say => return say,
            }
        }
        let depth = if passing { depth } else { depth - 1 };
        let (wanted, other) = if q.turn() == Color::White { (Say::Wins, Say::No) } else { (Say::No, Say::Wins) };
        let (mut moves, mut unknown) = (0, false);
        for m in q.legal_moves() {
            let mut r = q.clone();
            r.play_unchecked(m);
            moves += 1;
            match self.known(&r, depth) {
                say if say == wanted => return say,
                say => unknown |= say != other,
            }
        }
        match (unknown, moves) {
            (true, _) => Say::Unknown,
            // Mated, or no move at all.
            (_, 0) if q.turn() == Color::Black && q.is_check() => Say::Wins,
            (_, 0) => Say::No,
            _ => other,
        }
    }

    /// The legal moves of a position of which `now` is the answer.
    fn moves(&self, q: &Atomic, now: Say) -> Vec<Move> {
        let white = q.turn() == Color::White;
        let (wanted, other) = if white { (Say::Wins, Say::No) } else { (Say::No, Say::Wins) };
        let mut best: BTreeMap<(u8, u8), ((u8, u8), Move)> = BTreeMap::new();
        for m in q.legal_moves() {
            let Some(from) = m.from() else { continue };
            let mut r = q.clone();
            r.play_unchecked(m);
            let say = match self.known(&r, 1) {
                Say::Wins => Say::Wins,
                Say::No => Say::No,
                _ => Say::Unknown,
            };
            let at = (u8::from(from), u8::from(m.to()));
            let good = if say == wanted { 2 } else { u8::from(say != other) };
            let rank = (good, m.promotion().map_or(0, |r| r as u8));
            if best.get(&at).is_none_or(|b| rank > b.0) {
                let fen = Fen::from_position(&r, EnPassantMode::Legal).to_string();
                let san = SanPlus::from_move(q.clone(), m).to_string();
                best.insert(at, (rank, Move { from: at.0, to: at.1, say, fen, san }));
            }
        }
        let mut moves: Vec<Move> = best.into_values().map(|b| b.1).collect();
        // What the answer for the position itself says of the moves that no
        // table knows.
        let open = moves.iter().filter(|m| m.say == Say::Unknown).count();
        let rest = if now == other {
            Some(other)
        } else if now == wanted && open == 1 && moves.iter().all(|m| m.say != wanted) {
            Some(wanted)
        } else {
            None
        };
        if let Some(rest) = rest {
            moves.iter_mut().filter(|m| m.say == Say::Unknown).for_each(|m| m.say = rest);
        }
        moves
    }

    /// `None`: no position.
    pub fn look(&self, fen: &str) -> Option<Look> {
        let (men, rest) = fen.split_once(' ')?;
        // A king is gone, or everything but the kings: the game is over.
        let left: Vec<char> = men.chars().filter(char::is_ascii_alphabetic).collect();
        let over = match (left.contains(&'K'), left.contains(&'k')) {
            (true, true) if left.len() == 2 => Some(Say::No),
            (true, false) => Some(Say::Wins),
            (false, true) => Some(Say::No),
            _ => None,
        };
        if let Some(now) = over {
            return Some(Look { now, men: Vec::new(), play: Vec::new() });
        }
        let side = rest.split(' ').next()?;
        let mut look = self.around(&Pos::read(&format!("{men} {side} - -"))?);
        if let Some(q) = crate::atomic_position(fen).filter(|_| look.now != Say::Illegal) {
            look.now = self.known(&q, 0);
            look.play = self.moves(&q, look.now);
        }
        Some(look)
    }

    /// A position of an ending to begin with: the one of its file, or the
    /// best of a few.
    pub fn example(&self, e: &Ending) -> Option<String> {
        e.start.clone().or_else(|| self.best_of(e, 4))
    }

    /// Of `n` positions with White to move and winning, the one that shows
    /// the most: moves of both kinds, and men for which some squares, but not
    /// most, change the result.  Where White wins (almost) nothing, any
    /// position.
    fn best_of(&self, e: &Ending, n: usize) -> Option<String> {
        let mut next = numbers(2);
        let mut best: Option<(i32, String)> = None;
        let (mut found, mut any) = (0, None);
        for _ in 0..4096.max(16 * n) {
            let i = next();
            let p = e.sure.nth(i);
            if p.black || !p.legal() || p.in_check(false) {
                continue;
            }
            any = any.or(Some(i));
            if !e.sure.has(&p) {
                continue;
            }
            let Some((fen, look)) = e.sure.fen(i).and_then(|f| Some((f.clone(), self.look(&f)?))) else { continue };
            let moves = |say: Say| look.play.iter().filter(|m| m.say == say).count().min(3) as i32;
            let count = |s: &str, c: char| s.chars().filter(|x| *x == c).count() as i32;
            let some: i32 =
                look.men.iter().map(|(_, s)| if count(s, 'n') > 24 { 0 } else { count(s, 'n').min(4) - count(s, '?').min(4) }).sum();
            let score = 3 * moves(Say::Wins).min(moves(Say::No)) + some;
            if best.as_ref().is_none_or(|b| score > b.0) {
                best = Some((score, fen));
            }
            found += 1;
            if found == n {
                break;
            }
        }
        best.map(|b| b.1).or_else(|| e.sure.fen(any?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// King and queen against king is an ending without a promotion: both
    /// of its tables are the same.
    #[test]
    fn a_man_on_every_square() {
        let dir = std::env::temp_dir().join(format!("av2-endings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let t = Sure::new("KQvK", "/").unwrap();
        t.make(&crate::Tablebases::open::<&str>(&[]), 2);
        for kind in ["sure", "could"] {
            t.write(&mut std::fs::File::create(dir.join(format!("KQvK_-.{kind}"))).unwrap()).unwrap();
        }
        // King and knight against king: nobody wins.
        let none = Sure::new("KNvK", "/").unwrap();
        none.make(&crate::Tablebases::open::<&str>(&[]), 2);
        for kind in ["sure", "could"] {
            none.write(&mut std::fs::File::create(dir.join(format!("KNvK_-.{kind}"))).unwrap()).unwrap();
        }
        // An ending with one file is not finished.
        std::fs::write(dir.join("KRvK_-.sure"), b"").unwrap();
        let all = Endings::open(&dir).unwrap();
        assert_eq!(all.list.len(), 2);
        let e = all.by_slug("KQvK_-").unwrap();
        assert!((0.5..1.0).contains(&e.share()), "{}", e.share());
        assert_eq!((Endings::write_shares(&dir).unwrap(), Endings::write_shares(&dir).unwrap()), (2, 0));
        let kept = Endings::open(&dir).unwrap();
        let known = kept.by_slug("KQvK_-").unwrap().share.get().copied().unwrap();
        assert!((known - e.share()).abs() < 1e-4, "{known}");
        drop(kept);

        // White to move: the king on g1, the queen on d1, the black king on e8.
        let fen = "4k3/8/8/8/8/8/8/3Q2K1 w - - 0 1";
        let l = all.look(fen).unwrap();
        assert_eq!(l.now, if t.ask(fen).unwrap() { Say::Wins } else { Say::No });
        assert_eq!(l.men.len(), 3);
        for (from, squares) in &l.men {
            assert_eq!(squares.len(), 64);
            assert_eq!(squares.as_bytes()[*from as usize], l.now.letter() as u8, "where it stands now");
            for other in l.men.iter().map(|m| m.0).filter(|s| s != from) {
                assert_eq!(squares.as_bytes()[other as usize], b'.', "two men on a square");
            }
        }
        // Each square is the answer for that position.
        let queen = &l.men.iter().find(|m| m.0 == 3).unwrap().1;
        assert_eq!(queen.as_bytes()[0] == b'w', t.ask("4k3/8/8/8/8/8/8/Q5K1 w - - 0 1").unwrap());
        // A position the side to move wins by taking the king is none.
        assert_eq!(all.look("3k4/8/8/8/8/8/8/3Q2K1 w - - 0 1").unwrap().now, Say::Illegal);
        assert_eq!(all.look("4k3/8/8/8/8/8/8/3R2K1 w - - 0 1").unwrap().now, Say::NoTable);
        assert!(all.look("junk").is_none() && all.look("4k3/8/8/8/8/8/8/3Q2K1").is_none());

        // The moves: the queen takes the king's neighbour, or keeps the win.
        assert!(l.play.iter().all(|m| [3, 6].contains(&m.from) && m.fen.contains(" b ")), "{:?}", l.play);
        for m in &l.play {
            let after = all.look(&m.fen).unwrap();
            assert_eq!(after.now, m.say, "{}", m.fen);
        }
        if l.now == Say::Wins {
            assert!(l.play.iter().any(|m| m.say == Say::Wins));
        }
        // A capture that takes the king along ends the game.
        let end = all.look("3qk3/8/8/8/8/8/8/3Q2K1 w - - 0 1").unwrap();
        assert_eq!(end.now, Say::NoTable);
        let takes = end.play.iter().find(|m| (m.from, m.to) == (3, 59)).unwrap();
        assert_eq!((takes.say, takes.san.as_str()), (Say::Wins, "Qxd8#"), "{}", takes.fen);
        assert_eq!(all.look(&takes.fen).unwrap(), Look { now: Say::Wins, men: vec![], play: vec![] });

        // The last two men explode: only the kings are left.
        let end = all.look("k2q4/8/8/8/8/8/8/3Q2K1 w - - 0 1").unwrap();
        let takes = end.play.iter().find(|m| (m.from, m.to) == (3, 59)).unwrap();
        assert_eq!(takes.say, Say::No, "{}", takes.fen);
        assert_eq!(all.look(&takes.fen).unwrap(), Look { now: Say::No, men: vec![], play: vec![] });

        let first = all.example(e).unwrap();
        assert_eq!(all.look(&first).unwrap().now, Say::Wins, "{first}");
        assert_eq!(all.example(e).unwrap(), first, "the same every time");
        let drawn = all.example(all.by_slug("KNvK_-").unwrap()).unwrap();
        assert_eq!(all.look(&drawn).unwrap().now, Say::No, "{drawn}");
        drop(all);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
