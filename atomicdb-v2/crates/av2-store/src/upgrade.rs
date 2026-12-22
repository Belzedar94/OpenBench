//! In-place upgrade of an older graph format, run by `Store::open`.
//!
//! The formats so far differ only in the ext record, which grew by fields
//! appended at its end (0 = none):
//! - 3: 64 bytes;
//! - 4: 72 bytes (the queue's two ladder fields);
//! - 5: 80 bytes (`searched_exact`).
//!
//! Redo records are raw byte writes at offsets of the old layout, so the log
//! is replayed under the old format first and checkpointed; then `ext.col` is
//! rewritten with the new record size into a new file, renamed over the old
//! one, and `ctl` gets the new format.  The page-checksum manifest is dropped
//! (the next checkpoint rebuilds it).
//!
//! Crash-safe by its steps: the new file is complete and durable before the
//! marker `upgrade-ext` is written, and the marker is removed only after
//! `ctl` says the new format; a run that finds the marker finishes the
//! remaining steps (they do not depend on the old format).

use crate::layout::{C_EXTS, C_FORMAT, C_MAGIC, FORMAT_NO_CLAIMS, FORMAT_PACKED, FORMAT_VERSION, MAGIC};
use crate::store::{Config, Store};
use crate::{Result, StoreError};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

const NEW_EXT: usize = av2_model::record::EXT_SIZE;

/// Size of the ext record in an older format this code can upgrade.
fn ext_size(format: u64) -> Option<usize> {
    match format {
        3 => Some(64),
        4 => Some(72),
        _ => None,
    }
}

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

