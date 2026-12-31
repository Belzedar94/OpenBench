//! `squeeze --tb PATHS --white N --black M --out FILE [--every K] [--threads T]`:
//! for each place of the pawns (one of a pair of mirror images), the places
//! of the kings where White wins, from the Syzygy tables (jean_heibig,
//! 31-Dec-2026: can a table be "White wins" plus the pawns that are exceptions,
//! plus the kings of the exceptions?).
//!
//! A record is 1048 bytes, little end first: White's pawns and Black's (a bit
//! a square), the legal positions with White and with Black to move, and a
//! bit a position as in `sure.rs`: Black to move << 12 | Black's king << 6 |
//! White's king.  `--every K` takes one place of the pawns in K.
use shakmaty::variant::Atomic;
use shakmaty::{CastlingMode, Color, FromSetup, Piece, PositionError, Role, Setup, Square};
use shakmaty_syzygy::Tablebase;
use std::io::Write;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

/// Every way to put `n` pawns on the 48 squares.
fn places(n: u32) -> Vec<u64> {
    fn go(from: u32, left: u32, had: u64, out: &mut Vec<u64>) {
        if left == 0 {
            return out.push(had);
        }
        (from..56).for_each(|s| go(s + 1, left - 1, had | 1 << s, out));
    }
    let mut out = Vec::new();
    go(8, n, 0, &mut out);
    out
}

fn mirror(b: u64) -> u64 {
    b.to_le_bytes().iter().rev().fold(0, |m, r| m << 8 | u64::from(r.reverse_bits()))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let arg = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
    let num = |k: &str, d: u64| arg(k).map_or(d, |v| v.parse().expect("a number"));
    // SAFETY: the tables are only read.
    let mut tb = unsafe { Tablebase::<Atomic>::with_mmap_filesystem() };
    for p in arg("--tb").expect("--tb PATHS").split(';') {
        tb.add_directory(p).expect("the tables");
    }
    let every = num("--every", 1);
    let black = places(num("--black", 0) as u32);
    let mut todo = Vec::new();
    for w in places(num("--white", 1) as u32) {
        for &b in black.iter().filter(|b| *b & w == 0) {
            let mixed = (w ^ b.rotate_left(29)).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32;
            if (w, b) <= (mirror(w), mirror(b)) && mixed.is_multiple_of(every) {
                todo.push((w, b));
            }
        }
    }
    let out = Mutex::new(std::io::BufWriter::new(std::fs::File::create(arg("--out").expect("--out FILE")).expect("the file")));
    let (next, unread, start) = (AtomicUsize::new(0), AtomicU64::new(0), std::time::Instant::now());
    std::thread::scope(|s| {
        for _ in 0..num("--threads", 2) {
            s.spawn(|| {
                while let Some(&(w, b)) = todo.get(next.fetch_add(1, Relaxed)) {
                    let (mut legal, mut won) = ([0u32; 2], [0u64; 128]);
                    let mut pawns = Setup::empty();
                    for at in Square::ALL {
                        for (set, color) in [(w, Color::White), (b, Color::Black)] {
                            if set >> u32::from(at) & 1 != 0 {
                                pawns.board.set_piece_at(at, Piece { color, role: Role::Pawn });
                            }
                        }
                    }
                    for i in 0..8192usize {
                        let (white, black) = (i & 63, i >> 6 & 63);
                        if white == black || (w | b) >> white & 1 != 0 || (w | b) >> black & 1 != 0 {
                            continue;
                        }
                        let mut p = pawns.clone();
                        p.turn = if i >> 12 == 0 { Color::White } else { Color::Black };
                        p.board.set_piece_at(Square::new(white as u32), Piece { color: Color::White, role: Role::King });
                        p.board.set_piece_at(Square::new(black as u32), Piece { color: Color::Black, role: Role::King });
                        let Ok(pos) = Atomic::from_setup(p, CastlingMode::Standard).or_else(PositionError::ignore_impossible_check) else {
                            continue;
                        };
                        legal[i >> 12] += 1;
                        match tb.probe_wdl_after_zeroing(&pos) {
                            Ok(v) if i32::from(v) == if i >> 12 == 0 { 2 } else { -2 } => won[i / 64] |= 1 << (i % 64),
                            Ok(_) => {}
                            Err(_) => _ = unread.fetch_add(1, Relaxed),
                        }
                    }
                    let mut rec = Vec::with_capacity(1048);
                    rec.extend(w.to_le_bytes());
                    rec.extend(b.to_le_bytes());
                    legal.iter().for_each(|n| rec.extend(n.to_le_bytes()));
                    won.iter().for_each(|m| rec.extend(m.to_le_bytes()));
                    out.lock().expect("no panic").write_all(&rec).expect("the file");
                }
            });
        }
    });
    out.into_inner().expect("no panic").flush().expect("the file");
    println!("{} places of the pawns, {} unread, {:.0} s", todo.len(), unread.into_inner(), start.elapsed().as_secs_f32());
}
