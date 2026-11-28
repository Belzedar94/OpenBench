//! The zeroing-move differential check: `av2_rules::exact::BoardZeroing`
//! (the board rule the rules port uses by default) against
//! [`av2_prepare::FsfZeroing`] (the engine, as v1's `logic.is_zeroing`), for
//! every legal move of every position of a golden file
//! (`av2-chess/tools/golden.py` output; its `kids[i][2]` is v1's own answer,
//! checked too).
//!
//! ```text
//! cargo run --release -p av2-prepare --example zeroing_diff -- golden.jsonl...
//! ```

use av2_model::Move;
use av2_rules::exact::{BoardZeroing, Zeroing};
use serde_json::Value;
use std::io::{BufRead, BufReader};

fn main() {
    let (mut positions, mut moves, mut board_vs_engine, mut engine_vs_v1) = (0u64, 0u64, 0u64, 0u64);
    let mut examples = Vec::new();
    let mut fsf = av2_prepare::FsfZeroing;
    let mut board = BoardZeroing;
    for f in std::env::args().skip(1) {
        for l in BufReader::new(std::fs::File::open(&f).unwrap()).lines() {
            let l = l.unwrap();
            let Ok(rec) = serde_json::from_str::<Value>(&l) else { continue };
            let canon = rec["canon"].as_str().unwrap();
            positions += 1;
            for (i, m) in rec["moves"].as_array().unwrap().iter().enumerate() {
                let uci = m.as_str().unwrap();
                let mv = Move::parse(uci).unwrap();
                let e = fsf.is_zeroing(canon, mv);
                let b = board.is_zeroing(canon, mv);
                let v1 = rec["kids"][i][2].as_bool().unwrap();
                moves += 1;
                if e != v1 {
                    engine_vs_v1 += 1;
                }
                if b != e {
                    board_vs_engine += 1;
                    if examples.len() < 10 {
                        examples.push(format!("{canon} {uci}: board={b} engine={e} v1={v1}"));
                    }
                }
            }
        }
    }
    println!("{positions} positions, {moves} moves; board vs engine: {board_vs_engine} differ; engine vs v1: {engine_vs_v1} differ");
    for e in examples {
        println!("  {e}");
    }
}
