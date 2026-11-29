//! The restore drill's verdict on a restored copy: it opens (recovery
//! replays the log kept with the copy over its checkpoint, store.md 6), its
//! page checksums match the manifest, its structure is sound, and its last
//! sequence number is at least the one the backup recorded.

use av2_model::{Edge, GraphRead, PosId};
use serde_json::{Value, json};
use std::path::Path;
use std::time::Instant;

#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Fail unless the copy reaches this sequence number.
    pub expect_seq: Option<u64>,
    /// Hash the whole logical content (O(positions); minutes at 200M).
    pub digest: bool,
    /// Walk every position's edges and parents (O(positions + edges)).
    pub structure: bool,
}

/// Verify the store in `dir`; `Ok(report)` with `"ok": true|false`.
pub fn verify(dir: &Path, o: &Options) -> Result<Value, String> {
    let t0 = Instant::now();
    let store = crate::rollback::open_quiet(dir)?;
    let open_ms = t0.elapsed().as_secs_f64() * 1e3;
    let rec = store.recovery.clone();
    let last = store.last_seq();
    let scrub = store.scrub().map_err(|e| e.to_string())?;
    let reader = store.reader();
    let positions = reader.read(|v| v.len());
    let mut problems: Vec<String> = Vec::new();
    if !scrub.mismatches.is_empty() {
        problems.push(format!(
            "{} chunks fail their page checksum: {:?}",
            scrub.mismatches.len(),
            &scrub.mismatches[..scrub.mismatches.len().min(8)]
        ));
    }
    if let Some(want) = o.expect_seq
        && last < want
    {
        problems.push(format!("last_seq {last} is below the expected {want}"));
    }
    let mut edges_total = 0u64;
    if o.structure {
        reader.read(|v| {
            edges_total = 0;
            let mut es: Vec<Edge> = Vec::new();
            let mut ps: Vec<PosId> = Vec::new();
            let n = v.len();
            for id in 0..n {
                es.clear();
                v.children(PosId(id), &mut es);
                edges_total += es.len() as u64;
                if let Some(e) = es.iter().find(|e| e.child.0 >= n) {
                    problems.push(format!("position {id}: edge {} to {} beyond the end ({n})", e.mv.to_uci(), e.child.0));
                    break;
                }
                ps.clear();
                v.parents(PosId(id), &mut ps);
                if let Some(p) = ps.iter().find(|p| p.0 >= n) {
                    problems.push(format!("position {id}: parent {} beyond the end ({n})", p.0));
                    break;
                }
            }
        });
    }
    let digest = if o.digest {
        let d = reader.read(|v| {
            let mut pairs = Vec::new();
            v.key_pairs(&mut pairs);
            av2_store::digest::digest(v, pairs)
        });
        Some(format!("{d:032x}"))
    } else {
        None
    };
    let report = json!({
        "stage": "restore_verify",
        "ok": problems.is_empty(),
        "dir": dir.display().to_string(),
        "checkpoint_seq": rec.checkpoint_seq,
        "last_seq": last,
        "frames_replayed": rec.frames_replayed,
        "bytes_replayed": rec.bytes_replayed,
        "torn_tail_bytes": rec.torn_tail_bytes,
        "recovery_ms": rec.micros as f64 / 1e3,
        "open_ms": open_ms,
        "positions": positions,
        "edges": if o.structure { json!(edges_total) } else { Value::Null },
        "scrub": {"manifest_seq": scrub.manifest_seq, "checked": scrub.checked, "skipped": scrub.skipped, "mismatches": scrub.mismatches.len()},
        "digest": digest,
        "problems": problems,
        "seconds": t0.elapsed().as_secs_f64(),
    });
    drop(store);
    Ok(report)
}
