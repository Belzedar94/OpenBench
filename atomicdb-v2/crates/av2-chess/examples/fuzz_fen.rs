//! Random-FEN fuzzer for the library boundary (MoKy's review, 29-Nov): a FEN
//! from the API must never crash the process.  The contract is
//! `av2_chess::checked_fen` first, then any entry point; this drives both
//! with mutated real FENs and garbage.
//!
//! ```text
//! cargo run --release -p av2-chess --example fuzz_fen -- <seed> <count> <last-input-file> [--v1]
//! ```
//!
//! Before each input the FEN is written to `<last-input-file>`, so a crash
//! (which kills the process: C++ faults are not catchable) leaves the
//! culprit on disk.  Exit 0 with a summary when every input passed.

use av2_chess::{self as chess, pf};
use av2_model::Rng;
use std::io::Write;

const SEEDS: &[&str] = &[
    "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1",
    "rnbqkbnr/ppp1p1pp/8/3pPp2/8/8/PPPP1PPP/RNBQKBNR w KQkq f6 0 1",
    "r3k2r/pppq1ppp/2n1bn2/3pp3/3PP3/2N1BN2/PPPQ1PPP/R3K2R w KQkq - 0 1",
    "q1rkrbbn/ppppp1pp/2n2p2/8/8/2P2P2/PP1PP1PP/QNRKRBBN w KQkq - 0 1",
    "1Q4r1/r3k2p/p1P1p3/3p1pP1/P3b3/3B4/7P/1RK5 w Q - 0 1",
    "8/8/8/8/3p4/3k4/4P3/6K1 w - - 0 1",
    "k7/1R6/8/8/8/6K1/8/8 b - - 0 1",
    "8/8/8/8/8/8/8/K7 b - - 0 1",
    "7k/6p1/8/8/8/8/8/Q3K3 w - - 0 1",
    "4k3/8/8/8/8/8/PPP5/KQ6 w - - 0 1",
];

const ALPHABET: &[u8] = b"pnbrqkPNBRQKcCaAeEhH12345678909/ -wbKQkqabcdefgh+*~[]#";

fn pick<'a, T>(r: &mut Rng, v: &'a [T]) -> &'a T {
    &v[r.below(v.len() as u64) as usize]
}

fn mutate(r: &mut Rng, s: &str) -> String {
    let mut b: Vec<u8> = s.as_bytes().to_vec();
    let edits = 1 + r.below(4);
    for _ in 0..edits {
        let n = b.len().max(1);
        match r.below(12) {
            0 if !b.is_empty() => {
                let i = r.below(n as u64) as usize % b.len();
                b[i] = *pick(r, ALPHABET);
            }
            1 if !b.is_empty() => {
                let i = r.below(n as u64) as usize % b.len();
                b.remove(i);
            }
            2 => {
                let i = r.below(n as u64 + 1) as usize % (b.len() + 1);
                b.insert(i, *pick(r, ALPHABET));
            }
            3 => {
                // Replace a whole field.
                let mut parts: Vec<String> = String::from_utf8_lossy(&b).split(' ').map(str::to_string).collect();
                let i = r.below(parts.len().max(1) as u64) as usize % parts.len().max(1);
                let repl = [
                    "-",
                    "",
                    "KQkqKQkq",
                    "ABCDEFGHabcdefgh",
                    "HAha",
                    "Kk",
                    "q",
                    "e9",
                    "z0",
                    "a3",
                    "h6",
                    "e3e6",
                    "99999999999999999999",
                    "-1",
                    "18446744073709551616",
                    "w",
                    "b",
                    "x",
                    "8/8/8/8/8/8/8/8",
                    "kkkkkkkk/KKKKKKKK/8/8/8/8/8/8",
                    "pppppppp/8/8/8/8/8/8/PPPPPPPP",
                    "9/8/8/8/8/8/8/8",
                    "17/8/8/8/8/8/8/8",
                    "8/8/8/8/8/8/8/8/8/8/8",
                    "//////////",
                    "K7/8/8/8/8/8/8/7k/",
                    "4k3/8/8/8/8/8/8/R3K2R",
                    "r3k2r/8/8/8/8/8/8/4K3",
                ];
                let v = pick(r, &repl).to_string();
                if parts.is_empty() {
                    parts.push(v);
                } else {
                    parts[i] = v;
                }
                b = parts.join(" ").into_bytes();
            }
            4 => {
                // Oversized field.
                let rep = 1 + r.below(2000) as usize;
                b.extend(std::iter::repeat_n(*pick(r, ALPHABET), rep));
            }
            5 => {
                // Duplicate a field or the whole FEN.
                let s2 = String::from_utf8_lossy(&b).to_string();
                b = format!("{s2} {s2}").into_bytes();
            }
            6 => {
                // Drop trailing fields.
                let s2 = String::from_utf8_lossy(&b).to_string();
                let parts: Vec<&str> = s2.split(' ').collect();
                let keep = r.below(parts.len() as u64 + 1) as usize;
                b = parts[..keep].join(" ").into_bytes();
            }
            7 => {
                // Swap two characters.
                if b.len() >= 2 {
                    let i = r.below(b.len() as u64) as usize;
                    let j = r.below(b.len() as u64) as usize;
                    b.swap(i, j);
                }
            }
            8 => b = b.iter().map(|c| if c.is_ascii_alphabetic() && r.chance(0.2) { c ^ 0x20 } else { *c }).collect(),
            9 => {
                // Odd whitespace.
                let ws = [b'\t', b'\n', b'\r', b' ', 0x0b, 0x0c];
                let i = r.below(b.len() as u64 + 1) as usize % (b.len() + 1);
                b.insert(i, *pick(r, &ws));
            }
            10 => {
                // A random byte (incl. non-ASCII and NUL).
                let i = r.below(b.len() as u64 + 1) as usize % (b.len() + 1);
                b.insert(i, r.below(256) as u8);
            }
            _ => {
                // Random garbage of some length.
                let n = r.below(120) as usize;
                b = (0..n).map(|_| *pick(r, ALPHABET)).collect();
            }
        }
    }
    String::from_utf8_lossy(&b).into_owned()
}