/// Bring the store in `dir` to `FORMAT_NO_CLAIMS` (format 6 without claims,
/// see layout.rs) if it is older.  Returns
/// the format it found.
pub(crate) fn upgrade(dir: &Path, cfg: &Config) -> Result<u64> {
    let g = dir.join("graph");
    let ctl = g.join("ctl");
    if !ctl.exists() {
        return Ok(FORMAT_NO_CLAIMS);
    }
    let marker = g.join("upgrade-ext");
    let tmp = g.join("ext.col.new");
    let found = ctl_u64(&ctl, C_FORMAT)?;
    // Formats 6 (claims on edges) and 7 (packed blobs) have format 5's ext record.
    let current = matches!(found, FORMAT_NO_CLAIMS | FORMAT_VERSION | FORMAT_PACKED);
    if current && !marker.exists() {
        return Ok(found);
    }
    if ctl_u64(&ctl, C_MAGIC)? != MAGIC {
        return Err(StoreError::Corrupt(format!("{} is not an AtomicDB v2 graph", g.display())));
    }
    let old = ext_size(found);
    if old.is_none() && !current {
        return Err(StoreError::Corrupt(format!("graph format {found}: no upgrade path to {FORMAT_NO_CLAIMS}")));
    }
    if let (Some(old), false) = (old, marker.exists()) {
        // 1. Replay the log under the old format and checkpoint, so that
        //    nothing written with the old offsets remains to be replayed.
        let c = Config { background_checkpoint: false, ..cfg.clone() };
        let s = Store::open_format(dir, c, found)?;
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
                r.read_exact(&mut rec[..old])?;
                w.write_all(&rec)?;
            }
            let f = w.into_inner().map_err(|e| e.into_error())?;
            f.sync_all()?;
        }
        // 3. The marker: from here on the upgrade only moves forward.
        let mut m = File::create(&marker)?;
        writeln!(m, "format {found} -> {FORMAT_NO_CLAIMS}: {n} ext records, {old} -> {NEW_EXT} bytes")?;
        m.sync_all()?;
    }
    // 4. Swap the files (unless a previous run did), 5. the new format, 6. clean up.
    if tmp.exists() {
        std::fs::rename(&tmp, g.join("ext.col"))?;
    }
    set_ctl_u64(&ctl, C_FORMAT, FORMAT_NO_CLAIMS)?;
    let _ = std::fs::remove_file(g.join("manifest"));
    std::fs::remove_file(&marker)?;
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use av2_model::{Core, Ext, Fingerprint, GraphRead, GraphWrite};

    fn exts() -> Vec<Ext> {
        (1..=50u64).map(|i| Ext { nodes_invested: i * 1000, visits: i as i32, ladder_bought: i as u32, ..Ext::default() }).collect()
    }

    /// A store written in the current format, then turned into what `format`
    /// wrote (shorter ext records; the fields that did not exist then are 0).
    fn old_store(format: u64) -> (tempfile::TempDir, Config) {
        let d = tempfile::tempdir().unwrap();
        let cfg = Config { durable: false, ..Config::default() };
        {
            let mut s = Store::create(d.path(), cfg.clone()).unwrap();
            let mut b = s.batch();
            for (i, e) in exts().iter().enumerate() {
                let id = b.create(Fingerprint([i as u8 + 1; 12]), None, Core::default()).unwrap();
                let e = if format == 3 { Ext { ladder_bought: 0, ..*e } } else { *e };
                b.put_ext(id, e).unwrap();
            }
            s.commit(b, &[]).unwrap();
            s.checkpoint().unwrap();
        }
        let old = ext_size(format).unwrap();
        let g = d.path().join("graph");
        let n = ctl_u64(&g.join("ctl"), C_EXTS).unwrap() as usize;
        let new = std::fs::read(g.join("ext.col")).unwrap();
        let mut v = vec![0u8; new.len()];
        for i in 0..n {
            v[i * old..(i + 1) * old].copy_from_slice(&new[i * NEW_EXT..i * NEW_EXT + old]);
        }
        std::fs::write(g.join("ext.col"), v).unwrap();
        set_ctl_u64(&g.join("ctl"), C_FORMAT, format).unwrap();
        (d, cfg)
    }

    fn check(d: &Path, cfg: Config, format: u64) {
        let s = Store::open(d, cfg).unwrap();
        assert_eq!(ctl_u64(&d.join("graph").join("ctl"), C_FORMAT).unwrap(), FORMAT_NO_CLAIMS);
        s.reader().read(|v| {
            for (i, e) in exts().iter().enumerate() {
                let id = v.lookup(&Fingerprint([i as u8 + 1; 12])).unwrap();
                let want = if format == 3 { Ext { ladder_bought: 0, ..*e } } else { *e };
                assert_eq!(v.ext(id).unwrap(), want);
            }
        });
        assert!(s.scrub().unwrap().mismatches.is_empty());
    }

    #[test]
    fn upgrades_formats_3_and_4() {
        for format in [3, 4] {
            let (d, cfg) = old_store(format);
            assert_eq!(upgrade(d.path(), &cfg).unwrap(), format);
            check(d.path(), cfg, format);
        }
    }

    #[test]
    fn finishes_an_interrupted_upgrade() {
        // A crash after the marker (the new file written, not yet swapped in).
        let (d, cfg) = old_store(4);
        let g = d.path().join("graph");
        {
            let s = Store::open_format(d.path(), Config { background_checkpoint: false, ..cfg.clone() }, 4).unwrap();
            s.checkpoint().unwrap();
        }
        let n = ctl_u64(&g.join("ctl"), C_EXTS).unwrap() as usize;
        let old = std::fs::read(g.join("ext.col")).unwrap();
        let mut new = vec![0u8; n * NEW_EXT];
        for i in 0..n {
            new[i * NEW_EXT..i * NEW_EXT + 72].copy_from_slice(&old[i * 72..(i + 1) * 72]);
        }
        std::fs::write(g.join("ext.col.new"), new).unwrap();
        std::fs::write(g.join("upgrade-ext"), "test").unwrap();
        // Opening finishes it (and does not rewrite the file again).
        check(d.path(), cfg, 4);
        assert!(!g.join("upgrade-ext").exists() && !g.join("ext.col.new").exists());
    }
}
