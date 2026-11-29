//! `cargo run --release -p av2-alice --example bench`: the rules and the
//! game decisions, timed in process.
//!
//! - perft 4 from the start (219,784 leaves);
//! - legal-move generation over the positions of random games;
//! - one move decided (`Games::apply(Move)`: parse, legality, outcome, the
//!   new row) and its JSON answer, over whole random games;
//! - the state poll's read (`find` + `state_reply`) on a table of 10,000
//!   games.

use av2_alice::game::{Games, Request, state_reply};
use av2_alice::rules;
use std::time::Instant;

struct Lcg(u64);
impl Lcg {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((self.0 >> 33) % n as u64) as usize
    }
}

fn pct(v: &mut [f64], p: f64) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[((v.len() as f64 - 1.0) * p) as usize]
}

fn main() {
    let start = rules::start_state();
    let t = Instant::now();
    let n = rules::perft(&start, 4);
    let el = t.elapsed().as_secs_f64();
    println!("perft 4: {n} leaves in {:.1} ms ({:.2} M leaves/s)", el * 1e3, n as f64 / el / 1e6);

    // Random games: positions for movegen, moves for the decisions.
    let mut rng = Lcg(7);
    let mut games: Vec<Vec<String>> = Vec::new();
    let mut positions = Vec::new();
    for _ in 0..200 {
        let mut st = rules::start_state();
        let mut moves = Vec::new();
        for _ in 0..200 {
            if rules::outcome(&st, 1).is_some() {
                break;
            }
            let legal = rules::legal_moves_detailed(&st);
            let (m, after) = legal[rng.below(legal.len())].clone();
            moves.push(rules::move_text(&m));
            positions.push(st);
            st = after;
        }
        games.push(moves);
    }
    let t = Instant::now();
    let mut total = 0usize;
    for p in &positions {
        total += rules::legal_moves(p).len();
    }
    let el = t.elapsed().as_secs_f64();
    println!(
        "legal moves: {} positions, {:.1} moves each, {:.2} us per position",
        positions.len(),
        total as f64 / positions.len() as f64,
        el / positions.len() as f64 * 1e6
    );

    let mut table = Games::default();
    let mut lat = Vec::new();
    let mut now = 1_795_000_000_000i64;
    for (i, moves) in games.iter().enumerate() {
        let (w, b) = (format!("w{i:023}"), format!("b{i:023}"));
        table.apply(&Request::Create {
            now,
            color: "white".into(),
            white_token: w.clone(),
            black_token: b.clone(),
            name: String::new(),
            ip: None,
        });
        table.apply(&Request::Join { now, token: b.clone(), name: String::new() });
        for (k, text) in moves.iter().enumerate() {
            now += 1;
            let token = if k % 2 == 0 { &w } else { &b };
            let r = Request::Move { now, token: token.clone(), text: text.clone(), ply: Some(k.to_string()) };
            let t = Instant::now();
            let (a, row) = table.apply(&r);
            let body = a.body();
            lat.push(t.elapsed().as_secs_f64() * 1e6);
            assert!(row.is_some() && !body.is_empty(), "{a:?}");
        }
    }
    let mean = lat.iter().sum::<f64>() / lat.len() as f64;
    println!(
        "move decided + JSON: {} moves, mean {:.1} us, p50 {:.1} us, p99 {:.1} us",
        lat.len(),
        mean,
        pct(&mut lat.clone(), 0.5),
        pct(&mut lat, 0.99)
    );

    for i in 200..10_000 {
        table.apply(&Request::Create {
            now,
            color: "white".into(),
            white_token: format!("w{i:023}"),
            black_token: format!("b{i:023}"),
            name: String::new(),
            ip: None,
        });
    }
    let mut lat = Vec::new();
    for i in 0..10_000 {
        let token = format!("b{:023}", i % 10_000);
        let t = Instant::now();
        let (g, c) = table.find(&token).unwrap();
        let _ = state_reply(g, c, Some("1"), None);
        lat.push(t.elapsed().as_secs_f64() * 1e6);
    }
    println!("state poll read (10,000 games): p50 {:.2} us, p99 {:.2} us", pct(&mut lat.clone(), 0.5), pct(&mut lat, 0.99));
}