fn exercise(fen: &str) -> u64 {
    let mut calls = 0;
    let canon = chess::canonical_fen(fen);
    let _ = chess::key_of(fen);
    let _ = pf::get_fen(fen, &[]);
    let _ = chess::terminal_status(&canon);
    let _ = pf::is_immediate_game_end(&canon);
    let _ = pf::game_result(&canon);
    if let Ok(moves) = chess::legal_moves(&canon) {
        let _ = pf::children(&canon);
        let _ = chess::expansion(&canon);
        for m in moves.iter().take(8) {
            let _ = chess::apply_move(&canon, m);
            let _ = chess::is_zeroing(&canon, m);
            let _ = pf::san(&canon, m);
            calls += 3;
        }
        if let Some(m) = moves.first() {
            let mut steps = chess::mate::Steps::new(200);
            let _ = chess::mate::verify_mate_pv(&canon, &[m.as_str()], true, &mut steps);
            let _ = chess::mate::prove_forced_mate(&canon, true, 2, 200, &[], true, &mut chess::mate::Steps::new(200));
        }
    }
    calls + 10
}

fn main() {
    let mut args = std::env::args().skip(1);
    if std::env::args().nth(1).as_deref() == Some("one") {
        // `fuzz_fen one <fen> [--v1]`: one input, in its own process.
        let fen: String = std::env::args().nth(2).unwrap_or_default();
        let v1 = std::env::args().nth(3).as_deref() == Some("--v1");
        if std::env::args().nth(3).as_deref() == Some("--validate") {
            // Fairy-Stockfish's validator (behind the pre-check), many times.
            let mut v = 0;
            for _ in 0..2000 {
                v = if chess::public::structurally_safe(&fen) { pf::validate_fen_unchecked(&fen) } else { pf::FEN_UNSAFE };
            }
            println!("validate_fen = {v}, no crash");
            return;
        }
        let gate = if v1 { chess::public::checked_fen_v1_only(&fen) } else { chess::checked_fen(&fen) };
        match gate {
            Ok(clean) => println!("accepted {clean:?}: {} calls, no crash", exercise(&clean)),
            Err(e) => println!("refused ({}): {e}", e.reason),
        }
        return;
    }
    let seed: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(1);
    let count: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(10_000);
    let last = args.next().unwrap_or_else(|| "fuzz_last_input.txt".into());
    // --v1: v1's gate only (without the final structural check).
    let modes: Vec<String> = args.collect();
    let v1_only = modes.iter().any(|m| m == "--v1");
    // --validate: also call Fairy-Stockfish's own validator on every input that
    // passes the structural check (it still corrupts memory: why
    // pf::validate_fen no longer calls it).
    let validate = modes.iter().any(|m| m == "--validate");
    // --raw-validate: only Fairy-Stockfish's validator, without the pre-check
    // (the evidence that it is unsafe on arbitrary input).
    let raw_validate = modes.iter().any(|m| m == "--raw-validate");
    let structural = modes.iter().any(|m| m == "--structural");
    let mut r = Rng::new(seed);
    let (mut checked_ok, mut rejected, mut calls) = (0u64, 0u64, 0u64);
    let mut pool: Vec<String> = SEEDS.iter().map(|s| s.to_string()).collect();
    for i in 0..count {
        let base = pick(&mut r, &pool).clone();
        let fen = if r.chance(0.05) { base.clone() } else { mutate(&mut r, &base) };
        {
            let mut f = std::fs::File::create(&last).unwrap();
            f.write_all(fen.as_bytes()).unwrap();
            f.flush().unwrap();
        }
        if raw_validate {
            let _ = pf::validate_fen_unchecked(&fen);
            continue;
        }
        if validate && chess::public::structurally_safe(&fen) {
            let _ = pf::validate_fen_unchecked(&fen);
        }
        // --structural: the pf::validate_fen gate (structure only, no king
        // count), then every entry point.
        let gate = if structural {
            if pf::validate_fen(&fen) == 1 {
                Ok(fen.clone())
            } else {
                Err(chess::PublicFenError { reason: "unsafe", detail: String::new() })
            }
        } else if v1_only {
            chess::public::checked_fen_v1_only(&fen)
        } else {
            chess::checked_fen(&fen)
        };
        match gate {
            Ok(clean) => {
                checked_ok += 1;
                calls += exercise(&clean);
                // Keep some accepted mutants as new bases.
                if pool.len() < 2000 && r.chance(0.1) {
                    pool.push(clean);
                }
            }
            Err(_) => rejected += 1,
        }
        if i % 50_000 == 0 && i > 0 {
            eprintln!("{i} inputs, {checked_ok} accepted, {rejected} rejected");
        }
    }
    println!("seed {seed}: {count} inputs, {checked_ok} accepted and exercised ({calls} calls), {rejected} rejected, no crash");
}
