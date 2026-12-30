//! The evals shown instead of the stored ones, in a file of their own
//! (jean, 24-Dec-2026: the approved minimax, with a rollback that needs no
//! calculation).
//!
//! `av2-shown` keeps the file up to date beside the writer.  The store never
//! writes it and the rules never read it: a [`Reader`](crate::Reader) that was
//! given one ([`Reader::showing`](crate::Reader::showing)) sees these evals in
//! place of `backed_eval`, `backed_move` and `backed_plies` of every open
//! position; any other reader, and the writer, see the stored ones.
//!
//! Layout: a page of header, then 8 bytes a position, by id, written whole
//! (one atomic store), so a reader never sees half an entry.
//!
//! With another rule ([`Shown::set_old_counts`]) every entry changes at once,
//! so `av2-shown` fills a second file and puts it in the place of the first
//! when it is whole.  A reader keeps the evals it has until
//! [`Shown::follow`] finds that file: no page mixes the two.

use crate::old_net;
use av2_model::record::{F_NEW_NET, NO_CP};
use av2_model::{Core, Move};
use memmap2::{MmapOptions, MmapRaw};
use std::fs::OpenOptions;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAGIC: u64 = u64::from_le_bytes(*b"av2shwn1");
const HEADER: u64 = 4096;
const THERE: u64 = 1 << 48;

/// The eval of an expanded open position: White's point of view, the move it
/// comes from (`Move::NONE`: from its own search) and how many plies below.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Entry {
    pub eval: i16,
    pub mv: Move,
    pub plies: u16,
}

pub struct Shown {
    map: MmapRaw,
    capacity: u64,
    /// The file that took this one's place.
    next: OnceLock<Box<Shown>>,
}

// Every access is an atomic load or store of one aligned word.
unsafe impl Send for Shown {}
unsafe impl Sync for Shown {}

