//! The finished tables of endings as the site shows them (Max, 29-Dec-2026):
//! the list, and for a position what becomes of it when one of its men
//! stands somewhere else.
//!
//! An ending is finished when both of its files are there: `.sure`, the
//! positions White wins for sure, and `.could`, those White wins if every
//! promotion to an ending that nobody has goes White's way.  A third file,
//! `.share`, holds the part of the positions that White wins (`av2-sure
//! --shares DIR` writes it), so that the list reads no table.

use crate::dtm::{Man, P, Pos};
use crate::sure::{At, Shape, Sure, shape};
use std::collections::HashMap;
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
}

/// A position, and for each of its men (by its square, a1 = 0) the answer
/// with that man on each of the 64 squares, as [`Say::letter`].
#[derive(Debug, PartialEq, Eq)]
pub struct Look {
    pub now: Say,
    pub men: Vec<(u8, String)>,
}

/// Positions looked at for the share of an ending.
const SAMPLE: usize = 1 << 18;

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

/// The finished endings of a directory.
#[derive(Default)]
pub struct Endings {
    /// By name, then by files.
    pub list: Vec<Ending>,
    at: HashMap<Shape, usize>,
}

impl Endings {
    /// The tables of `AV2_ENDGAMES_DIR`; without it, or when they cannot be
    /// read, none.
    pub fn from_env() -> Option<Endings> {
        let dir = std::env::var("AV2_ENDGAMES_DIR").ok().filter(|d| !d.trim().is_empty())?;
        Endings::open(dir.trim().as_ref()).map_err(|e| eprintln!("endings: {dir}: {e}")).ok()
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
            let known = std::fs::read_to_string(path.with_extension("share")).ok().and_then(|s| s.trim().parse::<f64>().ok());
            list.push(Ending {
                sure: Sure::open(name, &files, &sure)?,
                could: Sure::open(name, &files, &path)?,
                name: name.to_string(),
                files,
                share: known.map_or_else(OnceLock::new, OnceLock::from),
            });
        }
        list.sort_by(|a, b| (&a.name, &a.files).cmp(&(&b.name, &b.files)));
        let at = list.iter().enumerate().map(|(i, e)| (shape(e.sure.whole.iter().copied(), e.sure.pawns.iter().copied()), i)).collect();
        Ok(Endings { list, at })
    }

    /// Write the `.share` file of every ending of `dir` without one.
    pub fn write_shares(dir: &Path) -> std::io::Result<usize> {
        let mut n = 0;
        for e in Endings::open(dir)?.list {
            let path = dir.join(e.slug()).with_extension("share");
            if !path.exists() {
                // From one end to the other first: the sample jumps about.
                std::io::copy(&mut std::fs::File::open(path.with_extension("sure"))?, &mut std::io::sink())?;
                std::fs::write(&path, format!("{:.4}\n", e.share()))?;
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
        Look { now: self.say(p), men }
    }

    /// `None`: not the men of a position of one of the endings.
    pub fn look(&self, fen: &str) -> Option<Look> {
        let p = Pos::read(fen)?;
        self.ending(&p)?;
        Some(self.around(&p))
    }

    /// A position of an ending to begin with, White to move and winning:
    /// among a few, the one whose men have the most squares of both kinds.
    /// Where White wins (almost) nothing, any position.
    pub fn example(&self, e: &Ending, seed: u64) -> Option<String> {
        let mut next = numbers(seed.wrapping_add(2));
        let mut best: Option<(usize, u64)> = None;
        let (mut found, mut any) = (0, None);
        for _ in 0..4096 {
            let i = next();
            let p = e.sure.nth(i);
            if p.black || !p.legal() || p.in_check(false) {
                continue;
            }
            any = any.or(Some(i));
            if !e.sure.has(&p) {
                continue;
            }
            let count = |s: &str, c: char| s.chars().filter(|x| *x == c).count();
            let both = self.around(&p).men.iter().map(|(_, s)| count(s, 'w').min(count(s, 'n'))).sum::<usize>();
            if best.is_none_or(|b| both > b.0) {
                best = Some((both, i));
            }
            found += 1;
            if found == 4 {
                break;
            }
        }
        e.sure.fen(best.map(|b| b.1).or(any)?)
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
        assert!(all.look("4k3/8/8/8/8/8/8/3R2K1 w - - 0 1").is_none() && all.look("junk").is_none());

        let first = all.example(e, 0).unwrap();
        assert_eq!(all.look(&first).unwrap().now, Say::Wins, "{first}");
        assert_eq!(all.example(e, 0).unwrap(), first, "the same every time");
        assert_ne!(all.example(e, 1).unwrap(), first);
        let drawn = all.example(all.by_slug("KNvK_-").unwrap(), 0).unwrap();
        assert_eq!(all.look(&drawn).unwrap().now, Say::No, "{drawn}");
        drop(all);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
