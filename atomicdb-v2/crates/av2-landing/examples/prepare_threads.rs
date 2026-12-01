//! Where the preparers' time goes when many run at once (`docs/landing.md`
//! section 7: 0.5 ms per landing with one client, 52 ms with 64).
//!
//! ```text
//! cargo run --release -p av2-landing --example prepare_threads -- [--secs 5] [--threads 1,2,4,8,16] [--search]
//! ```
//!
//! Each thread prepares landings of real positions (`prepare_from`: FEN
//! check, normalisation, the expansion's movegen) for `--secs`, with no
//! writer and no shared state but the allocator and the chess library; with
//! `--search` it also makes up the search first, as `av2-server --rules
//! landing`'s clients do.  Per thread count it prints the throughput, the wall
//! time per landing and the CPU time per landing (the thread's own user +
//! kernel time, Windows `GetThreadTimes` / Linux `CLOCK_THREAD_CPUTIME_ID`):
//! wall growing while CPU stays flat = the threads wait for a core
//! (oversubscription); CPU growing too = contention (locks, the heap, cache
//! lines).  Built with `--features mimalloc` the same run uses mimalloc.

#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use av2_landing::prepare::{PrepareCtx, ProofBudget, Snapshot, prepare_from};
use av2_landing::{Search, TaskContext};
use av2_model::{PosId, Rng};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[cfg(windows)]
fn thread_cpu() -> Duration {
    unsafe extern "system" {
        fn GetCurrentThread() -> isize;
        fn GetThreadTimes(h: isize, c: *mut u64, e: *mut u64, k: *mut u64, u: *mut u64) -> i32;
    }
    let (mut c, mut e, mut k, mut u) = (0u64, 0u64, 0u64, 0u64);
    // SAFETY: the pseudo-handle of the current thread and four FILETIMEs.
    unsafe { GetThreadTimes(GetCurrentThread(), &mut c, &mut e, &mut k, &mut u) };
    Duration::from_nanos((k + u) * 100)
}

#[cfg(unix)]
fn thread_cpu() -> Duration {
    #[repr(C)]
    struct Ts {
        s: i64,
        ns: i64,
    }
    unsafe extern "C" {
        fn clock_gettime(id: i32, ts: *mut Ts) -> i32;
    }
    let mut t = Ts { s: 0, ns: 0 };
    // SAFETY: CLOCK_THREAD_CPUTIME_ID = 3 on Linux.
    unsafe { clock_gettime(3, &mut t) };
    Duration::new(t.s as u64, t.ns as u32)
}

fn arg(name: &str) -> Option<String> {
    let v: Vec<String> = std::env::args().collect();
    v.iter().position(|a| a == name).and_then(|i| v.get(i + 1).cloned())
}

/// Positions a few random moves deep from the start.
fn positions(n: usize, rng: &mut Rng) -> Vec<String> {
    let mut out = Vec::new();
    while out.len() < n {
        let mut fen = av2_chess::start_fen();
        for _ in 0..(2 + rng.below(18)) {
            let Ok(moves) = av2_chess::legal_moves(&fen) else { break };
            if moves.is_empty() {
                break;
            }
            fen = av2_chess::apply_move(&fen, &moves[rng.below(moves.len() as u64) as usize]).unwrap();
        }
        if av2_chess::legal_moves(&fen).is_ok_and(|m| !m.is_empty()) {
            out.push(av2_chess::canonical_fen(&fen));
        }
    }
    out
}

/// The made-up search of `av2-server --rules landing` (5 lines, PVs up to 12 plies).
fn fake_search(fen: &str, rng: &mut Rng) -> Vec<serde_json::Value> {
    let Ok(moves) = av2_chess::legal_moves(fen) else { return Vec::new() };
    let mut picked: Vec<String> = Vec::new();
    while picked.len() < moves.len().min(5) {
        let m = &moves[rng.below(moves.len() as u64) as usize];
        if !picked.contains(m) {
            picked.push(m.clone());
        }
    }
    picked
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let mut pv = vec![m.clone()];
            let mut cur = av2_chess::apply_move(fen, m).unwrap_or_default();
            for _ in 0..rng.below(12) {
                let Ok(next) = av2_chess::legal_moves(&cur) else { break };
                if next.is_empty() {
                    break;
                }
                let n = next[rng.below(next.len() as u64) as usize].clone();
                cur = av2_chess::apply_move(&cur, &n).unwrap_or_default();
                pv.push(n);
            }
            serde_json::json!({"move": m, "eval_cp": 30 - 10 * i as i64, "mate": null, "pv": pv})
        })
        .collect()
}

