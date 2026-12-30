//! av2-text: what the text in a store's blob arena is made of, and how much
//! storing mate lines once would save (docs/fullscale.md section 7, in commit dfd6781f).
//!
//! ```text
//! av2-text --db DIR [--json OUT] [--sample-every 1000]
//! ```
//!
//! Reads `graph/ctl` and `graph/blob.arena` straight from the files, read-only
//! and sequentially (it does not open the store, so it can run beside a live
//! writer; the arena is append-only and read up to the tail `ctl` records).
//! Blobs are classified by content: `{...}` and `[...]` analysis JSON
//! (`last_analysis` lists and `analysis_passes`; the `raw` bytes and the
//! deflate estimate cover both), FEN text (a blob FEN), anything else a witness line (`won_line`,
//! moves separated by spaces).
//!
//! Witness lines: a mate line is stored at every position along it, each copy
//! one move shorter than its parent's.  Counted: lines equal to another line
//! (exact duplicates) and lines whose tail (the line without its first move)
//! is itself a stored line, which could be stored as one move plus a
//! reference.  Analysis JSON: the bytes of the `raw` engine lines (they repeat
//! the `pv` arrays, the score and the depth), and a deflate estimate on every
//! N-th blob.

use av2_store::blobcodec::{PACKED, unpack};
use av2_store::layout::{C_BLOB_TAIL, C_EXTS, C_POSITIONS};
use av2_tools::{Args, die, emit};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::time::Instant;
use xxhash_rust::xxh3::xxh3_64;

#[derive(Default)]
struct Class {
    n: u64,
    bytes: u64,
}

fn open_seq(p: &std::path::Path) -> File {
    let mut o = std::fs::OpenOptions::new();
    o.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_SEQUENTIAL_SCAN: let the cache drop what was read.
        o.custom_flags(0x0800_0000);
    }
    o.open(p).unwrap_or_else(|e| die(&format!("{}: {e}", p.display())))
}

/// Total length of the string values of `"raw": "..."` in an analysis blob.
fn raw_bytes(b: &[u8]) -> u64 {
    let pat = b"\"raw\": \"";
    let mut total = 0u64;
    let mut i = 0usize;
    while let Some(p) = b[i..].windows(pat.len()).position(|w| w == pat) {
        let s = i + p + pat.len();
        let mut j = s;
        while j < b.len() && b[j] != b'"' {
            j += if b[j] == b'\\' { 2 } else { 1 };
        }
        total += (j.min(b.len()) - s) as u64 + pat.len() as u64 + 1;
        i = j.min(b.len());
    }
    total
}

