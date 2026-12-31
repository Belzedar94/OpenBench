//! The positions of a walked proof in a file, and a folder of such files (the
//! proof cache; math_god, 31-Dec-2026).
//!
//! A proof keeps only the winner's moves, so any question about one of its
//! positions costs the whole walk.  A pack holds the answers: one entry for
//! every position with the winner to move, sorted by the hash of the position,
//! found with a few small reads.  Packs can go at any time: the proof stays
//! where it is, and walking it again makes the pack again.
//!
//! ```text
//! {"pack":1,"proof":…,"root":…,…}\n    the header, JSON
//! hash[16] length:u16 move:u16 how:u8 holds:u8 0 0    24 bytes a position
//! ```

use super::*;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

const ENTRY: usize = 24;
const NO_MOVE: u16 = u16::MAX;
/// The header is looked for in this many bytes.
const HEAD: usize = 4_096;
/// A pack's file time moves at most this often.
const TOUCH: Duration = Duration::from_secs(3_600);
const NAME: &str = "pack";

type Hash = [u8; 16];

/// Everything that makes two positions one.
fn hash(s: &Setup) -> Hash {
    let mut h = Sha256::new();
    for r in Role::ALL {
        h.update(u64::from(s.board.by_role(r)).to_le_bytes());
    }
    h.update(u64::from(s.board.white()).to_le_bytes());
    h.update(u64::from(s.castling_rights).to_le_bytes());
    h.update([s.turn.is_white() as u8, s.ep_square.map_or(64, |sq| sq as u8)]);
    h.finalize()[..16].try_into().expect("sixteen bytes")
}

fn entry(h: &Hash, s: &Step) -> [u8; ENTRY] {
    let mut e = [0; ENTRY];
    e[..16].copy_from_slice(h);
    e[16..18].copy_from_slice(&(s.length.min(u32::from(u16::MAX)) as u16).to_le_bytes());
    e[18..20].copy_from_slice(&s.mv.map_or(NO_MOVE, |m| number(m) as u16).to_le_bytes());
    e[20] = s.how as u8;
    e[21] = s.holds as u8;
    e
}

fn read_at(f: &File, buf: &mut [u8], at: u64) -> std::io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::read_exact_at(f, buf, at);
    #[cfg(windows)]
    {
        let n = std::os::windows::fs::FileExt::seek_read(f, buf, at)?;
        if n == buf.len() { Ok(()) } else { Err(std::io::ErrorKind::UnexpectedEof.into()) }
    }
}

/// An open pack.
pub struct Pack {
    file: File,
    start: u64,
    entries: u64,
    root: Atomic,
    attacker: Color,
    /// The header's length and tablebase pieces.
    pub moves: u32,
    pub tablebases: usize,
    /// What the maker calls the proof.
    pub proof: u64,
}

impl Pack {
    /// Writes the pack of a walked proof.
    pub fn write(w: &Walked, proof: u64, to: &Path) -> std::io::Result<()> {
        let mut all: Vec<[u8; ENTRY]> = Vec::with_capacity(w.proven.len());
        for (place, s) in &w.proven {
            let (place, turned) = normal(place.clone(), true);
            let s = Step { mv: s.mv.map(|m| moved(m, |sq| turned.square(sq))), ..*s };
            all.push(entry(&hash(&place), &s));
        }
        // Images of one position, each with its own win: the shortest.
        all.sort_unstable_by_key(|e| (<Hash>::try_from(&e[..16]).expect("a hash"), u16::from_le_bytes([e[16], e[17]])));
        all.dedup_by(|b, a| a[..16] == b[..16]);
        let head = json!({"pack": 1, "proof": proof, "root": show(&w.root), "attacker": if w.attacker_white { "white" } else { "black" },
            "moves": w.moves, "tablebases": w.tablebases, "entries": all.len()});
        let mut out = BufWriter::new(File::create(to)?);
        writeln!(out, "{head}")?;
        for e in &all {
            out.write_all(e)?;
        }
        out.flush()
    }

    pub fn open(path: &Path) -> Result<Pack, String> {
        let file = File::open(path).map_err(|e| e.to_string())?;
        let size = file.metadata().map_err(|e| e.to_string())?.len();
        let mut head = vec![0; HEAD.min(size as usize)];
        read_at(&file, &mut head, 0).map_err(|e| e.to_string())?;
        let end = head.iter().position(|b| *b == b'\n').ok_or("no header line")?;
        let v: serde_json::Value = serde_json::from_slice(&head[..end]).map_err(|e| e.to_string())?;
        let number = |k: &str| v[k].as_u64().ok_or(format!("a bad {k}"));
        if number("pack")? != 1 {
            return Err("another version".into());
        }
        let (start, entries) = (end as u64 + 1, number("entries")?);
        if entries.checked_mul(ENTRY as u64).and_then(|n| n.checked_add(start)) != Some(size) {
            return Err("cut short".into());
        }
        let root = position(v["root"].as_str().ok_or("a bad root")?).ok_or("a bad root")?;
        let attacker = if v["attacker"] == "white" { Color::White } else { Color::Black };
        let (moves, tablebases) = (number("moves")? as u32, number("tablebases")? as usize);
        Ok(Pack { file, start, entries, root, attacker, moves, tablebases, proof: number("proof")? })
    }

