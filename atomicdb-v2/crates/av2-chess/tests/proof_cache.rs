//! A remembered proof is the proof (`mate::ProofCache`): for every budget,
//! the cached answer, the positions entered and the steps charged equal those
//! of `prove_forced_mate`.
//!
//! The corpus is a sample of v1's proof differential corpus
//! (`tools/golden_mate.py` output on production's stored witness lines,
//! `docs/stage-a.md` section 4): the verdict and run v1 computed are checked
//! too.  `AV2_PROOF_CORPUS=prod_mate.jsonl cargo test -p av2-chess --release
//! --test proof_cache -- --ignored` runs the whole corpus under the landing
//! budget.

use av2_chess::mate::{Proof, ProofCache, Steps, prove_forced_mate};
use serde_json::Value;

struct Line {
    fen: String,
    white: bool,
    plies: u32,
    budget: u64,
    hint: Vec<String>,
    v1: (String, Option<u32>),
}

impl Line {
    fn hint(&self) -> Vec<&str> {
        self.hint.iter().map(String::as_str).collect()
    }
}

fn parse(text: &str) -> Vec<Line> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let r: Value = serde_json::from_str(l).unwrap();
            let line: Vec<String> = r["line"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect();
            Line {
                fen: r["fen"].as_str().unwrap().to_string(),
                white: r["white"].as_bool().unwrap(),
                plies: r["plies"].as_u64().unwrap() as u32,
                budget: r["budget"].as_u64().unwrap(),
                hint: if r["variant"] == "nohint" { Vec::new() } else { line },
                v1: (r["verdict"].as_str().unwrap().to_string(), r["run"].as_u64().map(|x| x as u32)),
            }
        })
        .collect()
}

fn sample() -> Vec<Line> {
    parse(include_str!("data/prod_mate_sample.jsonl"))
}

fn plain(l: &Line, steps: Steps) -> (Proof, Steps) {
    let mut s = steps;
    let p = prove_forced_mate(&l.fen, l.white, l.plies, l.budget, &l.hint(), true, &mut s).unwrap();
    (p, s)
}

fn cached(c: &ProofCache, l: &Line, steps: Steps) -> (Proof, Steps) {
    let mut s = steps;
    let p = c.prove(&l.fen, l.white, l.plies, l.budget, &l.hint(), true, &mut s).unwrap();
    (p, s)
}

/// The step budgets worth asking for a proof that enters `v` positions when
/// unbounded: around the edge, far below, and plenty.
fn budgets(v: u64) -> Vec<Steps> {
    let mut b: Vec<u64> = vec![0, 1, v.saturating_sub(1), v, v + 1, v / 2, 3 * v, 1_000_000];
    b.sort_unstable();
    b.dedup();
    let mut out: Vec<Steps> = b.into_iter().map(Steps::new).collect();
    out.push(Steps::unlimited());
    // A budget partly spent before the proof (a landing's earlier checks).
    let mut spent = Steps::new(v + 7);
    spent.spend_n(7);
    out.push(spent);
    out
}

#[test]
fn the_sample_matches_v1() {
    for l in sample() {
        let (p, _) = plain(&l, Steps::unlimited());
        assert_eq!((p.verdict.v1().to_string(), p.worst_run), l.v1, "{}", l.fen);
    }
}

#[test]
fn a_cached_proof_equals_a_new_one_under_every_budget() {
    let lines = sample();
    // One warm cache asked everything in an order that mixes small and large
    // budgets (so both kinds of stored facts answer), one with a ceiling (it
    // searches past the caller's limit), and one that keeps nothing.
    let warm = ProofCache::new(64 << 20, 0);
    let ceiling = ProofCache::new(64 << 20, 1_000_000);
    let none = ProofCache::new(0, 0);
    let mut asked = 0;
    for l in &lines {
        let (full, _) = plain(l, Steps::unlimited());
        let mut bs = budgets(full.visited);
        bs.reverse();
        for b in bs.iter().chain(budgets(full.visited).iter()) {
            let want = plain(l, *b);
            for (name, c) in [("warm", &warm), ("ceiling", &ceiling), ("none", &none)] {
                assert_eq!(cached(c, l, *b), want, "{name} cache, {} budget {b:?}", l.fen);
            }
            asked += 1;
        }
    }
    let st = warm.stats();
    assert!(st.hits > 0 && st.misses > 0, "{st:?}");
    assert_eq!(st.proofs, asked);
    assert_eq!(none.stats().hits, 0);
}

