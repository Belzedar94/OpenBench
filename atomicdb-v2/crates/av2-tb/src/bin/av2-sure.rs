//! `av2-sure --ending KPPPvKBP --files agh/b --tb PATHS [--threads N]
//! [--depth N] [--positions FILE] [--left FILE] [--dir DIR [--only sure]
//! [--with KQPPvKBP:ag/b,...]]`: the positions
//! of an ending that White wins for sure, and those White cannot win; an
//! ending of up to 5 men is compared with Syzygy.
//!
//! `--positions`: lines `fen;who` (`who` W, D, B or ? for open) to look up;
//! `--left` gets the open ones that hang on an ending nobody has.  `--dir`
//! keeps the tables, one `sure` and one `could` file an ending, and reads the
//! endings after a promotion named in `--with` from there.
use av2_tb::sure::Sure;
use av2_tb::{Access, Tablebases};
use std::collections::BTreeMap;
use std::io::Write;
use std::time::Instant;
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let arg = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
    let num = |k: &str, d: usize| arg(k).map_or(d, |v| v.parse().expect("a number"));
    let tb = Tablebases::open_list_with(&arg("--tb").expect("--tb PATHS"), Access::Mmap);
    let (ending, files) = (arg("--ending").expect("--ending"), arg("--files").expect("--files"));
    let dir = arg("--dir").map(std::path::PathBuf::from);
    let with: Vec<String> = arg("--with").map_or(Vec::new(), |w| w.split(',').map(str::to_string).collect());
    let file = |name: &str, files: &str, unknown: bool| {
        let kind = if unknown { "could" } else { "sure" };
        dir.as_ref().map(|d| d.join(format!("{name}_{}.{kind}", files.replace('/', "-"))))
    };
    let make = |unknown: bool| {
        let t = Instant::now();
        if let Some(old) = file(&ending, &files, unknown).filter(|f| f.exists()) {
            println!("{} is there", old.display());
            return Sure::open(&ending, &files, &old).expect("the table");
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
        s.blind = args.iter().any(|a| a == "--blind");
        let c = s.make(&tb, num("--threads", 4));
        println!("{} in {:.0} s: {c:?}", if unknown { "could be won" } else { "won for sure" }, t.elapsed().as_secs_f32());
        if let Some(f) = file(&ending, &files, unknown) {
            let part = f.with_extension("part");
            let mut out = std::io::BufWriter::new(std::fs::File::create(&part).expect("the file"));
            s.write(&mut out).and_then(|()| out.flush()).expect("the table");
            drop(out);
            std::fs::rename(part, f).expect("the table");
        }
        s
    };
    let sure = make(false);
    let list = arg("--positions");
    if arg("--only").as_deref() == Some("sure") || list.is_none() && !sure.blind {
        return;
    }
    let could = make(true);
    let Some(list) = list else { return };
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
