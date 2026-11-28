//! Per-call latency of the read side on a real av2-store (the api-golden
//! fixture copied into it): `api/query`, `api/principal-variations`,
//! `api/backed-source` and the explorer's table, each on every fixture
//! position, `--rounds` times (default 20).  One thread, release build:
//!
//! ```text
//! cargo run --release -p av2-view --example latency
//! ```

#[path = "../tests/common/mod.rs"]
mod common;

use av2_model::GraphRead;
use av2_model::key::Key;
use av2_view::lines::LineBudget;
use common::{Source, load_fixture, to_store};
use std::time::Instant;

/// `(name, path, extra query parameters)` of one measured call.
type Call = (&'static str, &'static str, Vec<(String, String)>);

fn stats(name: &str, mut t: Vec<f64>) {
    t.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let q = |p: f64| t[((t.len() - 1) as f64 * p).round() as usize];
    let mean = t.iter().sum::<f64>() / t.len() as f64;
    println!("| {name} | {} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} |", t.len(), mean, q(0.5), q(0.9), q(0.99), q(1.0));
}

fn main() {
    let rounds: usize = std::env::args().skip_while(|a| a != "--rounds").nth(1).and_then(|v| v.parse().ok()).unwrap_or(20);
    let fx = load_fixture();
    let dir = std::env::temp_dir().join(format!("av2-view-latency-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (store, searched) = to_store(&fx, &dir);
    let reader = store.reader();
    let keys: Vec<String> = fx.positions.keys().cloned().collect();
    println!("{} fixture positions, {rounds} rounds, times in microseconds", keys.len());
    println!("| call | n | mean | p50 | p90 | p99 | max |");
    println!("|---|---:|---:|---:|---:|---:|---:|");
    let fens: Vec<String> =
        reader.read(|v| keys.iter().filter_map(|k| v.lookup(&Key::from_hex(k).unwrap().fingerprint()).and_then(|id| v.fen(id))).collect());
    let calls: [Call; 4] = [
        ("api/query", "/atomicdb/api/query", vec![]),
        ("api/query?opening=1", "/atomicdb/api/query", vec![("opening".into(), "1".into())]),
        ("api/principal-variations (5x5)", "/atomicdb/api/principal-variations", vec![]),
        ("api/backed-source", "/atomicdb/api/backed-source", vec![]),
    ];
    for (name, path, extra) in calls {
        // Warm-up: the first call pays the move generator's initialisation.
        for fen in fens.iter().take(5) {
            let q = vec![("fen".to_string(), fen.clone())];
            reader.read(|v| av2_view::api::get(&Source { g: v, searched: &searched }, path, &q));
        }
        let mut t = Vec::new();
        for _ in 0..rounds {
            for fen in &fens {
                let mut q = vec![("fen".to_string(), fen.clone())];
                q.extend(extra.iter().cloned());
                let s = Instant::now();
                let a = reader.read(|v| av2_view::api::get(&Source { g: v, searched: &searched }, path, &q));
                t.push(s.elapsed().as_secs_f64() * 1e6);
                assert_eq!(a.unwrap().status, 200);
            }
        }
        stats(name, t);
    }
    for (name, legal_given) in [("explorer table (legal moves generated)", false), ("explorer table (legal moves given)", true)] {
        let mut t = Vec::new();
        let ids: Vec<(av2_model::PosId, Vec<String>)> = reader.read(|v| {
            fens.iter()
                .map(|f| {
                    let id = v.lookup(&Key::of_canonical_fen(f).fingerprint()).unwrap();
                    (id, av2_chess::legal_moves(f).unwrap_or_default())
                })
                .collect()
        });
        for _ in 0..rounds {
            for (id, legal) in &ids {
                let s = Instant::now();
                let rows = reader.read(|v| {
                    let src = Source { g: v, searched: &searched };
                    let legal = legal_given.then(|| legal.clone());
                    av2_view::explorer::explorer_table(&src, *id, None, legal, &mut LineBudget::default()).rows.len()
                });
                t.push(s.elapsed().as_secs_f64() * 1e6);
                std::hint::black_box(rows);
            }
        }
        stats(name, t);
    }
    drop(reader);
    store.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
