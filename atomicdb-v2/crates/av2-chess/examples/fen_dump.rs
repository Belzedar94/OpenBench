//! Old library against new on the same inputs: for every input the
//! structural gate (`pf::validate_fen`) or the public gate (`checked_fen`)
//! accepts, write what each entry point answers, one line per input, to a
//! file.  Two builds (before and after a change to the vendored library or
//! the shim) must write identical files.  The inputs are `fuzz_fen.rs`'s
//! mutations (same generator, copied), so they include every shape the
//! gates let through: missing counters, Shredder castling letters, phantom
//! en-passant squares, nine-digit counters.
//!
//! ```text
//! cargo run --release -p av2-chess --example fen_dump -- <seed> <count> <out-file>
//! ```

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

fn answers(fen: &str) -> String {
    let mut s = String::new();
    s.push_str(&format!("{fen:?}|get_fen {:?}", pf::get_fen(fen, &[])));
    s.push_str(&format!("|moves {:?}", pf::legal_moves(fen)));
    s.push_str(&format!("|children {:?}", pf::children(fen)));
    s.push_str(&format!("|imm {:?}", pf::is_immediate_game_end(fen).map(|(e, v)| (e, if e { v } else { 0 }))));
    let canon = chess::canonical_fen(fen);
    s.push_str(&format!("|canon {canon:?}|terminal {:?}", chess::terminal_status(&canon)));
    if let Ok(moves) = pf::legal_moves(fen) {
        if moves.is_empty() {
            s.push_str(&format!("|result {:?}", pf::game_result(fen)));
        }
        for m in moves.iter().take(4) {
            s.push_str(&format!("|{m} {:?} {:?}", pf::get_fen(fen, &[m.as_str()]), pf::san(fen, m)));
        }
    }
    s
}

fn main() {
    let mut args = std::env::args().skip(1);
    let seed: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(1);
    let count: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(10_000);
    let out = args.next().unwrap_or_else(|| "fen_dump.txt".into());
    let mut w = std::io::BufWriter::new(std::fs::File::create(&out).unwrap());
    let mut r = Rng::new(seed);
    let mut pool: Vec<String> = SEEDS.iter().map(|s| s.to_string()).collect();
    let (mut structural, mut public) = (0u64, 0u64);
    for _ in 0..count {
        let base = pick(&mut r, &pool).clone();
        let fen = if r.chance(0.05) { base.clone() } else { mutate(&mut r, &base) };
        if pf::validate_fen(&fen) == 1 {
            structural += 1;
            writeln!(w, "S {}", answers(&fen)).unwrap();
            if pool.len() < 2000 && r.chance(0.1) {
                pool.push(fen.clone());
            }
        }
        if let Ok(clean) = chess::checked_fen(&fen) {
            public += 1;
            writeln!(w, "P {}", answers(&clean)).unwrap();
        }
    }
    w.flush().unwrap();
    println!("seed {seed}: {count} inputs, {structural} through the structural gate, {public} through the public gate");
}
