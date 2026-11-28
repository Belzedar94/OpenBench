//! Speed of `revoke_closure` (REV-1) on synthetic shapes.
//!
//! `cargo run --release -p av2-closure --example revoke_bench`
//!
//! - chain: a `MATE_PV` leaf under a chain of `MINIMAX` ancestors of length L
//!   (every ancestor falls; the re-closing cascade finds nothing);
//! - fan: the leaf under P parents, each `MINIMAX` with a spare winning
//!   child (every parent is re-checked and kept).

use av2_closure::Out;
use av2_closure::revoke::revoke_closure;
use av2_model::record::F_EXPANDED;
use av2_model::{Closure, PosId, Proof, Status};
use av2_rules::climb::ClimbEnv;
use av2_rules::config::RulesConfig;
use av2_rules::effects::{Attribution, NoEffects};
use av2_rules::exact::BoardZeroing;
use av2_rules::loops::NoLoops;
use av2_rules::purchase::NoPurchases;
use av2_rules::testkit::Fixture;
use std::time::Instant;

fn run(f: &mut Fixture, seed: PosId) -> (usize, f64) {
    let cfg = RulesConfig::default();
    let attr = Attribution::default();
    let (mut fx, mut z, mut t, mut l) = (NoEffects, BoardZeroing, NoPurchases, NoLoops);
    let mut env = ClimbEnv { cfg: &cfg, effects: &mut fx, zeroing: &mut z, tasks: &mut t, loops: &mut l, attribution: &attr };
    let mut out = Out::default();
    let s = Instant::now();
    let r = revoke_closure(&mut f.g, &mut env, &mut out, seed, "bench", true, false).unwrap();
    (r.revoked.len(), s.elapsed().as_secs_f64())
}

fn chain(len: usize) -> (Fixture, PosId) {
    let mut f = Fixture::new();
    let leaf = f.named("leaf", false);
    f.closed(leaf, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(1), None, "");
    f.set_won_line(leaf, "a1a2");
    let mut below = leaf;
    for i in 0..len {
        let black = i % 2 == 0;
        let p = f.named(&format!("p{i}"), black);
        f.closed(p, Status::WhiteWin, Closure::Minimax, Proof::Engine, Some(i as u16 + 2), None, "");
        f.set(p, |c| c.set_flag(F_EXPANDED, true));
        f.edge(p, "a1a2", below);
        below = p;
    }
    (f, leaf)
}

fn fan(n: usize) -> (Fixture, PosId) {
    let mut f = Fixture::new();
    let leaf = f.named("leaf", false);
    f.closed(leaf, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(1), None, "");
    let spare = f.named("spare", false);
    f.closed(spare, Status::WhiteWin, Closure::MatePv, Proof::AndOr, Some(1), None, "");
    for i in 0..n {
        let p = f.named(&format!("p{i}"), false);
        f.closed(p, Status::WhiteWin, Closure::Minimax, Proof::AndOr, Some(2), None, "a1a2");
        f.set(p, |c| c.set_flag(F_EXPANDED, true));
        f.edge(p, "a1a2", leaf);
        f.edge(p, "b1b2", spare);
    }
    (f, leaf)
}

fn main() {
    for len in [10usize, 100, 1_000, 10_000] {
        let (mut f, seed) = chain(len);
        let (n, s) = run(&mut f, seed);
        println!("chain {len:>6}: {n} revoked in {:.2} ms ({:.2} us per revoked row)", s * 1e3, s * 1e6 / n as f64);
    }
    for n in [10usize, 100, 1_000, 10_000] {
        let (mut f, seed) = fan(n);
        let (r, s) = run(&mut f, seed);
        println!("fan   {n:>6}: {r} revoked, {n} parents kept, {:.2} ms ({:.2} us per parent)", s * 1e3, s * 1e6 / n as f64);
    }
}
