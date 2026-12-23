//! The walk of a provari proof against the checker's own counts, on jean's
//! two proofs.

use av2_prepare::provari_walk::{How, LAST_COUNTER as LAST, walk};
use std::collections::HashSet;

const MOST: usize = 5_000_000;

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/provari").join(name)).unwrap()
}

/// provari 0.8.0 says `won_positions` 19000 for this file, and reads it to
/// the last move only when every move is numbered as it numbers them.
#[test]
fn it_counts_what_the_checker_counts() {
    let w = walk(&fixture("jean-m16.pvr"), None, MOST).unwrap();
    assert_eq!((w.won, w.moves), (19_000, 16));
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
    let w = walk(&fixture("jean-m16.pvr"), None, MOST).unwrap();
    for most in [1, 200, 3_000, MOST] {
        let l = w.list(most);
        assert!(l.winner_rows <= most, "{} over {most}", l.winner_rows);
        assert_eq!(l.complete, most == MOST);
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
        assert_eq!(l.rows[0].step.unwrap().length, 16);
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