fn main() {
    let secs: f64 = arg("--secs").and_then(|v| v.parse().ok()).unwrap_or(5.0);
    let threads: Vec<usize> =
        arg("--threads").unwrap_or_else(|| "1,2,4,8,12,16".into()).split(',').filter_map(|s| s.trim().parse().ok()).collect();
    let with_search = std::env::args().any(|a| a == "--search");
    // `--kernel chess`: only the chess library (legal moves + one move
    // applied per child, what the expansion's movegen calls); `--kernel keys`:
    // only Rust (the child keys' sha256 and a JSON round trip).  Separates the
    // C++ library from the rest of the preparer.
    let kernel = arg("--kernel");
    let pool = Arc::new(positions(512, &mut Rng::new(7)));
    let alloc = if cfg!(feature = "mimalloc") { "mimalloc" } else { "system" };
    println!("allocator {alloc}, search made up per landing: {with_search}, kernel {kernel:?}, {secs} s per point");
    println!("threads  landings/s  wall/landing  cpu/landing  cpu/wall");
    for &n in &threads {
        let stop = Arc::new(AtomicBool::new(false));
        let mut hs = Vec::new();
        for t in 0..n {
            let (stop, pool, kernel) = (stop.clone(), pool.clone(), kernel.clone());
            hs.push(std::thread::spawn(move || {
                let mut rng = Rng::new(1000 + t as u64);
                let (c0, w0) = (thread_cpu(), Instant::now());
                let mut done = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let fen = &pool[rng.below(pool.len() as u64) as usize];
                    match kernel.as_deref() {
                        Some("chess") => {
                            for m in av2_chess::legal_moves(fen).unwrap_or_default() {
                                std::hint::black_box(av2_chess::apply_move(fen, &m).ok());
                            }
                            done += 1;
                            continue;
                        }
                        Some("keys") => {
                            for i in 0..20u32 {
                                let k = av2_model::Key::of_canonical_fen(&format!("{fen} {i}"));
                                let v = serde_json::json!({"key": k.to_hex(), "i": i});
                                std::hint::black_box(serde_json::to_vec(&v).ok());
                            }
                            done += 1;
                            continue;
                        }
                        _ => {}
                    }
                    let lines = if with_search {
                        fake_search(fen, &mut rng)
                    } else {
                        vec![serde_json::json!({"move": "a2a3", "eval_cp": 10, "mate": null, "pv": ["a2a3"]})]
                    };
                    let search = Search { lines, nodes: 1_000_000, ..Search::default() };
                    let snap =
                        Snapshot { pos: PosId(0), fen: fen.clone(), open: true, expanded: false, unmeasured: false, measured: false };
                    let ctx = PrepareCtx {
                        tables: None,
                        trusted: false,
                        submitter_trusted_beyond_tables: false,
                        budget: ProofBudget::Default,
                        recorded_tb: None,
                        now: 0,
                    };
                    let p = prepare_from(&snap, &search, &TaskContext::default(), &ctx).unwrap();
                    std::hint::black_box(p);
                    done += 1;
                }
                (done, w0.elapsed(), thread_cpu() - c0)
            }));
        }
        std::thread::sleep(Duration::from_secs_f64(secs));
        stop.store(true, Ordering::Relaxed);
        let (mut total, mut wall, mut cpu) = (0u64, Duration::ZERO, Duration::ZERO);
        for h in hs {
            let (d, w, c) = h.join().unwrap();
            total += d;
            wall += w;
            cpu += c;
        }
        let per = |d: Duration| d.as_secs_f64() * 1e3 / total.max(1) as f64;
        println!(
            "{n:>7}  {:>10.0}  {:>9.3} ms  {:>8.3} ms  {:>8.2}",
            total as f64 / secs,
            per(wall),
            per(cpu),
            cpu.as_secs_f64() / wall.as_secs_f64()
        );
    }
}
