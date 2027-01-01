//! The walk of a provari proof against the checker's own counts, on jean's
//! two proofs (format version 2) and on one of version 3 (`turned-v3.pvr`,
//! provari 0.10.0's own `tests/data/atomic-v3.pvr`), whose lines come back to
//! positions turned and mirrored.

use av2_prepare::provari_walk::{How, LAST_COUNTER as LAST, walk};
use std::collections::HashSet;

const MOST: usize = 5_000_000;

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/provari").join(name)).unwrap()
}

/// provari 0.10.0 says `won_positions` 19000 and 249 for these files, and
/// reads them to the last move only when every move is numbered as it numbers
/// them.
#[test]
fn it_counts_what_the_checker_counts() {
    for (name, won, moves) in [("jean-m16.pvr", 19_000, 16), ("turned-v3.pvr", 249, 8)] {
        let w = walk(&fixture(name), None, MOST).unwrap();
        assert_eq!((w.won, w.moves), (won, moves), "{name}");
    }
}

/// A file of version 3 read as one of version 2 does not hold, nor the other
/// way round: which positions count as one decides where the moves go.
#[test]
fn the_two_versions_are_not_the_same_walk() {
    for (name, is, other) in [("jean-m16.pvr", "\"provari\":2", "\"provari\":3"), ("turned-v3.pvr", "\"provari\":3", "\"provari\":2")] {
        let good = fixture(name);
        let end = good.iter().position(|b| *b == b'\n').unwrap();
        let mut bad = String::from_utf8_lossy(&good[..end]).replace(is, other).into_bytes();
        bad.extend_from_slice(&good[end..]);
        assert!(walk(&bad, None, MOST).is_err(), "{name}");
    }
}

#[test]
#[ignore = "a minute without optimizations"]
fn the_long_proof_too() {
    let w = walk(&fixture("jean-m84.pvr"), None, MOST).unwrap();
    assert_eq!((w.won, w.moves), (651_124, 84));
}

/// Everything listed hangs from the root, every position with the loser to
/// move has all of its replies, and each move shortens the win.
#[test]
fn the_listing_is_a_proof_tree() {
    for (name, moves) in [("jean-m16.pvr", 16), ("turned-v3.pvr", 8)] {
        proof_tree(name, moves);
    }
}

fn proof_tree(name: &str, moves: u32) {
    let w = walk(&fixture(name), None, MOST).unwrap();
    for most in [1, 200, 3_000, MOST] {
        let l = w.list(most);
        assert!(l.winner_rows <= most, "{} over {most}", l.winner_rows);
        assert_eq!(l.complete, l.winner_rows >= w.distinct(), "{name} {most}");
        assert!(l.complete || most < MOST);
        let mut seen = HashSet::from([0usize]);
        for (i, r) in l.rows.iter().enumerate() {
            assert!(seen.contains(&i), "row {i} hangs from nothing");
            seen.extend(r.next.iter().map(|(_, j)| *j));
            match r.step {
                None => {
                    let legal: HashSet<String> = av2_chess::legal_moves(&r.fen).unwrap().into_iter().collect();
                    let listed: HashSet<String> = r.next.iter().map(|(m, _)| m.clone()).collect();
                    assert_eq!(listed, legal, "{}", r.fen);
                }
                Some(s) => {
                    assert!(s.length >= 1 && s.holds <= LAST);
                    assert!(r.next.is_empty() || s.how == How::Move);
                    for (_, d) in &r.next {
                        for (_, a) in &l.rows[*d].next {
                            assert!(l.rows[*a].step.unwrap().length < s.length);
                        }
                    }
                }
            }
            assert_eq!(r.fen, av2_chess::canonical_fen(&r.fen));
            for (m, j) in &r.next {
                assert_eq!(
                    av2_chess::key_of(&av2_chess::fen_after(&r.fen, m).unwrap()),
                    av2_chess::key_of(&l.rows[*j].fen),
                    "{} {m}",
                    r.fen
                );
            }
        }
        assert_eq!(seen.len(), l.rows.len());
        assert_eq!(l.rows[0].step.unwrap().length, moves);
    }
}

#[test]
fn a_damaged_file_is_refused() {
    let good = fixture("jean-m16.pvr");
    assert!(walk(&good[..good.len() - 20], None, MOST).is_err());
    assert!(walk(b"{}\n", None, MOST).is_err());
    assert!(walk(&good, None, 5).is_err());
    let text = String::from_utf8_lossy(&good[..good.iter().position(|b| *b == b'\n').unwrap()]).replace("\"moves\":16", "\"moves\":17");
    let mut other = text.into_bytes();
    other.extend_from_slice(&good[good.iter().position(|b| *b == b'\n').unwrap()..]);
    assert!(walk(&other, None, MOST).is_err());
}

/// Proofs that end in our own pawn tables, with the real ones: the fixture, and
/// every `.pvr` of `AV2_OWN_PROOFS` (the variables of `provari_check.rs`).  One
/// other answer of a table and the moves would not fit.
#[test]
fn proofs_that_end_in_our_own_tables() {
    let own = |name: &str| std::env::var_os(name).filter(|s| !s.is_empty());
    let (Some(tables), Some(syzygy)) = (own("AV2_PROVARI_OWN_TABLES"), own("AV2_PROVARI_SYZYGY")) else {
        eprintln!("skipped: AV2_PROVARI_OWN_TABLES or AV2_PROVARI_SYZYGY is not set");
        return;
    };
    let sets: Vec<_> = std::env::split_paths(&tables).map(|d| av2_tb::sure::SureSet::open(&d).unwrap()).collect();
    let paths: Vec<String> = std::env::split_paths(&syzygy).map(|d| d.display().to_string()).collect();
    let syzygy = av2_tb::Tablebases::open_list_with(&paths.join(";"), av2_tb::Access::Mmap);
    let probe = |fen: &str, men: usize| av2_prepare::tb::proof_verdict(&syzygy, &sets, fen, men);
    let w = walk(&fixture("own-tables.pvr"), Some(&probe), MOST).unwrap();
    assert_eq!((w.attacker_white, w.moves, w.tablebases), (true, 10, 8));
    let l = w.list(MOST);
    assert!(l.complete && l.rows.iter().any(|r| r.step.is_some_and(|s| s.how == How::Table)));
    let Some(dir) = own("AV2_OWN_PROOFS") else { return };
    let (mut read, mut ours) = (0, 0);
    for f in std::fs::read_dir(dir).unwrap().map(|f| f.unwrap().path()).filter(|f| f.extension().is_some_and(|e| e == "pvr")) {
        let w = walk(&std::fs::read(&f).unwrap(), Some(&probe), MOST).unwrap_or_else(|e| panic!("{}: {e}", f.display()));
        (read, ours) = (read + 1, ours + usize::from(w.tablebases > 6));
    }
    eprintln!("{read} proofs walked, {ours} with our own tables");
    assert!(ours > 0);
}
