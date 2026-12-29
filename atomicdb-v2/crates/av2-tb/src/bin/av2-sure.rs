//! `av2-sure --ending KPPPvKBP --files agh/b --tb PATHS [--threads N]
//! [--depth N] [--positions FILE] [--left FILE] [--dir DIR [--only sure]
//! [--with KQPPvKBP:ag/b,...]]`: the positions
//! of an ending that White wins for sure, and those White cannot win; an
//! ending of up to 5 men is compared with Syzygy.
//!
//! `--positions`: lines `fen;who` (`who` W, D, B or ? for open) to look up;
//! `--left` gets the open ones that hang on an ending nobody has.  `--dir`
//! keeps the tables, one `sure` and one `could` file an ending, and reads the
//! endings after a promotion named in `--with` from there.  `--check N` only
//! compares the kept `sure` table with shakmaty's moves, in the positions of
//! the list and in N others.
//!
//! `av2-sure --shares DIR`: the `.share` files that the site's list of
//! endings reads.
//!
//! With 9 or 10 men (only pawns) the smaller endings a capture leads to are
//! made first, in `--dir`.  `--ask FILE`: how many positions of a list the
//! `sure` table wins, without the other table.
//!
//! `--trades FILE --tables DIR,DIR --out FILE [--plies 6] [--nodes N]`: the
//! positions of a list where White reaches a table's win in so many plies.
use av2_tb::sure::Sure;
use av2_tb::{Access, Tablebases};
use std::collections::BTreeMap;
use std::io::Write;
use std::time::Instant;
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let arg = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
    if let Some(dir) = arg("--shares") {
        println!("{} written", av2_tb::endings::Endings::write_shares(dir.as_ref()).expect("the tables"));
        return;
    }
    let num = |k: &str, d: usize| arg(k).map_or(d, |v| v.parse().expect("a number"));
    let tb = Tablebases::open_list_with(&arg("--tb").expect("--tb PATHS"), Access::Mmap);
    if let Some(list) = arg("--trades") {
        let folders = arg("--tables").expect("--tables DIR,DIR");
        let folders: Vec<&std::path::Path> = folders.split(',').map(std::path::Path::new).collect();
        let t = av2_tb::sure::trades::Trades::open(&folders, &tb).expect("the tables");
        let (most, nodes, start) = (num("--plies", 6) as u8, num("--nodes", 100_000) as u32, Instant::now());
        let list = std::fs::read_to_string(list).expect("the positions");
        let fens: Vec<&str> = list.lines().filter_map(|l| l.split(';').next()).collect();
        let next = std::sync::atomic::AtomicUsize::new(0);
        let found = std::sync::Mutex::new(vec![None; fens.len()]);
        std::thread::scope(|s| {
            for _ in 0..num("--threads", 4) {
                s.spawn(|| {
                    while let i @ 0.. = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed) {
                        let Some(fen) = fens.get(i) else { break };
                        let won = t.won(fen, most, nodes);
                        found.lock().expect("no panic")[i] = won;
                    }
                });
            }
        });
        let found = found.into_inner().expect("no panic");
        let mut f = std::io::BufWriter::new(std::fs::File::create(arg("--out").expect("--out FILE")).expect("the file"));
        let mut n = BTreeMap::<Option<u8>, usize>::new();
        for (fen, plies) in fens.iter().zip(&found) {
            *n.entry(*plies).or_default() += 1;
            if let Some(p) = plies {
                writeln!(f, "{fen};{p}").expect("the file");
            }
        }
        let won = found.iter().flatten().count();
        println!("{} tables, asked {} won {won} in {:.1} s, by plies {n:?}", t.len(), fens.len(), start.elapsed().as_secs_f32());
        return;
    }
    let (ending, files) = (arg("--ending").expect("--ending"), arg("--files").expect("--files"));
    let dir = arg("--dir").map(std::path::PathBuf::from);
    let with: Vec<String> = arg("--with").map_or(Vec::new(), |w| w.split(',').map(str::to_string).collect());
    let file = |name: &str, files: &str, unknown: bool| {
        let kind = if unknown { "could" } else { "sure" };
        dir.as_ref().map(|d| d.join(format!("{name}_{}.{kind}", files.replace('/', "-"))))
    };
    // Positions after a promotion that a search found won: made again with
    // them, and not kept.
    let read = |k: &str| arg(k).map(|f| av2_tb::sure::promotions::known(&std::fs::read_to_string(f).unwrap_or_default()));
    let (known, banned) = (read("--known"), read("--banned"));
    let keep = arg("--keep").map(std::path::PathBuf::from);
    // What a capture leads to from 9 or 10 men: made and kept like the rest.
    fn lower(s: &mut Sure, dir: Option<&std::path::Path>, tb: &Tablebases, threads: usize) {
        for (name, files) in s.after_captures() {
            let dir = dir.expect("9 men need --dir");
            let path = dir.join(format!("{name}_{}.{}", files.replace('/', "-"), if s.unknown { "could" } else { "sure" }));
            if !path.exists() {
                let t = Instant::now();
                let mut o = Sure::new(&name, &files).expect("an ending with fewer pawns");
                (o.unknown, o.any_length, o.depth) = (s.unknown, s.any_length, s.depth);
                lower(&mut o, Some(dir), tb, threads);
                o.make(tb, threads);
                let part = path.with_extension("part");
                let mut out = std::io::BufWriter::new(std::fs::File::create(&part).expect("the file"));
                o.write(&mut out).and_then(|()| out.flush()).expect("the table");
                drop(out);
                std::fs::rename(part, &path).expect("the table");
                println!("{} made in {:.0} s", path.display(), t.elapsed().as_secs_f32());
            }
            s.lower.push(Sure::open(&name, &files, &path).expect("the table"));
        }
    }
    let make = |unknown: bool| {
        let t = Instant::now();
        let again = known.is_some();
        if let Some(old) = file(&ending, &files, unknown).filter(|f| f.exists() && !again) {
            println!("{} is there", old.display());
            let mut s = Sure::open(&ending, &files, &old).expect("the table");
            (s.unknown, s.any_length, s.depth) = (unknown, unknown, num("--depth", 1) as u8);
            return s;
        }
        let mut s = Sure::new(&ending, &files).expect("an ending like KPPPvKBP agh/b");
        (s.unknown, s.any_length, s.depth) = (unknown, unknown, num("--depth", 1) as u8);
        for (name, files) in with.iter().filter_map(|w| w.split_once(':')) {
            let path = file(name, files, unknown).expect("--with needs --dir");
            if path.exists() {
                let used = s.read_from(Sure::open(name, files, &path).expect("the table"));
                println!("{} {}", path.display(), if used { "is read" } else { "is not where a promotion leads" });
            } else {
                println!("{} is not there", path.display());
            }
        }
        lower(&mut s, dir.as_deref(), &tb, num("--threads", 4));
        s.blind = args.iter().any(|a| a == "--blind");
        if again {
            s.known = known.clone().unwrap_or_default();
            s.banned = banned.clone().unwrap_or_default();
        }
        let c = s.make(&tb, num("--threads", 4));
        println!("{} in {:.0} s: {c:?}", if unknown { "could be won" } else { "won for sure" }, t.elapsed().as_secs_f32());
        let kept = |d: &std::path::PathBuf| d.join(format!("{ending}_{}.sure", files.replace('/', "-")));
        let path = if again { keep.as_ref().filter(|_| !unknown).map(kept) } else { file(&ending, &files, unknown) };
        if let Some(f) = path {
            let part = f.with_extension("part");
            let mut out = std::io::BufWriter::new(std::fs::File::create(&part).expect("the file"));
            s.write(&mut out).and_then(|()| out.flush()).expect("the table");
            drop(out);
            std::fs::rename(part, f).expect("the table");
        }
        s
    };
    if let Some(n) = arg("--check") {
        let path = file(&ending, &files, false).expect("--check needs --dir");
        let mut s = Sure::open(&ending, &files, &path).expect("the table");
        for (name, files) in with.iter().filter_map(|w| w.split_once(':')) {
            s.read_from(Sure::open(name, files, &file(name, files, false).expect("--dir")).expect("the table"));
        }
        lower(&mut s, dir.as_deref(), &tb, num("--threads", 4));
        let mut said = BTreeMap::<(&str, bool, &str), u64>::new();
        let mut one = |from: &'static str, fen: &str| {
            let Some((ours, moves)) = s.check(fen, &tb) else { return };
            let what = match moves {
                Some(v) if v == ours => "agrees",
                None => "cannot tell",
                _ => {
                    println!("DIFFERS: {fen}");
                    "differs"
                }
            };
            *said.entry((from, ours, what)).or_default() += 1;
        };
        let list = arg("--positions").map(|l| std::fs::read_to_string(l).expect("the positions")).unwrap_or_default();
        list.lines().filter_map(|l| l.split(';').next()).for_each(|fen| one("list", fen));
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        for _ in 0..n.parse::<u64>().expect("a number") {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            if let Some(fen) = s.fen(x) {
                one("any", &fen);
            }
        }
        for ((from, ours, what), n) in said {
            println!("{from}, {}: {what} {n}", if ours { "won for sure" } else { "not sure" });
        }
        return;
    }
    let sure = make(false);
    if let Some(list) = arg("--ask") {
        let list = std::fs::read_to_string(list).expect("the positions");
        let said: Vec<bool> = list.lines().filter_map(|l| sure.ask(l.split(';').next()?)).collect();
        println!("asked {} won {}", said.len(), said.iter().filter(|x| **x).count());
    }
    let list = arg("--positions");
    if arg("--only").as_deref() == Some("sure") || list.is_none() && !sure.blind && dir.is_none() {
        return;
    }
    let could = make(true);
    let Some(list) = list else { return };
    if let Some(out) = arg("--promotions") {
        let list = std::fs::read_to_string(&list).expect("the positions");
        let shares = arg("--shares-of").map_or(vec![0.03], |s| s.split(',').map(|x| x.parse().expect("a number")).collect());
        let found = av2_tb::sure::promotions::report(&sure, &could, &tb, &list, (shares, num("--rounds", 2)), num("--threads", 4));
        let mut f = std::io::BufWriter::new(std::fs::File::create(out).expect("the file"));
        found.iter().for_each(|(fen, n)| writeln!(f, "{fen};{n}").expect("the file"));
    }
    let (mut n, mut left) = (BTreeMap::<(String, &str), u64>::new(), Vec::new());
    for l in std::fs::read_to_string(list).expect("the positions").lines() {
        let Some((fen, who)) = l.split_once(';') else { continue };
        let what = match (sure.ask(fen), could.ask(fen)) {
            (None, _) | (_, None) => continue,
            (Some(true), Some(false)) => "both, which cannot be",
            (Some(true), _) => "won for sure",
            (_, Some(false)) => "no win",
            _ => "hangs on an ending nobody has",
        };
        *n.entry((who.to_string(), what)).or_default() += 1;
        if who == "?" && what.starts_with("hangs") {
            left.push(fen.to_string());
        }
    }
    for ((who, what), n) in n {
        println!("{who} {what}: {n}");
    }
    if let Some(f) = arg("--left") {
        let mut f = std::fs::File::create(f).expect("the file");
        left.iter().for_each(|l| writeln!(f, "{l}").expect("the file"));
    }
}