    pub fn root_fen(&self) -> String {
        show(&self.root)
    }

    pub fn white_wins(&self) -> bool {
        self.attacker == Color::White
    }

    fn at(&self, i: u64) -> Option<[u8; ENTRY]> {
        let mut e = [0; ENTRY];
        read_at(&self.file, &mut e, self.start + i * ENTRY as u64).ok()?;
        Some(e)
    }

    /// Hashes are spread evenly, so a look goes where the hash should be, and
    /// halves the rest when that does not end it soon.
    fn find(&self, h: &Hash) -> Option<[u8; ENTRY]> {
        let first = |b: &[u8]| u64::from_be_bytes(b[..8].try_into().expect("eight bytes"));
        let (mut lo, mut hi) = (0, self.entries);
        let (mut low, mut high) = (0u64, u64::MAX);
        let want = first(h);
        for turn in 0.. {
            if lo >= hi {
                return None;
            }
            let part = u128::from(want.saturating_sub(low)) * u128::from(hi - lo) / (u128::from(high - low) + 1);
            let i = if turn < 8 { lo + (part as u64).min(hi - lo - 1) } else { lo + (hi - lo) / 2 };
            let e = self.at(i)?;
            match e[..16].cmp(&h[..]) {
                std::cmp::Ordering::Equal => return Some(e),
                std::cmp::Ordering::Less => (lo, low) = (i + 1, first(&e)),
                std::cmp::Ordering::Greater => (hi, high) = (i, first(&e)),
            }
        }
        None
    }

    fn step(&self, pos: &Atomic) -> Option<Step> {
        let (place, turned) = known_by(pos, true);
        let e = self.find(&hash(&place))?;
        let two = |i: usize| u16::from_le_bytes([e[i], e[i + 1]]);
        let how = [How::Table, How::AtOnce, How::InTwo, How::Move][usize::from(e[20].min(3))];
        let mv = pos.legal_moves().into_iter().find(|m| number(moved(*m, |sq| turned.square(sq))) == u32::from(two(18)));
        (mv.is_some() || two(18) == NO_MOVE).then_some(Step { length: two(16).into(), holds: e[21].into(), how, mv })
    }

    /// Can a line from the root reach this position, going by its pieces?
    fn reaches(&self, pos: &Atomic) -> bool {
        Color::ALL.into_iter().all(|c| {
            let count = |p: &Atomic, r: Role| p.board().by_piece(r.of(c)).count();
            let pawns = count(&self.root, Role::Pawn);
            let Some(gone) = pawns.checked_sub(count(pos, Role::Pawn)) else { return false };
            let more: usize = Role::ALL[1..].iter().map(|&r| count(pos, r).saturating_sub(count(&self.root, r))).sum();
            more <= gone
        })
    }

    /// What the proof plays from a position, as [`Walked::see`], but nothing
    /// where the tablebases speak for the loser's side: a pack is asked about
    /// positions of other lines too, and only they know which of them are won.
    pub fn see(&self, fen: &str) -> Option<Seen> {
        let pos = position(fen)?;
        if !self.reaches(&pos) {
            return None;
        }
        let seen = Book { attacker: self.attacker, tablebases: self.tablebases, step: &|p| self.step(p) }.see(&pos)?;
        (seen.winner_to_move || !seen.table).then_some(seen)
    }
}

/// What [`Packs`] knows of a proof.
pub enum Opened {
    Here(Arc<Pack>),
    /// Being unpacked, or in the row for it.
    Soon,
    /// It cannot be opened, and why.
    Never(String),
}

/// A folder of packs with a size it does not pass: when a new one needs room,
/// the ones nobody looked at for the longest time go.
pub struct Packs {
    dir: PathBuf,
    room: u64,
    /// Positions with the winner to move a proof may have.
    most: usize,
    state: Mutex<State>,
    /// One walk at a time.
    turn: Mutex<()>,
}

#[derive(Default)]
struct State {
    open: Vec<Kept>,
    soon: Vec<u64>,
    never: HashMap<u64, String>,
    /// Goes up when a pack comes or goes.
    stamp: u64,
}

