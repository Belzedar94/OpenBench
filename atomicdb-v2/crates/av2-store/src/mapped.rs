//! Memory-mapped files that can grow while readers hold the old mapping.
//!
//! Each file of `graph/` is one `Mapped`.  Growing a file creates a new
//! mapping of the same file at the new length and publishes a new `Maps`
//! (see `Shared::maps`); readers that still hold the old `Maps` keep a valid
//! mapping of the prefix they knew.  Both mappings show the same pages, so a
//! write through one is visible through the other.

use crate::layout::{GROW_ALIGN, MAX_GROW_STEP, NAMES, NFILES};
use memmap2::{MmapOptions, MmapRaw};
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Read-path hints for the mappings, from the environment (Linux; ignored
/// elsewhere), so they can be compared on the production box without a
/// rebuild:
/// - `AV2_MMAP_POPULATE=1`: `MAP_POPULATE` (prefault the page tables at open
///   and after growth: no minor faults on first touch, slower open);
/// - `AV2_MMAP_ADVICE=random|willneed|hugepage|sequential|normal`: `madvise`.
#[derive(Clone, Copy, Default)]
pub struct Hints {
    pub populate: bool,
    #[cfg(unix)]
    pub advice: Option<memmap2::Advice>,
}

pub fn hints() -> Hints {
    static H: std::sync::OnceLock<Hints> = std::sync::OnceLock::new();
    *H.get_or_init(|| Hints {
        populate: std::env::var("AV2_MMAP_POPULATE").is_ok_and(|v| v == "1"),
        #[cfg(unix)]
        advice: match std::env::var("AV2_MMAP_ADVICE").as_deref() {
            Ok("random") => Some(memmap2::Advice::Random),
            Ok("willneed") => Some(memmap2::Advice::WillNeed),
            Ok("sequential") => Some(memmap2::Advice::Sequential),
            Ok("normal") => Some(memmap2::Advice::Normal),
            #[cfg(target_os = "linux")]
            Ok("hugepage") => Some(memmap2::Advice::HugePage),
            _ => None,
        },
    })
}

pub struct Mapped {
    pub file: File,
    map: Option<MmapRaw>,
    len: u64,
    pub path: PathBuf,
}

// All access goes through raw pointers; the writer is the only mutator and
// readers validate with the epoch (see `store.rs`).
unsafe impl Send for Mapped {}
unsafe impl Sync for Mapped {}

impl Mapped {
    /// Open (or create) `path`, extending it to at least `min_len`.
    pub fn open(path: &Path, min_len: u64) -> io::Result<Mapped> {
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
        let mut len = file.metadata()?.len();
        if len < min_len {
            len = min_len.next_multiple_of(GROW_ALIGN);
            // No fsync here: nothing durable depends on the new size yet.  A
            // frame that writes past the old end is in the log, and recovery
            // grows the file again before replaying it; the checkpoint's
            // fdatasync makes the size durable together with the data.
            file.set_len(len)?;
        }
        let map = if len > 0 {
            let mut o = MmapOptions::new();
            o.len(len as usize);
            if hints().populate {
                o.populate();
            }
            let m = o.map_raw(&file)?;
            #[cfg(unix)]
            if let Some(a) = hints().advice {
                let _ = m.advise(a);
            }
            Some(m)
        } else {
            None
        };
        Ok(Mapped { file, map, len, path: path.to_path_buf() })
    }

    #[inline]
    pub fn len(&self) -> u64 {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn ptr(&self) -> *mut u8 {
        self.map.as_ref().map(|m| m.as_mut_ptr()).unwrap_or(std::ptr::null_mut())
    }

    /// Bytes `[off, off+len)` if they are inside the mapping.
    #[inline]
    pub fn get(&self, off: u64, len: usize) -> Option<&[u8]> {
        if off.checked_add(len as u64)? > self.len {
            return None;
        }
        // SAFETY: in bounds of a live mapping; concurrent writes are tolerated
        // by the callers (the writer owns the data, readers re-validate).
        Some(unsafe { std::slice::from_raw_parts(self.ptr().add(off as usize), len) })
    }

    /// Write `bytes` at `off`.  Only the writer thread (or a loader that owns
    /// the store exclusively) calls this.
    #[inline]
    pub fn put(&self, off: u64, bytes: &[u8]) {
        assert!(
            off + bytes.len() as u64 <= self.len,
            "write past the end of {}: {}+{} > {}",
            self.path.display(),
            off,
            bytes.len(),
            self.len
        );
        // SAFETY: bounds checked above.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.ptr().add(off as usize), bytes.len()) }
    }

    /// Make every write done through any mapping of this file durable.
    pub fn flush(&self) -> io::Result<()> {
        if let Some(m) = &self.map {
            m.flush()?;
        }
        self.file.sync_data()
    }

    /// Make `[off, off+len)` durable (used for regions written before the
    /// frame that makes them reachable).
    pub fn flush_range(&self, off: u64, len: u64) -> io::Result<()> {
        if let Some(m) = &self.map {
            m.flush_range(off as usize, len as usize)?;
        }
        self.file.sync_data()
    }
}

impl Mapped {
    /// A copy of this file's bytes in anonymous memory (eligible for
    /// transparent huge pages on Linux), behind the same interface.  For
    /// measuring the read path against an in-memory graph (`av2-perf
    /// --explore-only`); not used by the store.
    pub fn anon_copy(&self) -> io::Result<Mapped> {
        let map = if self.len > 0 {
            let mut m = MmapOptions::new().len(self.len as usize).map_anon()?;
            #[cfg(target_os = "linux")]
            let _ = m.advise(memmap2::Advice::HugePage);
            m.copy_from_slice(self.get(0, self.len as usize).unwrap());
            Some(MmapRaw::from(m))
        } else {
            None
        };
        Ok(Mapped { file: self.file.try_clone()?, map, len: self.len, path: self.path.clone() })
    }
}

/// One mapping per file of `graph/`.
pub struct Maps {
    pub m: [Arc<Mapped>; NFILES],
}

impl Maps {
    /// Map the files of `dir`, the key-map arena at generation `km_gen`.
    pub fn open(dir: &Path, min_lens: &[u64; NFILES], km_gen: u64) -> io::Result<Maps> {
        let mut v = Vec::with_capacity(NFILES);
        for i in 0..NFILES {
            // The arena slots hold the current generation and the next one.
            let name = if i == crate::layout::arena_slot(km_gen) as usize {
                crate::layout::arena_name(km_gen)
            } else if i == crate::layout::arena_slot(km_gen + 1) as usize {
                crate::layout::arena_name(km_gen + 1)
            } else {
                NAMES[i].to_string()
            };
            v.push(Arc::new(Mapped::open(&dir.join(name), min_lens[i])?));
        }
        Ok(Maps { m: v.try_into().ok().unwrap() })
    }

    #[inline]
    pub fn f(&self, f: u8) -> &Mapped {
        &self.m[f as usize]
    }

    /// A copy of these maps with file `f` grown to at least `need` bytes
    /// (by half its size, so that growth is amortised, but by at most
    /// `MAX_GROW_STEP`: at full scale a 1.5x step of the FEN column alone is
    /// 5 GB of disk taken at once).
    pub fn grown(&self, f: u8, need: u64) -> io::Result<Maps> {
        let cur = self.f(f);
        let step = (cur.len() / 2).min(MAX_GROW_STEP);
        let target = need.max(cur.len() + step).max(GROW_ALIGN).next_multiple_of(GROW_ALIGN);
        let new = Mapped::open(&cur.path, target)?;
        let mut m = self.m.clone();
        m[f as usize] = Arc::new(new);
        Ok(Maps { m })
    }

    /// Every file copied into anonymous memory (see `Mapped::anon_copy`).
    pub fn anon_copy(&self) -> io::Result<Maps> {
        let mut v = Vec::with_capacity(NFILES);
        for m in self.m.iter() {
            v.push(Arc::new(m.anon_copy()?));
        }
        Ok(Maps { m: v.try_into().ok().unwrap() })
    }

    /// A copy of these maps with file `f` replaced by `m`.
    pub fn with(&self, f: u8, m: Mapped) -> Maps {
        let mut v = self.m.clone();
        v[f as usize] = Arc::new(m);
        Maps { m: v }
    }

    #[inline]
    pub fn ctl(&self, off: usize) -> u64 {
        u64::from_le_bytes(self.f(crate::layout::F_CTL).get(off as u64, 8).unwrap().try_into().unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grow_while_old_mapping_is_alive() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x");
        let a = Mapped::open(&p, 100).unwrap();
        a.put(10, b"hello");
        let b = Mapped::open(&p, a.len() * 4).unwrap();
        assert!(b.len() >= a.len() * 4);
        assert_eq!(b.get(10, 5).unwrap(), b"hello");
        b.put(12, b"LL");
        assert_eq!(a.get(10, 5).unwrap(), b"heLLo", "both mappings show the same pages");
        b.put(b.len() - 1, b"z");
        assert!(a.get(a.len() - 1 + 5, 1).is_none());
        a.flush().unwrap();
        b.flush_range(0, 4096).unwrap();
    }
}
