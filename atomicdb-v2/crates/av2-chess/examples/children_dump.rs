//! One line per FEN of a file: the number of its children and a hash of all of
//! them (move and FEN after it, in order), for comparing two builds of the
//! library on real positions, and how long that took.
//!
//! ```text
//! cargo run --release -p av2-chess --example children_dump -- fens.txt out.txt
//! ```

use std::io::{BufRead, BufReader, Write};

fn main() {
    let mut args = std::env::args().skip(1);
    let (file, out) = (args.next().expect("fens.txt"), args.next().expect("out.txt"));
    let fens: Vec<String> = BufReader::new(std::fs::File::open(&file).unwrap()).lines().map(Result::unwrap).collect();
    let mut w = std::io::BufWriter::new(std::fs::File::create(&out).unwrap());
    let (t, mut kids) = (std::time::Instant::now(), 0);
    for fen in &fens {
        // FNV-1a over every move and position.
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        let n = av2_chess::pf::children_with(fen, |uci, after| {
            for b in uci.bytes().chain([b' ']).chain(after.bytes()).chain([b'\n']) {
                h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
            }
        })
        .unwrap();
        kids += n;
        assert_eq!(av2_chess::pf::has_legal_move(fen).unwrap(), n > 0, "{fen}");
        writeln!(w, "{n} {h:016x}").unwrap();
    }
    w.flush().unwrap();
    let s = t.elapsed().as_secs_f64();
    println!("{} positions, {kids} children, {s:.1} s, {:.2} us a child", fens.len(), s * 1e6 / kids.max(1) as f64);
}