struct Kept {
    pack: Arc<Pack>,
    size: u64,
    used: SystemTime,
}

/// Proofs that may wait to be unpacked.
const WAITING: usize = 4;

impl Packs {
    /// Opens the folder: what is unfinished or damaged goes.
    pub fn new(dir: &Path, room: u64, most: usize) -> std::io::Result<Packs> {
        std::fs::create_dir_all(dir)?;
        let mut open = Vec::new();
        for f in std::fs::read_dir(dir)? {
            let (path, meta) = f.and_then(|f| Ok((f.path(), f.metadata()?)))?;
            let ours = path.extension().is_some_and(|x| x == NAME || x == "new");
            if !ours || !meta.is_file() {
                continue;
            }
            match Pack::open(&path) {
                Ok(p) if path.extension().is_some_and(|x| x == NAME) => {
                    open.push(Kept { pack: Arc::new(p), size: meta.len(), used: meta.modified()? });
                }
                _ => std::fs::remove_file(&path)?,
            }
        }
        let packs = Packs { dir: dir.into(), room, most, state: Mutex::default(), turn: Mutex::default() };
        packs.state().open = open;
        packs.make_room(None);
        Ok(packs)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn path(&self, proof: u64) -> PathBuf {
        self.dir.join(format!("{proof:016x}.{NAME}"))
    }

    /// Goes up when a pack comes or goes: what a page showed may be old.
    pub fn stamp(&self) -> u64 {
        self.state().stamp
    }

    /// The pack of `proof`, if it is there; nothing starts.
    pub fn get(&self, proof: u64) -> Option<Arc<Pack>> {
        let mut s = self.state();
        let k = s.open.iter_mut().find(|k| k.pack.proof == proof)?;
        if k.used.elapsed().is_ok_and(|t| t > TOUCH) {
            k.used = SystemTime::now();
            let touched = File::options().append(true).open(self.path(proof)).and_then(|f| f.set_modified(k.used));
            if let Err(e) = touched {
                eprintln!("proof cache: {proof:016x}: {e}");
            }
        }
        Some(k.pack.clone())
    }

    /// The pack of `proof`; the first call unpacks what `read` returns, on a
    /// thread of its own.
    pub fn open(
        self: &Arc<Self>,
        proof: u64,
        tables: Option<Arc<av2_tb::Tablebases>>,
        read: impl FnOnce() -> Option<Vec<u8>> + Send + 'static,
    ) -> Opened {
        if let Some(p) = self.get(proof) {
            return Opened::Here(p);
        }
        let mut s = self.state();
        if let Some(why) = s.never.get(&proof) {
            return Opened::Never(why.clone());
        }
        if s.soon.contains(&proof) || s.soon.len() >= WAITING {
            return Opened::Soon;
        }
        s.soon.push(proof);
        drop(s);
        let packs = self.clone();
        let work = move || {
            let _turn = packs.turn.lock().unwrap_or_else(|e| e.into_inner());
            let unpack = || {
                let bytes = read().ok_or("the proof is not stored")?;
                packs.unpack(proof, tables.as_deref(), &bytes)
            };
            let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(unpack)).unwrap_or_else(|_| Err("the walk panicked".into()));
            packs.done(proof, done);
        };
        if std::thread::Builder::new().name("proof-cache".into()).spawn(work).is_err() {
            self.state().soon.retain(|p| *p != proof);
        }
        Opened::Soon
    }

    fn unpack(&self, proof: u64, tables: Option<&av2_tb::Tablebases>, bytes: &[u8]) -> Result<(Pack, u64), String> {
        let probe = |fen: &str, men: usize| tables.and_then(|t| t.probe_wdl_en_passant(fen, men));
        let walked = walk(bytes, tables.is_some().then_some(&probe), self.most)?;
        let path = self.path(proof);
        let new = path.with_extension("new");
        let written = Pack::write(&walked, proof, &new).and_then(|()| std::fs::rename(&new, &path));
        written.map_err(|e| format!("the pack cannot be written: {e}"))?;
        let size = std::fs::metadata(&path).map_err(|e| e.to_string())?.len();
        Ok((Pack::open(&path)?, size))
    }

    fn done(&self, proof: u64, done: Result<(Pack, u64), String>) {
        let mut s = self.state();
        s.soon.retain(|p| *p != proof);
        match done {
            Ok((pack, size)) => {
                s.open.push(Kept { pack: Arc::new(pack), size, used: SystemTime::now() });
                s.stamp += 1;
                drop(s);
                self.make_room(Some(proof));
            }
            Err(e) => {
                eprintln!("proof cache: {proof:016x} cannot be opened: {e}");
                s.never.insert(proof, e);
            }
        }
    }

