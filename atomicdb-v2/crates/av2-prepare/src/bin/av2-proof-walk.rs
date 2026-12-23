//! `av2-proof-walk [--tb DIR;DIR] [--most N] FILE.pvr...`: walk provari proofs
//! and count their positions, one line of JSON each.  Measurement only.

use av2_prepare::provari_walk::{How, walk};
use std::time::Instant;

fn main() {
    let (mut tb, mut most, mut files) = (String::new(), 10_000usize, Vec::new());
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--tb" => tb = args.next().expect("--tb DIRS"),
            "--most" => most = args.next().and_then(|v| v.parse().ok()).expect("--most N"),
            _ => files.push(a),
        }
    }
    let tables = av2_tb::Tablebases::open_list(&tb);
    let probe = |fen: &str, men: usize| tables.probe_wdl(fen, men);
    for f in files {
        let bytes = match std::fs::read(&f) {
            Ok(b) => b,
            Err(e) => {
                println!("{}", serde_json::json!({"file": f, "error": e.to_string()}));
                continue;
            }
        };
        let t = Instant::now();
        let w = match walk(&bytes, tables.is_open().then_some(&probe), 5_000_000) {
            Ok(w) => w,
            Err(e) => {
                println!("{}", serde_json::json!({"file": f, "error": e}));
                continue;
            }
        };
        let walked = t.elapsed().as_secs_f64();
        let t = Instant::now();
        let l = w.list(most);
        let how = |h: How| l.rows.iter().filter(|r| r.step.is_some_and(|s| s.how == h)).count();
        println!(
            "{}",
            serde_json::json!({"file": f, "bytes": bytes.len(), "moves": w.moves, "tablebases": w.tablebases, "won": w.won,
                "distinct": w.distinct(), "rows": l.rows.len(), "winner_rows": l.winner_rows, "complete": l.complete,
                "edges": l.rows.iter().map(|r| r.next.len()).sum::<usize>(), "table": how(How::Table), "at_once": how(How::AtOnce),
                "in_two": how(How::InTwo), "walk_s": walked, "list_s": t.elapsed().as_secs_f64()})
        );
    }
}
