//! av2-pgdump: look inside a `pg_dump -Fc` archive without Postgres.
//!
//! ```text
//! av2-pgdump --dump FILE                      table data blocks and their offsets
//! av2-pgdump --dump FILE --table T [--head N] first N rows of T, decoded (tab-separated)
//! av2-pgdump --dump FILE --table T --count    rows, decompressed bytes and throughput
//! ```

use av2_tools::pgdump::Archive;
use av2_tools::{Args, die};
use std::time::Instant;

fn main() {
    let a = Args::parse();
    let mut ar = Archive::open(&a.path("dump")).unwrap_or_else(|e| die(&e.to_string()));
    let t0 = Instant::now();
    let found = ar.locate().unwrap_or_else(|e| die(&e.to_string()));
    let Some(table) = a.get("table") else {
        println!(
            "archive {}.{}.{}, compression {:?}, {} TOC entries, data from byte {}, {found} complete blocks located in {:.1} s",
            ar.version.0,
            ar.version.1,
            ar.version.2,
            ar.compression,
            ar.entries.len(),
            ar.data_start,
            t0.elapsed().as_secs_f64()
        );
        for e in ar.entries.iter().filter(|e| e.desc == "TABLE DATA") {
            println!("{:>6} {:>14} {}", e.dump_id, e.offset.map(|o| o.to_string()).unwrap_or_else(|| "-".into()), e.tag);
        }
        return;
    };
    let mut rows = ar.rows(table).unwrap_or_else(|e| die(&e.to_string()));
    if a.flag("count") {
        let t = Instant::now();
        while rows.next_line().unwrap_or_else(|e| die(&e.to_string())).is_some() {}
        let s = t.elapsed().as_secs_f64();
        println!(
            "{{\"table\":\"{table}\",\"rows\":{},\"bytes\":{},\"secs\":{s:.2},\"mb_per_s\":{:.1}}}",
            rows.rows,
            rows.bytes,
            rows.bytes as f64 / 1e6 / s.max(1e-9)
        );
        return;
    }
    let n = a.n("head", 5);
    println!("{}", rows.columns().join("\t"));
    let mut rec = csv::StringRecord::new();
    for _ in 0..n {
        if !rows.next_record(&mut rec).unwrap_or_else(|e| die(&e.to_string())) {
            break;
        }
        println!("{}", rec.iter().map(|f| f.replace('\t', "\\t").replace('\n', "\\n")).collect::<Vec<_>>().join("\t"));
    }
}
