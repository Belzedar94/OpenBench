//! What the walk of each proof says, as one line a file, and the time of all
//! of them: to compare two versions of `provari_walk.rs` on real proofs.
//!
//!   walk_dump TABLES FILE...

use av2_prepare::provari_walk::walk;
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};

fn main() {
    let mut args = std::env::args().skip(1);
    let tables = args.next().expect("the folders of the tables, or -");
    let tables = (tables != "-").then(|| av2_tb::Tablebases::open_list_with(&tables, av2_tb::Access::Mmap));
    let probe = |fen: &str, men: usize| tables.as_ref().and_then(|t| t.probe_wdl(fen, men));
    let (mut walked, mut listed) = (Duration::ZERO, Duration::ZERO);
    for file in args {
        let bytes = std::fs::read(&file).expect("the file");
        let from = Instant::now();
        let w = walk(&bytes, tables.is_some().then_some(&probe), 4_000_000);
        walked += from.elapsed();
        let name = file.rsplit('/').next().unwrap_or(&file);
        let w = match w {
            Ok(w) => w,
            Err(e) => {
                println!("{name} {e}");
                continue;
            }
        };
        let from = Instant::now();
        let l = w.list(4_000_000);
        listed += from.elapsed();
        let mut sum = Sha256::new();
        for r in &l.rows {
            sum.update(format!("{r:?}"));
        }
        let (rows, winner, complete) = (l.rows.len(), l.winner_rows, l.complete);
        println!("{name} {} {} {} {rows} {winner} {complete} {:x}", w.won, w.moves, w.distinct(), sum.finalize());
    }
    eprintln!("walks {:.1} s, lists {:.1} s", walked.as_secs_f64(), listed.as_secs_f64());
}