impl Shown {
    /// Creates or opens the file for its one writer, with room for `capacity`
    /// positions (the file is sparse).
    pub fn create(path: &Path, capacity: u64) -> io::Result<Shown> {
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
        let len = HEADER + capacity * 8;
        if file.metadata()?.len() < len {
            file.set_len(len)?;
        }
        let s = Shown::of(MmapOptions::new().map_raw(&file)?);
        match s.word(0).load(Ordering::Acquire) {
            0 => {
                let born = SystemTime::now().duration_since(UNIX_EPOCH).map_or(1, |d| d.as_nanos() as u64);
                s.word(5).store(born, Ordering::Release);
                s.word(0).store(MAGIC, Ordering::Release);
            }
            MAGIC => {}
            _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "not a file of shown evals")),
        }
        Ok(s)
    }

    /// Opens it for reading.  An error unless it was filled once.
    pub fn open(path: &Path) -> io::Result<Shown> {
        let file = OpenOptions::new().read(true).open(path)?;
        if file.metadata()?.len() < HEADER {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "not a file of shown evals"));
        }
        let s = Shown::of(MmapOptions::new().map_raw_read_only(&file)?);
        if s.word(0).load(Ordering::Acquire) != MAGIC || s.word(3).load(Ordering::Acquire) != 1 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "the shown evals are not complete"));
        }
        Ok(s)
    }

    fn of(map: MmapRaw) -> Shown {
        let capacity = (map.len() as u64 - HEADER) / 8;
        Shown { map, capacity, next: OnceLock::new() }
    }

    /// The evals to read now: this file's, or those of the last one that
    /// took its place.
    #[inline]
    pub fn now(&self) -> &Shown {
        let mut s = self;
        while let Some(next) = s.next.get() {
            s = next;
        }
        s
    }

    /// Looks whether another whole file is at `path` by now, and reads that
    /// one from here on ([`Shown::now`]).
    pub fn renew(&self, path: &Path) -> io::Result<bool> {
        let (at, new) = (self.now(), Shown::open(path)?);
        if new.word(5).load(Ordering::Acquire) == at.word(5).load(Ordering::Acquire) {
            return Ok(false);
        }
        Ok(at.next.set(Box::new(new)).is_ok())
    }

    /// Looks for another file at `path` every `every`, as long as somebody
    /// reads this one ([`Shown::renew`]); `new` is told of each.
    pub fn follow(self: &Arc<Self>, path: &Path, every: Duration, new: impl Fn(&Shown) + Send + 'static) -> io::Result<()> {
        let (seen, path) = (Arc::downgrade(self), path.to_path_buf());
        let look = move || {
            loop {
                std::thread::sleep(every);
                let Some(s) = seen.upgrade() else { return };
                if s.renew(&path).unwrap_or(false) {
                    new(s.now());
                }
            }
        };
        std::thread::Builder::new().name("av2-shown-file".into()).spawn(look).map(|_| ())
    }

    fn word(&self, i: u64) -> &AtomicU64 {
        assert!((i + 1) * 8 <= self.map.len() as u64);
        // Inside the mapping (checked), aligned (the map starts at a page),
        // and only ever read and written as atomics.
        unsafe { &*(self.map.as_ptr().add(i as usize * 8) as *const AtomicU64) }
    }

    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    pub fn get(&self, id: u64) -> Option<Entry> {
        if id >= self.capacity {
            return None;
        }
        let w = self.word(HEADER / 8 + id).load(Ordering::Relaxed);
        (w & THERE != 0).then_some(Entry { eval: w as u16 as i16, mv: Move((w >> 16) as u16), plies: (w >> 32) as u16 })
    }

    /// Writes one entry; whether it was another one before.
    pub fn put(&self, id: u64, e: Option<Entry>) -> bool {
        assert!(id < self.capacity, "the file of shown evals is full");
        let new = e.map_or(0, |e| THERE | u64::from(e.eval as u16) | u64::from(e.mv.0) << 16 | u64::from(e.plies) << 32);
        let w = self.word(HEADER / 8 + id);
        if w.load(Ordering::Relaxed) == new {
            return false;
        }
        w.store(new, Ordering::Relaxed);
        true
    }

    /// The last frame of the log in it, and the time it was written.
    pub fn stamp(&self, seq: u64, unix: u64) {
        self.word(1).store(seq, Ordering::Release);
        self.word(2).store(unix, Ordering::Release);
    }

    pub fn stamped(&self) -> (u64, u64) {
        (self.word(1).load(Ordering::Acquire), self.word(2).load(Ordering::Acquire))
    }

    /// Every position is in it: readers may open it.
    pub fn complete(&self) {
        self.word(3).store(1, Ordering::Release);
    }
    pub fn is_complete(&self) -> bool {
        self.word(3).load(Ordering::Acquire) == 1
    }

    /// What an eval that only the old net gave counts as in this file
    /// (`old_net`): 120, divided by 1.2; 100, as itself.  The readers of the
    /// file read every other eval the same way.
    pub fn old_counts(&self) -> i32 {
        self.word(4).load(Ordering::Relaxed).clamp(100, 1_000) as i32
    }
    pub fn set_old_counts(&self, percent: i32) {
        self.word(4).store(percent.max(100) as u64, Ordering::Release);
    }

    /// What the own eval of `c` (`flag` [`F_NEW_NET`]) or the lines it keeps
    /// (`F_NEW_LINES`) are divided by, if they are.
    #[inline]
    pub fn divided(&self, c: &Core, flag: u16) -> Option<i32> {
        Some(self.old_counts()).filter(|&p| p > 100 && !c.flag(flag))
    }

    /// `c` as a reader of the shown evals sees it.
    #[inline]
    pub fn on(&self, id: u64, mut c: Core) -> Core {
        if c.is_open() {
            if let Some(percent) = self.divided(&c, F_NEW_NET) {
                c.eval_cp = old_net::counts(percent, c.eval_cp);
            }
            let e = self.get(id).unwrap_or(Entry { eval: NO_CP, mv: Move::NONE, plies: 0 });
            (c.backed_eval, c.backed_move, c.backed_plies) = (e.eval, e.mv, e.plies);
        }
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use av2_model::Status;
    use av2_model::record::{Closure, Proof};

    #[test]
    fn a_reader_sees_the_shown_eval_of_an_open_position() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shown");
        let w = Shown::create(&path, 100).unwrap();
        assert!(Shown::open(&path).is_err(), "not filled yet");
        let e = Entry { eval: -321, mv: Move(77), plies: 9 };
        assert!(w.put(5, Some(e)));
        assert!(!w.put(5, Some(e)), "the same again");
        w.stamp(12, 34);
        w.complete();
        let r = Shown::open(&path).unwrap();
        assert_eq!((r.get(5), r.get(6), r.get(1_000_000), r.stamped()), (Some(e), None, None, (12, 34)));
        let stored = Core { eval_cp: 50, backed_eval: 60, backed_move: Move(1), backed_plies: 3, ..Core::default() };
        let c = r.on(5, stored);
        assert_eq!((c.eval_cp, c.backed_eval, c.backed_move, c.backed_plies), (50, -321, Move(77), 9));
        // Nothing for it: its own search, not the stored eval.
        assert_eq!((r.on(6, stored).backed(), r.on(6, stored).eval()), (None, Some(50)));
        let mut won = stored;
        won.set_status(Status::WhiteWin, Closure::Minimax, Proof::None);
        assert_eq!(r.on(5, won), won, "a proven one is left alone");
        // The old net's evals count divided once the file says so.
        w.set_old_counts(120);
        assert_eq!((r.on(5, stored).eval_cp, r.on(5, stored).backed_eval, r.on(5, won)), (42, -321, won));
        let new = Core { flags: stored.flags | F_NEW_NET, ..stored };
        assert_eq!(r.on(6, new).eval_cp, 50);
        // The writer changes it under an open reader.
        w.put(5, None);
        assert_eq!(r.get(5), None);
    }

    #[test]
    fn a_file_grows_and_keeps_its_evals() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shown");
        let e = |eval| Some(Entry { eval, mv: Move(7), plies: 1 });
        let w = Shown::create(&path, 100).unwrap();
        w.put(99, e(5));
        w.stamp(12, 34);
        w.complete();
        drop(w);
        // As at a start: with more room, and later with less.
        for room in [1_000, 10] {
            let w = Shown::create(&path, room).unwrap();
            assert_eq!((w.capacity(), w.get(99), w.stamped(), w.is_complete()), (1_000, e(5), (12, 34), true));
            w.put(900, e(6));
        }
        let r = Shown::open(&path).unwrap();
        assert_eq!((r.get(99), r.get(900), r.get(901), r.get(1_000)), (e(5), e(6), None, None));
    }

    #[test]
    fn a_reader_goes_on_with_the_file_that_took_its_place() {
        let dir = tempfile::tempdir().unwrap();
        let (one, two) = (dir.path().join("one"), dir.path().join("two"));
        let old = Shown::create(&one, 10).unwrap();
        let e = |eval| Some(Entry { eval, mv: Move(7), plies: 1 });
        old.put(3, e(600));
        old.complete();
        let r = Shown::open(&one).unwrap();
        assert!(!r.renew(&one).unwrap(), "the same file");
        std::thread::sleep(std::time::Duration::from_millis(20));
        let new = Shown::create(&two, 10).unwrap();
        new.set_old_counts(120);
        assert!(r.renew(&two).is_err(), "not whole yet");
        assert_eq!((r.now().get(3), r.now().old_counts()), (e(600), 100));
        new.put(3, e(500));
        new.complete();
        assert_eq!(r.now().get(3), e(600), "until somebody looks");
        assert!(r.renew(&two).unwrap() && !r.renew(&two).unwrap());
        assert_eq!((r.now().get(3), r.now().old_counts()), (e(500), 120));
        new.put(3, e(499));
        assert_eq!(r.now().get(3), e(499));

        // One that follows the place finds it by itself.
        let place = dir.path().join("place");
        Shown::create(&place, 10).unwrap().complete();
        let r = Arc::new(Shown::open(&place).unwrap());
        let (tell, told) = std::sync::mpsc::channel();
        r.follow(&place, Duration::from_millis(5), move |s| tell.send(s.old_counts()).unwrap()).unwrap();
        if std::fs::rename(&two, &place).is_ok() {
            assert_eq!(told.recv_timeout(Duration::from_secs(20)).unwrap(), 120);
            assert_eq!(r.now().get(3), e(499));
        }
    }
}
