//! In-place upgrade of an older graph format, run by `Store::open`.
//!
//! 3 -> 4: the ext record grew from 64 to 72 bytes (the queue's two ladder
//! fields, appended, 0 = none).  Redo records are raw byte writes, so the log
//! is replayed under format 3 first and checkpointed; then `ext.col` is
//! rewritten into a new file, renamed over the old one, and `ctl` says 4.
//! The page-checksum manifest is dropped (the next checkpoint rebuilds it).
//!
//! Crash-safe by its steps: the new file is complete and durable before the
//! marker `upgrade-ext72` is written, and the marker is removed only after
//! `ctl` says 4; a run that finds the marker finishes the remaining steps.

use crate::layout::{C_EXTS, C_FORMAT, C_MAGIC, FORMAT_VERSION, MAGIC};
use crate::store::{Config, Store};
use crate::{Result, StoreError};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

const OLD_EXT: usize = 64;
const NEW_EXT: usize = av2_model::record::EXT_SIZE;

fn ctl_u64(ctl: &Path, off: usize) -> Result<u64> {
    let mut f = File::open(ctl)?;
    f.seek(SeekFrom::Start(off as u64))?;
    let mut b = [0u8; 8];
    f.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

fn set_ctl_u64(ctl: &Path, off: usize, v: u64) -> Result<()> {
    let mut f = OpenOptions::new().write(true).open(ctl)?;
    f.seek(SeekFrom::Start(off as u64))?;
    f.write_all(&v.to_le_bytes())?;
    f.sync_all()?;
    Ok(())
}

/// Bring the store in `dir` to `FORMAT_VERSION` if it is older.  Returns
/// the format it found.
pub(crate) fn upgrade(dir: &Path, cfg: &Config) -> Result<u64> {
    let g = dir.join("graph");
    let ctl = g.join("ctl");
    if !ctl.exists() {
        return Ok(FORMAT_VERSION);
    }
    let marker = g.join("upgrade-ext72");
    let tmp = g.join("ext.col.v4");
    let found = ctl_u64(&ctl, C_FORMAT)?;
    if found == FORMAT_VERSION && !marker.exists() {
        return Ok(found);
    }
    if ctl_u64(&ctl, C_MAGIC)? != MAGIC {
        return Err(StoreError::Corrupt(format!("{} is not an AtomicDB v2 graph", g.display())));
    }
    if found != 3 && found != FORMAT_VERSION {
        return Err(StoreError::Corrupt(format!("graph format {found}: no upgrade path to {FORMAT_VERSION}")));
    }
    if found == 3 && !marker.exists() {
        // 1. Replay the log under format 3 and checkpoint, so that nothing
        //    written with 64-byte offsets remains to be replayed.
        let c = Config { background_checkpoint: false, ..cfg.clone() };
        let s = Store::open_format(dir, c, 3)?;
        s.checkpoint()?;
        drop(s);
        // 2. The new file, complete and durable.
        let n = ctl_u64(&ctl, C_EXTS)?;
        let _ = std::fs::remove_file(&tmp);
        {
            let mut r = BufReader::with_capacity(8 << 20, File::open(g.join("ext.col"))?);
            let mut w = BufWriter::with_capacity(8 << 20, File::create(&tmp)?);
            let mut rec = [0u8; NEW_EXT];
            for _ in 0..n {
                rec.fill(0);
                r.read_exact(&mut rec[..OLD_EXT])?;
                w.write_all(&rec)?;
            }
            let f = w.into_inner().map_err(|e| e.into_error())?;
            f.sync_all()?;
        }
        // 3. The marker: from here on the upgrade only moves forward.
        let mut m = File::create(&marker)?;
        writeln!(m, "ext records {n}: 64 -> {NEW_EXT} bytes")?;
        m.sync_all()?;
    }
    // 4. Swap the files (unless a previous run did), 5. say 4, 6. clean up.
    if tmp.exists() {
        std::fs::rename(&tmp, g.join("ext.col"))?;
    }
    set_ctl_u64(&ctl, C_FORMAT, FORMAT_VERSION)?;
    let _ = std::fs::remove_file(g.join("manifest"));
    std::fs::remove_file(&marker)?;
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use av2_model::{Core, Ext, Fingerprint, GraphRead, GraphWrite};

    #[test]
    fn upgrades_a_format_3_store() {
        let d = tempfile::tempdir().unwrap();
        let cfg = Config { durable: false, ..Config::default() };
        let exts: Vec<Ext> = (1..=50u64).map(|i| Ext { nodes_invested: i * 1000, visits: i as i32, ..Ext::default() }).collect();
        {
            let mut s = Store::create(d.path(), cfg.clone()).unwrap();
            let mut b = s.batch();
            for (i, e) in exts.iter().enumerate() {
                let id = b.create(Fingerprint([i as u8 + 1; 12]), None, Core::default()).unwrap();
                b.put_ext(id, *e).unwrap();
            }
            s.commit(b, &[]).unwrap();
            s.checkpoint().unwrap();
        }
        // Turn it into what format 3 wrote: 64-byte ext records.
        let g = d.path().join("graph");
        let n = ctl_u64(&g.join("ctl"), C_EXTS).unwrap() as usize;
        let new = std::fs::read(g.join("ext.col")).unwrap();
        let mut old = vec![0u8; new.len()];
        for i in 0..n {
            old[i * OLD_EXT..(i + 1) * OLD_EXT].copy_from_slice(&new[i * NEW_EXT..i * NEW_EXT + OLD_EXT]);
        }
        std::fs::write(g.join("ext.col"), old).unwrap();
        set_ctl_u64(&g.join("ctl"), C_FORMAT, 3).unwrap();
        // The next open upgrades it.
        assert_eq!(upgrade(d.path(), &cfg).unwrap(), 3);
        assert_eq!(ctl_u64(&g.join("ctl"), C_FORMAT).unwrap(), FORMAT_VERSION);
        let s = Store::open(d.path(), cfg).unwrap();
        s.reader().read(|v| {
            for (i, e) in exts.iter().enumerate() {
                let id = v.lookup(&Fingerprint([i as u8 + 1; 12])).unwrap();
                assert_eq!(v.ext(id).unwrap(), *e);
            }
        });
        assert!(s.scrub().unwrap().mismatches.is_empty());
    }
}
