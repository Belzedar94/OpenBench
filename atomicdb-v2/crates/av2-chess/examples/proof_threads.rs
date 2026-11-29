//! How the mate proofs scale with threads in one process (the preparers'
//! hot path: `prepare_mate_proofs` -> `prove_forced_mate`).
//!
//! ```text
//! cargo run --release -p av2-chess --example proof_threads -- prod_mate.jsonl [--secs 5] [--threads 1,4,8,16] [--cap 20000]
//! ```
//!
//! Each thread proves witness lines of the corpus (`tools/golden_mate.py`
//! output: the hinted variant, `max_plies` and budget as stored) in a seeded
//! random order, each proof capped at `--cap` steps, for `--secs`.  Per
//! thread count: proof steps per second (all threads), and CPU time per step
//! (the thread's own user + kernel time).  Wall per step growing while CPU
//! per step stays flat = the threads wait for a core; CPU growing too =
//! contention (locks, shared cache lines, the heap).  Built with
//! `--features mimalloc` the same run uses mimalloc as the global allocator.

#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use av2_chess::mate::{Steps, prove_forced_mate};
use serde_json::Value;
use std::io::{BufRead, BufReader};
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

struct Line {
    fen: String,
    white: bool,
    plies: u32,
    budget: u64,
    hint: Vec<String>,
}

fn main() {
    let file = std::env::args().nth(1).expect("prod_mate.jsonl");
    let secs: f64 = arg("--secs").and_then(|v| v.parse().ok()).unwrap_or(5.0);
    let cap: u64 = arg("--cap").and_then(|v| v.parse().ok()).unwrap_or(20_000);
    let threads: Vec<usize> =
        arg("--threads").unwrap_or_else(|| "1,2,4,8,16".into()).split(',').filter_map(|s| s.trim().parse().ok()).collect();
    let mut lines = Vec::new();
    for l in BufReader::new(std::fs::File::open(&file).unwrap()).lines() {
        let r: Value = serde_json::from_str(&l.unwrap()).unwrap();
        if r["variant"] != "hint" {
            continue;
        }
        lines.push(Line {
            fen: r["fen"].as_str().unwrap().to_string(),
            white: r["white"].as_bool().unwrap(),
            plies: r["plies"].as_u64().unwrap() as u32,
            budget: r["budget"].as_u64().unwrap(),
            hint: r["line"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect(),
        });
    }
    av2_chess::pf::init();
    println!(
        "{} hinted lines, cap {cap} steps per proof, {secs} s per point, allocator {}",
        lines.len(),
        if cfg!(feature = "mimalloc") { "mimalloc" } else { "system" }
    );
    println!("threads    steps/s  scaling  wall/step  cpu/step  cpu/wall");
    let mut base = 0.0;
    for &n in &threads {
        let stop = AtomicBool::new(false);
        let (lines, stop) = (&lines, &stop);
        let (mut steps, mut wall, mut cpu) = (0u64, Duration::ZERO, Duration::ZERO);
        std::thread::scope(|s| {
            let hs: Vec<_> = (0..n)
                .map(|t| {
                    s.spawn(move || {
                        let mut rng = av2_model::Rng::new(77 + t as u64);
                        let (c0, w0) = (thread_cpu(), Instant::now());
                        let mut done = 0u64;
                        while !stop.load(Ordering::Relaxed) {
                            let l = &lines[rng.below(lines.len() as u64) as usize];
                            let hint: Vec<&str> = l.hint.iter().map(String::as_str).collect();
                            let mut st = Steps::new(cap);
                            let r = prove_forced_mate(&l.fen, l.white, l.plies, l.budget, &hint, true, &mut st);
                            std::hint::black_box(r.unwrap());
                            done += st.spent();
                        }
                        (done, w0.elapsed(), thread_cpu() - c0)
                    })
                })
                .collect();
            std::thread::sleep(Duration::from_secs_f64(secs));
            stop.store(true, Ordering::Relaxed);
            for h in hs {
                let (d, w, c) = h.join().unwrap();
                steps += d;
                wall += w;
                cpu += c;
            }
        });
        let rate = steps as f64 / (wall.as_secs_f64() / n as f64);
        if base == 0.0 {
            base = rate / n as f64;
        }
        let per = |d: Duration| d.as_secs_f64() * 1e6 / steps.max(1) as f64;
        println!(
            "{n:>7} {rate:>10.0} {:>7.2}x {:>8.2}us {:>7.2}us {:>9.2}",
            rate / base,
            per(wall),
            per(cpu),
            cpu.as_secs_f64() / wall.as_secs_f64()
        );
    }
}
