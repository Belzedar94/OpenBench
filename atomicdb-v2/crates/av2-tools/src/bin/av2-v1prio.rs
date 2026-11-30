//! av2-v1prio: write `<store>/v1prio.col` from a v1 `pg_dump -Fc` archive
//! for a store that already exists (one loaded before `av2-load` wrote the
//! file).  `av2-load --pgdump` writes it itself.
//!
//! ```text
//! av2-v1prio --pgdump FILE --store DIR [--json OUT]
//! ```
//!
//! One pass over the archive's position block (key and priority of every
//! row), each key looked up in the store.  The store is opened as the only
//! writer: run it with the follower and the writer stopped.  Positions the
//! archive does not have (created after it) keep 0.0, v1's default; the
//! tombstones and revivals made after the archive are the queue import's
//! business (docs/queue.md section 15).

use av2_model::{Fingerprint, GraphRead};
use av2_tools::pgdump::Archive;
use av2_tools::{Args, die, emit};
use std::time::Instant;

fn main() {
    let a = Args::parse();
    let dump = a.path("pgdump");
    let dir = a.path("store");
    let out = a.get("json").map(std::path::PathBuf::from);
    let t0 = Instant::now();
    let store = av2_store::Store::open(&dir, av2_store::Config { background_checkpoint: false, ..av2_store::Config::default() })
        .unwrap_or_else(|e| die(&format!("{}: {e}", dir.display())));
    let reader = store.reader();
    let n = reader.read(|g| g.len());
    let mut ar = Archive::open(&dump).unwrap_or_else(|e| die(&format!("{}: {e}", dump.display())));
    ar.locate().unwrap_or_else(|e| die(&e.to_string()));
    let mut rows = ar.rows("atomicdb_position").unwrap_or_else(|e| die(&e.to_string()));
    let cols = rows.columns().to_vec();
    let kc = cols.iter().position(|c| c == "key").unwrap_or_else(|| die("no column key in the dump"));
    let pc = cols.iter().position(|c| c == "priority").unwrap_or_else(|| die("no column priority in the dump"));
    let mut w = av2_tools::v1prio::Writer::create(&dir, n).unwrap_or_else(|e| die(&e));
    let (mut read, mut unknown, mut bad, mut tombstones) = (0u64, 0u64, 0u64, 0u64);
    while let Some(line) = rows.next_line().unwrap_or_else(|e| die(&e.to_string())) {
        read += 1;
        let mut key = &b""[..];
        let mut prio = &b""[..];
        for (i, f) in line.split(|&c| c == b'\t').enumerate() {
            if i == kc {
                key = f;
            } else if i == pc {
                prio = f;
            }
            if i >= kc.max(pc) {
                break;
            }
        }
        let v: f64 = match std::str::from_utf8(prio).ok().filter(|s| *s != "\\N").map(str::parse) {
            None => 0.0,
            Some(Ok(v)) => v,
            Some(Err(_)) => {
                bad += 1;
                continue;
            }
        };
        if v == 0.0 {
            continue;
        }
        let fp = std::str::from_utf8(key).ok().and_then(|s| Fingerprint::from_hex(s).ok());
        match fp.and_then(|fp| reader.read(|g| g.lookup(&fp))) {
            Some(id) => {
                if v <= av2_tools::v1prio::TOMBSTONE_AT_OR_BELOW {
                    tombstones += 1;
                }
                w.set(id.0, v)
            }
            None => unknown += 1,
        }
        if read.is_multiple_of(20_000_000) {
            eprintln!("positions: {}M rows, {:.0} s", read / 1_000_000, t0.elapsed().as_secs_f64());
        }
    }
    let nonzero = w.finish().unwrap_or_else(|e| die(&e));
    drop(store);
    emit(
        &out,
        &format!(
            "{{\"stage\":\"v1prio\",\"store_positions\":{n},\"dump_rows\":{read},\"nonzero\":{nonzero},\"tombstones\":{tombstones},\"unknown_keys\":{unknown},\"bad_values\":{bad},\"secs\":{:.1}}}",
            t0.elapsed().as_secs_f64()
        ),
    );
}
