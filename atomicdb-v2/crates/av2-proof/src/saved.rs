//! The proof tables in a file, kept from one run of the server to the next.
//!
//! D5 computes the numbers in memory, so every start rebuilt them from the
//! whole tree: 17 minutes on 10-Dec-2026, 44 to 70 on 26-Dec-2026, and the
//! site was slow all that time.  A server that stops in order knows them
//! already.  It writes them here with the number of the last frame they hold,
//! and the next start reads them back.
//!
//! The file is only a cache.  It counts for one state of the store
//! ([`Stamp::seq`]) and one way to calculate ([`Stamp::rule`]); any difference,
//! or a damaged file, and the tables are rebuilt as before.
//!
//! Layout, little-endian: `MAGIC`, the stamp (JSON, length first), the tables
//! (id, kinds, explicit rows), then the CRC-32 of everything before it.

use crate::maintain::Proofs;
use crate::table::{ProofTable, Row};
use av2_model::Move;
use std::io::{Error, ErrorKind, Read, Result, Write};

const MAGIC: &[u8; 8] = b"AV2PNT01";
/// Raise it with every change of what a row holds for the same graph (the
/// numbers, their caps, the loop rule, the entropy): a table saved by an
/// older rule is then rebuilt.
pub const FORMULA: u32 = 1;
const ROW: usize = 37;

/// What the saved tables are the tables of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stamp {
    /// The last frame applied to the graph and to the tables.
    pub seq: u64,
    /// Positions in the graph.
    pub positions: u64,
    /// When the tables were last calculated from scratch (unix seconds).
    pub rebuilt: u64,
    pub rule: String,
}

/// The way `p` calculates: the formula, the refresh settings, the campaigns.
pub fn rule_of(p: &Proofs) -> String {
    let campaigns: Vec<_> = p.campaigns.iter().map(|c| (c.id, c.root, c.goal, c.active)).collect();
    format!("{FORMULA} {:?} {campaigns:?}", p.cfg)
}

