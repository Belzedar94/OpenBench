//! What a quick look said about positions nobody searched, in a file of its
//! own (Max and jean_heibig, 29-Dec-2026).
//!
//! A look is a few thousand nodes on one position: enough to see a short mate,
//! too little for an eval the rules may use.  So the store never writes it and
//! no rule reads it.  It says which replies are lost at a glance and gives the
//! others a rough eval, which pages show with a "~".
//!
//! Layout: a page of header, then 2 bytes a position, by id.  A hole in the
//! file is a position without a look, so it takes only the disk it uses.

use memmap2::{MmapOptions, MmapRaw};
use std::fs::OpenOptions;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};

const MAGIC: u64 = u64::from_le_bytes(*b"av2look1");
const HEADER: u64 = 4096;
/// The largest eval kept, in centipawns.
const MOST: i32 = 10_000;
/// Mates are kept above the evals: `MATE + moves`.
const MATE: i32 = 20_000;
const MOST_MOVES: i32 = 1_000;

/// What a look saw, from White's side.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Look {
    /// Centipawns.
    Eval(i16),
    /// Moves to the mate: more than 0 when White wins, less when Black does.
    Mate(i16),
}

impl Look {
    /// The two bytes of the file; never 0.
    pub fn word(self) -> u16 {
        let v = match self {
            Look::Eval(cp) => i32::from(cp).clamp(-MOST, MOST),
            Look::Mate(m) => i32::from(m).signum() * (MATE + i32::from(m).abs().min(MOST_MOVES)),
        };
        // 0 is the hole, so every value moves up by one half of the range.
        (v + 0x8000) as u16
    }

    fn of(word: u16) -> Option<Look> {
        if word == 0 {
            return None;
        }
        let v = i32::from(word) - 0x8000;
        Some(if v.abs() > MATE { Look::Mate((v - v.signum() * MATE) as i16) } else { Look::Eval(v as i16) })
    }
}

pub struct Looks {
    map: MmapRaw,
    capacity: u64,
}

// Every access is an atomic load or store of one aligned word.
unsafe impl Send for Looks {}
unsafe impl Sync for Looks {}

impl Looks {
    /// Creates or opens the file for its one writer, with room for `capacity`
    /// positions.
    pub fn create(path: &Path, capacity: u64) -> io::Result<Looks> {
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
        let len = HEADER + capacity * 2;
        if file.metadata()?.len() < len {
            file.set_len(len)?;
        }
        let s = Looks::of(MmapOptions::new().map_raw(&file)?);
        match s.header().load(Ordering::Acquire) {
            0 => s.header().store(MAGIC, Ordering::Release),
            MAGIC => {}
            _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "not a file of looks")),
        }
        Ok(s)
    }

    /// Opens it for reading only.
    pub fn open(path: &Path) -> io::Result<Looks> {
        let file = OpenOptions::new().read(true).open(path)?;
        if file.metadata()?.len() < HEADER {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "not a file of looks"));
        }
        let s = Looks::of(MmapOptions::new().map_raw_read_only(&file)?);
        if s.header().load(Ordering::Acquire) != MAGIC {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "not a file of looks"));
        }
        Ok(s)
    }

    fn of(map: MmapRaw) -> Looks {
        let capacity = (map.len() as u64 - HEADER) / 2;
        Looks { map, capacity }
    }

    fn header(&self) -> &AtomicU64 {
        // The mapping is at least a page long and starts at one.
        unsafe { &*(self.map.as_ptr() as *const AtomicU64) }
    }

    fn word(&self, id: u64) -> &AtomicU16 {
        assert!(id < self.capacity);
        // Inside the mapping (checked), aligned, only ever used as an atomic.
        unsafe { &*(self.map.as_ptr().add((HEADER + id * 2) as usize) as *const AtomicU16) }
    }

    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    pub fn get(&self, id: u64) -> Option<Look> {
        if id >= self.capacity {
            return None;
        }
        Look::of(self.word(id).load(Ordering::Relaxed))
    }

    /// Writes one look over any other.  False when the file has no room for it.
    pub fn put(&self, id: u64, look: Look) -> bool {
        if id >= self.capacity {
            return false;
        }
        self.word(id).store(look.word(), Ordering::Relaxed);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_look_comes_back_as_it_went_in() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("looks");
        assert!(Looks::open(&path).is_err());
        let w = Looks::create(&path, 100).unwrap();
        let all = [
            Look::Eval(0),
            Look::Eval(-1),
            Look::Eval(735),
            Look::Eval(-10_000),
            Look::Eval(10_000),
            Look::Mate(1),
            Look::Mate(-1),
            Look::Mate(250),
            Look::Mate(-1_000),
        ];
        for (i, l) in all.iter().enumerate() {
            assert!(w.put(i as u64, *l));
        }
        let r = Looks::open(&path).unwrap();
        for (i, l) in all.iter().enumerate() {
            assert_eq!(r.get(i as u64), Some(*l));
        }
        assert_eq!((r.get(50), r.get(100), r.get(1 << 40)), (None, None, None));
        assert!(!w.put(100, Look::Eval(1)), "no room");
        // A newer look takes the place of the old one, under an open reader.
        w.put(2, Look::Mate(3));
        assert_eq!(r.get(2), Some(Look::Mate(3)));
        // Out of range: the nearest that fits, never another kind.
        w.put(3, Look::Eval(i16::MAX));
        w.put(4, Look::Mate(i16::MIN));
        assert_eq!((r.get(3), r.get(4)), (Some(Look::Eval(10_000)), Some(Look::Mate(-1_000))));
    }

    #[test]
    fn it_grows_and_keeps_what_it_had() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("looks");
        Looks::create(&path, 10).unwrap().put(9, Look::Eval(-42));
        let w = Looks::create(&path, 1_000).unwrap();
        assert_eq!((w.capacity(), w.get(9), w.get(10)), (1_000, Some(Look::Eval(-42)), None));
        assert!(w.put(999, Look::Mate(4)));
        std::fs::write(dir.path().join("other"), vec![7u8; 8192]).unwrap();
        assert!(Looks::create(&dir.path().join("other"), 10).is_err());
        assert!(Looks::open(&dir.path().join("other")).is_err());
    }
}
