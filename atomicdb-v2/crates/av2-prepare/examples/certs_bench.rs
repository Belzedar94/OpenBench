//! Speed of the certificate verifiers (SOL-1, SOL-3).
//!
//! `cargo run --release -p av2-prepare --example certs_bench -- [repeats]`
//! (from `atomicdb-v2/`; the survival fixture is v1's mined certificate,
//! read from `atomicdb/data/survive50/`).

use std::time::Instant;

const DEEP: &str = "# atomicdb-proof/1
ruleset atomic-fide-claim-v1
goal WHITE_WIN
root r6k/6pp/8/8/8/8/6PP/3QK2R w K - 0 1
nodes 40
---
O d1d8
A 1 a8d8
O h1f1
A 5 g7g6 h7h6 g7g5 h7h5 h8g8
O f1f8
A 1 h8g7
O f8f7
A 3 g7h8 g7g8 g7h6
O f7h7
T explosion
O f7h7
T explosion
O f7h7
T explosion
O f1f8
A 1 h8h7
O f8h8
A 1 h7g6
O h8h6
T explosion
O f1f8
A 1 h8g7
O f8f7
A 4 g7h8 g7g8 g7h6 g7g6
O f7h7
T explosion
O f7h7
T explosion
O f7h7
T explosion
O f7h7
T explosion
O f1f8
A 1 h8h7
O f8h8
A 1 h7g6
O h8h5
T explosion
O f1f8
T mate
";

fn main() {
    let repeats: u32 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(200);
    let root = "r6k/6pp/8/8/8/8/6PP/3QK2R w K - 0 1";
    av2_prepare::solve::verify_certificate(DEEP, Some(root), Some("WHITE_WIN")).unwrap();
    let t = Instant::now();
    for _ in 0..repeats {
        av2_prepare::solve::verify_certificate(DEEP, Some(root), Some("WHITE_WIN")).unwrap();
    }
    let per = t.elapsed().as_secs_f64() / repeats as f64;
    println!("solve: 40-node certificate {:.1} us/verification, {:.2} us/node", per * 1e6, per * 1e6 / 40.0);

    let mined = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../../atomicdb/data/survive50/mined_king_walk.cert"))
        .unwrap()
        .replace("\r\n", "\n");
    let kr = "6r1/k7/8/8/8/8/8/7K w - - 0 1";
    let lim = av2_prepare::survive::SurvivalLimits::default();
    let rep = av2_prepare::survive::verify_certificate(&mined, Some(kr), lim).unwrap();
    let n = (repeats / 10).max(5);
    let t = Instant::now();
    for _ in 0..n {
        av2_prepare::survive::verify_certificate(&mined, Some(kr), lim).unwrap();
    }
    let per = t.elapsed().as_secs_f64() / n as f64;
    println!(
        "survive: mined certificate ({} states, {} edges, {} positions) {:.2} ms/verification, {:.0} positions/s",
        rep.states,
        rep.edges,
        rep.positions,
        per * 1e3,
        rep.positions as f64 / per
    );
    let blob = av2_prepare::container::compress(mined.as_bytes());
    let t = Instant::now();
    for _ in 0..repeats {
        av2_prepare::container::decompress(Some(&blob), av2_prepare::container::MAX_TEXT_BYTES).unwrap();
    }
    println!("container: gunzip of {} -> {} bytes {:.1} us", blob.len(), mined.len(), t.elapsed().as_secs_f64() / repeats as f64 * 1e6);
}