fn main() {
    let a = Args::parse();
    let db = a.path("db");
    let out = a.get("json").map(std::path::PathBuf::from);
    let every = a.n("sample-every", 1000).max(1);
    let g = db.join("graph");
    let mut ctl = [0u8; 128];
    File::open(g.join("ctl")).and_then(|mut f| f.read_exact(&mut ctl)).unwrap_or_else(|e| die(&e.to_string()));
    let at = |off: usize| u64::from_le_bytes(ctl[off..off + 8].try_into().unwrap());
    let (tail, positions, exts) = (at(C_BLOB_TAIL), at(C_POSITIONS), at(C_EXTS));
    let t0 = Instant::now();
    let mut r = BufReader::with_capacity(8 << 20, open_seq(&g.join("blob.arena")));
    r.seek(SeekFrom::Start(8)).unwrap();
    let mut pos = 8u64;
    let (mut analysis, mut passes, mut fens, mut lines) = (Class::default(), Class::default(), Class::default(), Class::default());
    let (mut raw, mut sampled_in, mut sampled_out) = (0u64, 0u64, 0u64);
    let mut line_hash: Vec<u64> = Vec::new();
    // (hash of the tail, bytes the line could save, length of the line)
    let mut tails: Vec<(u64, u32)> = Vec::new();
    let mut moves_total = 0u64;
    let mut buf = Vec::new();
    while pos + 4 <= tail {
        let mut lb = [0u8; 4];
        r.read_exact(&mut lb).unwrap_or_else(|e| die(&format!("at {pos}: {e}")));
        let word = u32::from_le_bytes(lb);
        let len = (word & !PACKED) as usize;
        if pos + 4 + len as u64 > tail {
            die(&format!("blob at {pos} of {len} bytes runs past the tail {tail}"));
        }
        buf.resize(len, 0);
        r.read_exact(&mut buf).unwrap();
        pos += 4 + len as u64;
        // A packed blob counts as the text it stands for.
        if word & PACKED != 0 {
            buf = unpack(&buf).unwrap_or_else(|| die(&format!("the packed blob before {pos} does not unpack")));
        }
        let len = buf.len();
        let b = &buf[..];
        match b.first() {
            Some(b'{') => {
                analysis.n += 1;
                analysis.bytes += len as u64;
                raw += raw_bytes(b);
                if analysis.n.is_multiple_of(every) {
                    let mut z = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
                    z.write_all(b).unwrap();
                    sampled_in += len as u64;
                    sampled_out += z.finish().unwrap().len() as u64;
                }
            }
            Some(b'[') => {
                // `last_analysis` as v1 stores it (a list of engine lines) and
                // `analysis_passes`: the same shape.
                passes.n += 1;
                passes.bytes += len as u64;
                raw += raw_bytes(b);
                if passes.n.is_multiple_of(every) {
                    let mut z = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
                    z.write_all(b).unwrap();
                    sampled_in += len as u64;
                    sampled_out += z.finish().unwrap().len() as u64;
                }
            }
            _ if b.contains(&b'/') => {
                fens.n += 1;
                fens.bytes += len as u64;
            }
            _ => {
                lines.n += 1;
                lines.bytes += len as u64;
                moves_total += b.split(|&c| c == b' ').filter(|m| !m.is_empty()).count() as u64;
                line_hash.push(xxh3_64(b));
                if let Some(sp) = b.iter().position(|&c| c == b' ') {
                    // Stored as its first move and a reference: about 5 + 8 bytes.
                    let save = (len as i64 - 13).max(0) as u32;
                    tails.push((xxh3_64(&b[sp + 1..]), save));
                }
            }
        }
    }
    line_hash.sort_unstable();
    let before = line_hash.len();
    line_hash.dedup();
    let dup_lines = before - line_hash.len();
    let uniq = line_hash;
    let (mut tail_hits, mut tail_save) = (0u64, 0u64);
    for (h, save) in &tails {
        if uniq.binary_search(h).is_ok() {
            tail_hits += 1;
            tail_save += *save as u64;
        }
    }
    let line_avg = lines.bytes as f64 / lines.n.max(1) as f64;
    emit(
        &out,
        &format!(
            "{{\"stage\":\"text\",\"positions\":{positions},\"ext_records\":{exts},\"blob_tail\":{tail},\"secs\":{:.1},\"analysis\":{{\"n\":{},\"bytes\":{},\"raw_line_bytes\":{raw},\"deflate_ratio_sample\":{:.3}}},\"analysis_lists\":{{\"n\":{},\"bytes\":{}}},\"fen_blobs\":{{\"n\":{},\"bytes\":{}}},\"won_lines\":{{\"n\":{},\"bytes\":{},\"avg_bytes\":{line_avg:.1},\"avg_moves\":{:.1},\"exact_duplicates\":{dup_lines},\"tail_is_a_stored_line\":{tail_hits},\"bytes_saved_by_tail_refs\":{tail_save}}}}}",
            t0.elapsed().as_secs_f64(),
            analysis.n,
            analysis.bytes,
            sampled_out as f64 / sampled_in.max(1) as f64,
            passes.n,
            passes.bytes,
            fens.n,
            fens.bytes,
            lines.n,
            lines.bytes,
            moves_total as f64 / lines.n.max(1) as f64,
        ),
    );
}
