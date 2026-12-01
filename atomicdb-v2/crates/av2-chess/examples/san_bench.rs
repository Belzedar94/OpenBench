//! SAN with check marks: agreement and speed on a corpus of
//! `fen \t uci \t san [\t source]` lines (SAN as python-chess writes it).
//!
//!     cargo run --release -p av2-chess --example san_bench [corpus.tsv]
//!
//! Without an argument it reads `tests/atomic_san.tsv`.  The PR that added
//! `san_plus` ran it on 2.16M moves (AtomicDB tree positions and random
//! playouts, every legal move of each position).
use std::time::Instant;

fn main() {
    let path = std::env::args().nth(1).unwrap_or_else(|| concat!(env!("CARGO_MANIFEST_DIR"), "/tests/atomic_san.tsv").to_string());
    let text = std::fs::read_to_string(&path).expect("corpus");
    let rows: Vec<(&str, &str, &str)> = text
        .lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
        .map(|l| {
            let mut f = l.split('\t');
            (f.next().unwrap(), f.next().unwrap(), f.next().unwrap())
        })
        .collect();
    av2_chess::pf::init();

    let t = Instant::now();
    let bad = rows.iter().filter(|(f, u, s)| av2_chess::san_plus(f, u).ok().as_deref() != Some(*s)).count();
    let ns = t.elapsed().as_nanos() as f64 / rows.len() as f64;
    println!("san_plus: {} moves, {bad} disagree, {ns:.0} ns/move", rows.len());

    let t = Instant::now();
    for (f, u, _) in &rows {
        std::hint::black_box(av2_chess::san(f, u).ok());
    }
    let ns = t.elapsed().as_nanos() as f64 / rows.len() as f64;
    println!("san (pyffish, no marks): {ns:.0} ns/move");

    // Whole positions, as an explorer page names them: one call per position.
    let mut groups: Vec<(&str, Vec<&str>, Vec<&str>)> = Vec::new();
    for (f, u, s) in &rows {
        match groups.last_mut() {
            Some((g, us, ss)) if g == f => {
                us.push(u);
                ss.push(s);
            }
            _ => groups.push((f, vec![u], vec![s])),
        }
    }
    let t = Instant::now();
    let mut bad = 0;
    for (f, us, ss) in &groups {
        let marks = av2_chess::check_suffixes(f, us).unwrap();
        for (m, s) in marks.iter().zip(ss) {
            bad += usize::from(m.is_none_or(|m| !s.ends_with(m) || (m.is_empty() && s.ends_with(['+', '#']))));
        }
    }
    let el = t.elapsed().as_nanos() as f64;
    println!(
        "check_suffixes: {} positions, {bad} disagree, {:.1} us/position, {:.0} ns/move",
        groups.len(),
        el / groups.len() as f64 / 1000.0,
        el / rows.len() as f64
    );
}
