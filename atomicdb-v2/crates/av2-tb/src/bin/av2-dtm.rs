//! `av2-dtm --out DIR --tb PATHS [--threads N] [--every N] [--men 4]`: make
//! the mate lengths of the endings of 3 and 4 men, check them, and write the
//! ones without a fault.

use av2_tb::dtm::{Dtm, classes, name};
use av2_tb::{Access, Tablebases};
use std::time::Instant;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let arg = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
    let num = |k: &str, d: usize| arg(k).map_or(d, |v| v.parse().expect("a number"));
    let out = std::path::PathBuf::from(arg("--out").expect("--out DIR"));
    let tb = Tablebases::open_list_with(&arg("--tb").unwrap_or_default(), Access::Mmap);
    let (threads, every) = (num("--threads", 4), num("--every", 64));
    std::fs::create_dir_all(&out).expect("the directory");
    let (mut d, mut wrong) = (Dtm::default(), 0);
    for c in (3..=num("--men", 4)).flat_map(classes) {
        let t = Instant::now();
        d.make(&c, threads);
        let made = t.elapsed().as_secs_f32();
        let r = d.check(&c, &tb, every, threads);
        println!("{} made {made:.1} s, checked {:.1} s: {r:?}", name(&c), t.elapsed().as_secs_f32() - made);
        wrong += r.wrong;
        if r.wrong == 0 {
            let part = out.join(name(&c) + ".part");
            std::fs::write(&part, d.table(&c).expect("made")).expect("the file");
            std::fs::rename(&part, out.join(name(&c) + ".dtm")).expect("the file");
        }
    }
    println!("wrong {wrong}");
    std::process::exit((wrong > 0).into());
}