#[test]
fn a_search_past_the_callers_limit_answers_the_caller_and_the_next() {
    let lines = sample();
    let l =
        lines.iter().find(|l| l.v1.0 == "PROVEN" && plain(l, Steps::unlimited()).0.visited >= 10).expect("a proof of 10 positions or more");
    let v = plain(l, Steps::unlimited()).0.visited;
    let c = ProofCache::new(1 << 20, 1_000_000);
    // Asked with half the steps it needs: INCONCLUSIVE, half charged, as a new
    // proof; the cache searched on to the end.
    assert_eq!(cached(&c, l, Steps::new(v / 2)), plain(l, Steps::new(v / 2)));
    let st = c.stats();
    assert_eq!((st.misses, st.searched, st.extended), (1, v, v - v / 2), "{st:?}");
    // Asked with enough: PROVEN, from the stored outcome.
    assert_eq!(cached(&c, l, Steps::new(v)), plain(l, Steps::new(v)));
    assert_eq!(c.stats().hits, 1);
}

#[test]
fn outcomes_survive_a_save_and_load() {
    let lines = sample();
    let c = ProofCache::new(64 << 20, 0);
    for l in &lines {
        cached(&c, l, Steps::new(3_000));
    }
    let mut buf = Vec::new();
    let saved = c.save(&mut buf).unwrap();
    assert_eq!(saved, lines.len());
    let d = ProofCache::new(64 << 20, 0);
    assert_eq!(d.load(&mut buf.as_slice()).unwrap(), Some(saved));
    for l in &lines {
        for b in [Steps::new(3_000), Steps::new(10), Steps::new(1_000_000)] {
            assert_eq!(cached(&d, l, b), plain(l, b), "{}", l.fen);
        }
    }
    assert!(d.stats().hits >= lines.len() as u64);
    // Another format or library build: nothing is loaded.
    let mut bad = buf.clone();
    bad[8] ^= 1;
    assert_eq!(ProofCache::new(1 << 20, 0).load(&mut bad.as_slice()).unwrap(), None);
    // A truncated file is an error, not a silent partial load.
    let cut = &buf[..buf.len() - 3];
    assert!(ProofCache::new(1 << 20, 0).load(&mut &cut[..]).is_err());
}

#[test]
fn a_tiny_cache_still_answers_exactly() {
    // Room for a handful of outcomes: generations flip all the time.
    let lines = sample();
    let c = ProofCache::new(4 << 10, 0);
    for round in 0..2 {
        for l in &lines {
            let b = Steps::new(if round == 0 { 2_000 } else { 500 });
            assert_eq!(cached(&c, l, b), plain(l, b), "{}", l.fen);
        }
    }
}

#[test]
fn threads_sharing_a_cache_get_the_single_threaded_answers() {
    let lines = sample();
    let want: Vec<Vec<(Proof, Steps)>> =
        lines.iter().map(|l| [Steps::new(50), Steps::new(800), Steps::new(20_000)].map(|b| plain(l, b)).to_vec()).collect();
    let c = ProofCache::new(1 << 20, 5_000);
    std::thread::scope(|s| {
        for t in 0..4 {
            let (lines, want, c) = (&lines, &want, &c);
            s.spawn(move || {
                for round in 0..2 {
                    for i in 0..lines.len() {
                        let j = (i * 7 + t * 31 + round * 13) % lines.len();
                        for (k, b) in [Steps::new(50), Steps::new(800), Steps::new(20_000)].into_iter().enumerate() {
                            assert_eq!(cached(c, &lines[j], b), want[j][k], "thread {t}, {}", lines[j].fen);
                        }
                    }
                }
            });
        }
    });
}

/// The whole corpus under the landing budget (140,000 steps), cold and
/// warm: `AV2_PROOF_CORPUS=path/to/prod_mate.jsonl`.
#[test]
#[ignore]
fn the_whole_corpus_under_the_landing_budget() {
    let Ok(path) = std::env::var("AV2_PROOF_CORPUS") else { return };
    let lines = parse(&std::fs::read_to_string(path).unwrap());
    let c = ProofCache::new(256 << 20, 140_000);
    let (mut same, mut v1_same) = (0, 0);
    for pass in 0..2 {
        for l in &lines {
            for b in [Steps::new(140_000), Steps::new(56_000), Steps::new(140_000 - 37)] {
                let want = plain(l, b);
                assert_eq!(cached(&c, l, b), want, "pass {pass}, {} budget {b:?}", l.fen);
                same += 1;
            }
            if pass == 0 {
                let (p, _) = plain(l, Steps::unlimited());
                v1_same += usize::from((p.verdict.v1().to_string(), p.worst_run) == l.v1);
            }
        }
    }
    eprintln!("{same} answers equal; {v1_same} of {} unlimited proofs equal to v1's; {:?}", lines.len(), c.stats());
    assert_eq!(v1_same, lines.len());
}