    /// The ones not looked at for the longest time go, never `keep`.
    fn make_room(&self, keep: Option<u64>) {
        let mut s = self.state();
        s.open.sort_by_key(|k| (Some(k.pack.proof) != keep, Reverse(k.used)));
        let mut sum = 0;
        let (stay, go): (Vec<Kept>, Vec<Kept>) = std::mem::take(&mut s.open).into_iter().partition(|k| {
            sum += k.size;
            sum <= self.room || Some(k.pack.proof) == keep
        });
        s.open = stay;
        s.stamp += u64::from(!go.is_empty());
        for k in go {
            if let Err(e) = std::fs::remove_file(self.path(k.pack.proof)) {
                eprintln!("proof cache: {:016x} stays on the disk: {e}", k.pack.proof);
            }
        }
    }

    /// What an open proof says of a position: the shortest win, where several
    /// proofs have it.
    pub fn see(&self, fen: &str) -> Option<(Arc<Pack>, Seen)> {
        let packs: Vec<Arc<Pack>> = self.state().open.iter().map(|k| k.pack.clone()).collect();
        let seen = packs.into_iter().filter_map(|p| p.see(fen).map(|s| (p, s)));
        // A length that ends in the tables is no mate.
        let (pack, seen) = seen.min_by_key(|(p, s)| (p.tablebases > 0, s.length))?;
        // It counts as looked at.
        self.get(pack.proof);
        Some((pack, seen))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("av2-packs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn proof(name: &str) -> Vec<u8> {
        std::fs::read(format!("{}/tests/fixtures/provari/{name}.pvr", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    fn wait(p: &Arc<Packs>, id: u64, bytes: Vec<u8>) -> Result<Arc<Pack>, String> {
        for _ in 0..2_000 {
            let bytes = bytes.clone();
            match p.open(id, None, move || Some(bytes)) {
                Opened::Here(p) => return Ok(p),
                Opened::Never(e) => return Err(e),
                Opened::Soon => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        panic!("never unpacked")
    }

    /// A pack says of every position what the walked proof says.
    #[test]
    fn a_pack_says_what_the_proof_says() {
        let d = dir("same");
        let packs = Arc::new(Packs::new(&d, 1 << 30, 1_000_000).unwrap());
        for (id, name) in [(1, "turned-v3"), (2, "jean-m16-v3"), (3, "jean-m16")] {
            let bytes = proof(name);
            let w = walk(&bytes, None, 1_000_000).unwrap();
            let pack = wait(&packs, id, bytes).unwrap();
            assert_eq!((pack.root_fen(), pack.moves), (w.root_fen(), w.moves));
            let rows = w.list(400).rows;
            assert!(rows.len() > 100, "{name}: {}", rows.len());
            for r in &rows {
                let a = w.see(&r.fen).unwrap();
                if a.table && !a.winner_to_move {
                    assert!(pack.see(&r.fen).is_none());
                    continue;
                }
                let b = pack.see(&r.fen).unwrap();
                assert_eq!((a.winner_to_move, a.table), (b.winner_to_move, b.table), "{name}: {}", r.fen);
                // Version 2 has the images of a position each with a win of its own.
                assert!(if w.images { a == b } else { b.length <= a.length }, "{name}: {}: {a:?} {b:?}", r.fen);
            }
        }
        let start = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
        assert!(packs.see(start).is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Packs are there after a restart; the oldest goes when there is no room;
    /// what is damaged goes; what cannot be opened says why, and is not tried
    /// again.
    #[test]
    fn a_folder_of_packs() {
        let d = dir("folder");
        let packs = Arc::new(Packs::new(&d, 1 << 30, 1_000).unwrap());
        assert_eq!(packs.stamp(), 0);
        let root = wait(&packs, 1, proof("turned-v3")).unwrap().root_fen();
        assert_eq!((packs.stamp(), packs.see(&root).unwrap().0.proof), (1, 1));
        assert!(wait(&packs, 2, proof("jean-m16")).is_err_and(|e| e.contains("more than 1000")));
        assert_eq!(packs.stamp(), 1);
        let size = std::fs::metadata(packs.path(1)).unwrap().len();
        drop(packs);

        std::fs::write(d.join("0000000000000007.pack"), "{}").unwrap();
        std::fs::write(d.join("0000000000000008.new"), "half").unwrap();
        // Room for one and a half.
        let packs = Arc::new(Packs::new(&d, size * 3 / 2, 1_000).unwrap());
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1);
        assert!(packs.get(1).is_some());
        wait(&packs, 3, proof("turned-v3")).unwrap();
        assert!(packs.get(1).is_none() && packs.get(3).is_some());
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }
}
