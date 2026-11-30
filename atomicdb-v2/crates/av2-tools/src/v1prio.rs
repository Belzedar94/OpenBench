//! `<store>/v1prio.col`: v1's stored `Position.priority`, f64 LE per v2
//! position id (`av2_model::record::V1PRIO_FILE`, read by
//! `av2_queue::V1Priority`).  The queue orders AUTO/FILL leases by it and
//! reads tombstones (`priority <= DEAD / 2`) from it (docs/queue.md
//! section 7); the map and the home's "Up next" read it too.
//!
//! Written by `av2-load` (CSV and `--pgdump`) and, for a store loaded
//! before the loader wrote it, by `av2-v1prio --pgdump FILE --store DIR`.
//! The file is written beside the store under a temporary name and renamed
//! into place, so a reader never maps half a file.

use memmap2::MmapMut;
use std::path::{Path, PathBuf};

pub struct Writer {
    map: MmapMut,
    tmp: PathBuf,
    path: PathBuf,
    nonzero: u64,
}

impl Writer {
    /// A file of `n` zero values (sparse where the file system allows).
    pub fn create(store_dir: &Path, n: u64) -> Result<Writer, String> {
        std::fs::create_dir_all(store_dir).map_err(|e| e.to_string())?;
        let path = store_dir.join(av2_model::record::V1PRIO_FILE);
        let tmp = store_dir.join(format!("{}.tmp", av2_model::record::V1PRIO_FILE));
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .map_err(|e| format!("{}: {e}", tmp.display()))?;
        f.set_len(n.max(1) * 8).map_err(|e| e.to_string())?;
        // SAFETY: a private temporary file nobody else opens.
        let map = unsafe { MmapMut::map_mut(&f) }.map_err(|e| e.to_string())?;
        Ok(Writer { map, tmp, path, nonzero: 0 })
    }

    /// The value of position `id` (zero is the default and is not written).
    pub fn set(&mut self, id: u64, v: f64) {
        if v != 0.0 {
            let at = id as usize * 8;
            if let Some(slot) = self.map.get_mut(at..at + 8) {
                if slot == [0u8; 8] {
                    self.nonzero += 1;
                }
                slot.copy_from_slice(&v.to_le_bytes());
            }
        }
    }

    /// Flush and move into place; returns how many values are non-zero.
    pub fn finish(self) -> Result<u64, String> {
        self.map.flush().map_err(|e| e.to_string())?;
        drop(self.map);
        std::fs::rename(&self.tmp, &self.path).map_err(|e| format!("{} -> {}: {e}", self.tmp.display(), self.path.display()))?;
        Ok(self.nonzero)
    }
}

/// `DEAD` of v1 (`ingest.DEAD`, `av2_proof::priority::DEAD`): a value at or
/// below `DEAD / 2` is a tombstone.
pub const TOMBSTONE_AT_OR_BELOW: f64 = -1e9 / 2.0;

#[cfg(test)]
mod tests {
    use super::*;
    use av2_queue::StoredPriority;

    #[test]
    fn written_values_read_back_through_the_queue() {
        let d = tempfile::tempdir().unwrap();
        let mut w = Writer::create(d.path(), 10).unwrap();
        w.set(3, -13.0);
        w.set(7, -1e9);
        w.set(8, 0.0);
        w.set(3, -88.0);
        w.set(99, 5.0); // beyond the file: ignored
        assert_eq!(w.finish().unwrap(), 2);
        let p = av2_queue::V1Priority::open(d.path()).unwrap();
        assert_eq!((p.get(3), p.get(7), p.get(8), p.get(0)), (-88.0, -1e9, 0.0, 0.0));
        assert!(p.get(7) <= TOMBSTONE_AT_OR_BELOW);
        assert!(!d.path().join("v1prio.col.tmp").exists());
    }
}