struct Crc<T>(T, crc32fast::Hasher);
impl<W: Write> Write for Crc<W> {
    fn write(&mut self, b: &[u8]) -> Result<usize> {
        let n = self.0.write(b)?;
        self.1.update(&b[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> Result<()> {
        self.0.flush()
    }
}
impl<R: Read> Crc<R> {
    fn bytes(&mut self, b: &mut [u8]) -> Result<()> {
        self.0.read_exact(b)?;
        self.1.update(b);
        Ok(())
    }
    fn u64(&mut self) -> Result<u64> {
        let mut b = [0; 8];
        self.bytes(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }
    /// A length, refused above `most` (a damaged file must not ask for memory).
    fn len(&mut self, most: u64) -> Result<usize> {
        let n = self.u64()?;
        if n > most { Err(bad("a length out of range")) } else { Ok(n as usize) }
    }
}

fn bad(why: &str) -> Error {
    Error::new(ErrorKind::InvalidData, why)
}

/// Write the active campaigns' tables.
pub fn write(p: &Proofs, stamp: &Stamp, w: impl Write) -> Result<()> {
    let mut w = Crc(std::io::BufWriter::with_capacity(1 << 20, w), crc32fast::Hasher::new());
    w.write_all(MAGIC)?;
    let head =
        serde_json::json!({"seq": stamp.seq, "positions": stamp.positions, "rebuilt": stamp.rebuilt, "rule": stamp.rule}).to_string();
    w.write_all(&(head.len() as u64).to_le_bytes())?;
    w.write_all(head.as_bytes())?;
    let active: Vec<_> = p.campaigns.iter().filter(|c| c.active).filter_map(|c| p.table(c.id).map(|t| (c.id, t))).collect();
    w.write_all(&(active.len() as u64).to_le_bytes())?;
    for (id, t) in active {
        let kinds = t.kinds();
        w.write_all(&u64::from(id).to_le_bytes())?;
        w.write_all(&(kinds.len() as u64).to_le_bytes())?;
        w.write_all(kinds)?;
        w.write_all(&(t.explicit_rows() as u64).to_le_bytes())?;
        for (pos, r) in t.explicit() {
            let mut b = [0u8; ROW];
            b[..8].copy_from_slice(&pos.0.to_le_bytes());
            b[8..16].copy_from_slice(&r.pn.to_le_bytes());
            b[16..24].copy_from_slice(&r.dn.to_le_bytes());
            b[24..32].copy_from_slice(&r.born.to_le_bytes());
            b[32..34].copy_from_slice(&r.selected.0.to_le_bytes());
            b[34..36].copy_from_slice(&r.h.to_le_bytes());
            b[36] = u8::from(r.expanded);
            w.write_all(&b)?;
        }
    }
    let crc = w.1.clone().finalize();
    w.0.write_all(&crc.to_le_bytes())?;
    w.0.flush()
}

fn read_stamp<R: Read>(r: &mut Crc<R>) -> Result<Stamp> {
    let mut m = [0; 8];
    r.bytes(&mut m)?;
    if &m != MAGIC {
        return Err(bad("not a proof table file"));
    }
    let mut head = vec![0; r.len(1 << 20)?];
    r.bytes(&mut head)?;
    let v: serde_json::Value = serde_json::from_slice(&head)?;
    let n = |k: &str| v[k].as_u64().ok_or_else(|| bad("the stamp"));
    let rule = v["rule"].as_str().ok_or_else(|| bad("the stamp"))?.to_string();
    Ok(Stamp { seq: n("seq")?, positions: n("positions")?, rebuilt: n("rebuilt")?, rule })
}

/// Only the stamp, from the start of the file.
pub fn stamp(r: impl Read) -> Result<Stamp> {
    read_stamp(&mut Crc(r, crc32fast::Hasher::new()))
}

/// The stamp and each campaign's table.
pub fn read(r: impl Read) -> Result<(Stamp, Vec<(u32, ProofTable)>)> {
    let mut r = Crc(std::io::BufReader::with_capacity(1 << 20, r), crc32fast::Hasher::new());
    let stamp = read_stamp(&mut r)?;
    let mut out = Vec::new();
    for _ in 0..r.len(1 << 16)? {
        let id = u32::try_from(r.u64()?).map_err(|_| bad("a campaign"))?;
        // `kind` grows to a power of two: at most twice what the positions need.
        let mut kinds = vec![0; r.len((stamp.positions / 2).max(4096))?];
        r.bytes(&mut kinds)?;
        let rows = r.len(stamp.positions)?;
        let mut t = ProofTable::with_kinds(kinds, rows);
        for _ in 0..rows {
            let mut b = [0u8; ROW];
            r.bytes(&mut b)?;
            let u = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
            let s = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]);
            t.restore(u(0), Row { pn: u(8), dn: u(16), born: u(24), selected: Move(s(32)), h: s(34), expanded: b[36] != 0 });
        }
        if !t.is_whole() {
            return Err(bad("rows and kinds do not agree"));
        }
        out.push((id, t));
    }
    let want = r.1.clone().finalize();
    let mut crc = [0; 4];
    r.0.read_exact(&mut crc)?;
    if u32::from_le_bytes(crc) != want {
        return Err(bad("the checksum"));
    }
    Ok((stamp, out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::campaign::Campaign;
    use crate::refresh::RefreshConfig;
    use av2_model::PosId;

    fn proofs() -> Proofs {
        let mut p = Proofs::new(vec![Campaign::default_for(1, PosId(0))], RefreshConfig::default());
        let t = p.table_mut(1).unwrap();
        for i in 0..5000u64 {
            let open = Row { pn: i, dn: 3 * i + 1, expanded: i % 2 == 0, selected: Move(i as u16), born: i * 7, h: (i % 900) as u16 };
            t.put(PosId(i * 3), [Row::PROVED, Row::REFUTED, open][i as usize % 3]);
        }
        t.remove(PosId(9));
        p
    }

    #[test]
    fn the_tables_come_back_as_they_were() {
        let p = proofs();
        let s = Stamp { seq: 42, positions: 15_000, rebuilt: 1_798_000_000, rule: rule_of(&p) };
        let mut f = Vec::new();
        write(&p, &s, &mut f).unwrap();
        assert_eq!(stamp(&f[..]).unwrap(), s);
        let (got, tables) = read(&f[..]).unwrap();
        assert_eq!((got, tables.len(), tables[0].0), (s, 1, 1));
        let (a, b) = (p.table(1).unwrap(), &tables[0].1);
        assert_eq!((a.len(), a.explicit_rows()), (b.len(), b.explicit_rows()));
        assert!((0..15_100).all(|i| a.get(PosId(i)) == b.get(PosId(i))), "every field, the entropy and the birth too");
    }

    #[test]
    fn a_damaged_file_is_refused() {
        let p = proofs();
        let s = Stamp { seq: 42, positions: 15_000, rebuilt: 0, rule: rule_of(&p) };
        let mut f = Vec::new();
        write(&p, &s, &mut f).unwrap();
        assert!(read(&f[..f.len() - 1]).is_err(), "cut");
        for at in [3, 200, f.len() / 2, f.len() - 2] {
            let mut g = f.clone();
            g[at] ^= 0x10;
            assert!(read(&g[..]).is_err(), "a changed byte at {at}");
        }
    }

    #[test]
    fn the_rule_names_the_loop_rule_and_the_campaigns() {
        let p = proofs();
        let mut q = p.clone();
        q.cfg.loops = crate::refresh::LoopRule::Exact;
        assert_ne!(rule_of(&p), rule_of(&q));
        let mut q = p.clone();
        q.campaigns[0].root = PosId(5);
        assert_ne!(rule_of(&p), rule_of(&q));
    }

    /// Production's size (`-- --ignored --nocapture`): 14.3M open rows among
    /// 714M positions.
    #[test]
    #[ignore]
    fn the_time_for_a_big_table() {
        let mut p = Proofs::new(vec![Campaign::default_for(1, PosId(0))], RefreshConfig::default());
        let t = p.table_mut(1).unwrap();
        for i in 0..14_300_000u64 {
            t.put(PosId(i * 49), Row { pn: i + 1, dn: 7, expanded: true, selected: Move(5), born: i, h: 9 });
        }
        let s = Stamp { seq: 1, positions: 714_000_000, rebuilt: 0, rule: rule_of(&p) };
        let path = std::env::temp_dir().join("av2-big-proof-table.bin");
        let t0 = std::time::Instant::now();
        let f = std::fs::File::create(&path).unwrap();
        write(&p, &s, &f).unwrap();
        f.sync_all().unwrap();
        eprintln!("written: {} bytes in {:.1} s", f.metadata().unwrap().len(), t0.elapsed().as_secs_f64());
        let t0 = std::time::Instant::now();
        let (_, got) = read(std::fs::File::open(&path).unwrap()).unwrap();
        eprintln!("read: {} rows in {:.1} s", got[0].1.len(), t0.elapsed().as_secs_f64());
        std::fs::remove_file(&path).unwrap();
        assert_eq!(got[0].1.explicit_rows(), 14_300_000);
    }
}
