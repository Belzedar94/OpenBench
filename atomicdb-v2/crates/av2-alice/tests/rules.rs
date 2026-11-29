//! The rules of Alice Atomic: v1's `test_funquests_rules.py`, ported, and
//! v1's shared vectors (`atomicdb/funquests/alice_atomic_vectors.json`,
//! written by the Python rules and read by the browser's test): every
//! position's legal moves, what each move leads to (the `afters` digest),
//! check and the outcome must be v1's.

use av2_alice::rules::{self, Kind, State};
use std::collections::BTreeSet;

fn legal(afen: &str) -> BTreeSet<String> {
    rules::legal_moves(&rules::parse(afen).unwrap()).into_iter().collect()
}

fn sq(name: &str) -> usize {
    rules::parse_square(name).unwrap()
}

fn parse(afen: &str) -> State {
    rules::parse(afen).unwrap()
}

// -- the shared vectors --------------------------------------------------------

fn vectors() -> serde_json::Value {
    // `AV2_ALICE_VECTORS`: another file of the same format (a larger sample
    // written with v1's rules), instead of v1's committed one.
    let path = match std::env::var("AV2_ALICE_VECTORS") {
        Ok(p) => std::path::PathBuf::from(p),
        Err(_) => std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../atomicdb/funquests/alice_atomic_vectors.json"),
    };
    serde_json::from_str(&std::fs::read_to_string(&path).expect("v1's vectors file")).unwrap()
}

/// `vectors.afters_digest`.
fn afters_digest(state: &State) -> String {
    let mut lines: Vec<String> =
        rules::legal_moves_detailed(state).iter().map(|(m, after)| format!("{} {}", rules::move_text(m), rules::to_afen(after))).collect();
    lines.sort();
    av2_alice::sha1::hex(lines.join("\n").as_bytes())
}

#[test]
fn every_vector_of_v1() {
    let v = vectors();
    assert_eq!(v["format"], 1);
    let positions = v["positions"].as_array().unwrap();
    assert!(positions.len() > 200, "{} positions", positions.len());
    for p in positions {
        let afen = p["afen"].as_str().unwrap();
        let state = parse(afen);
        assert_eq!(rules::to_afen(&state), afen);
        let mut moves = rules::legal_moves(&state);
        moves.sort();
        let want: Vec<String> = p["legal"].as_array().unwrap().iter().map(|m| m.as_str().unwrap().to_string()).collect();
        assert_eq!(moves, want, "{afen}");
        assert_eq!(afters_digest(&state), p["afters"].as_str().unwrap(), "{afen}");
        assert_eq!(rules::in_check(&state, state.turn), p["in_check"].as_bool().unwrap(), "{afen}");
        let found = rules::outcome(&state, 1).map(|(r, why)| serde_json::json!([r, why]));
        assert_eq!(found.unwrap_or(serde_json::Value::Null), p["outcome"], "{afen}");
    }
    for p in v["perft"].as_array().unwrap() {
        let state = parse(p["afen"].as_str().unwrap());
        assert_eq!(rules::perft(&state, p["depth"].as_u64().unwrap() as u32), p["nodes"].as_u64().unwrap());
    }
}

// -- PerftTests ----------------------------------------------------------------

#[test]
fn counts_from_the_start() {
    let start = rules::start_state();
    assert_eq!(rules::perft(&start, 1), 20);
    assert_eq!(rules::perft(&start, 2), 400);
    assert_eq!(rules::perft(&start, 3), 9388);
}

/// Depths 1 to 3 do not tell the capture rules apart; depth 4 does.
#[test]
fn count_at_depth_four() {
    assert_eq!(rules::perft(&rules::start_state(), 4), 219784);
}

#[test]
fn the_start_position_round_trips() {
    assert_eq!(rules::to_afen(&rules::start_state()), rules::START_AFEN);
}

// -- AliceMovementTests ----------------------------------------------------------

#[test]
fn a_quiet_move_passes_through_to_the_other_board() {
    let after = rules::play(&rules::start_state(), "Ae2e4").unwrap();
    assert_eq!(after.boards[0][sq("e2")], 0);
    assert_eq!(after.boards[0][sq("e4")], 0);
    assert_eq!(after.boards[1][sq("e4")], b'P');
}

#[test]
fn a_quiet_move_needs_the_square_empty_on_the_other_board() {
    let moves = legal("4k3/8/8/8/8/8/4P3/4K3|8/8/8/8/8/4n3/8/8 w - - 0 1");
    assert!(!moves.contains("Ae2e3"));
    // The double step only needs its landing square empty over there.
    assert!(moves.contains("Ae2e4"));
}

#[test]
fn only_pieces_on_the_same_board_block() {
    let moves = legal("4k3/8/8/8/8/8/8/R3K3|8/8/8/8/n7/8/8/8 w - - 0 1");
    assert!(moves.contains("Aa1a8"));
    assert!(!moves.contains("Aa1a4"));
}

#[test]
fn promotion_without_capture_passes_through() {
    let after = rules::play(&parse("2r1k3/3P4/8/8/8/8/8/4K3|8/8/8/8/8/8/8/8 w - - 0 1"), "Ad7d8n").unwrap();
    assert_eq!(after.boards[1][sq("d8")], b'N');
    assert_eq!(after.boards[0][sq("d8")], 0);
}

// -- AtomicCaptureTests ----------------------------------------------------------

#[test]
fn a_capture_explodes_on_the_other_board() {
    let after = rules::play(&parse("4k3/8/8/2n5/2b1p3/8/3N4/4K3|8/8/8/2r5/8/1p1q4/8/8 w - - 0 1"), "Ad2c4").unwrap();
    let [a, b] = &after.boards;
    assert_eq!(a[sq("c4")], 0);
    assert_eq!(a[sq("d2")], 0);
    assert_eq!(a[sq("c5")], b'n');
    assert_eq!(a[sq("e4")], b'p');
    assert_eq!(b[sq("c4")], 0);
    assert_eq!(b[sq("c5")], 0);
    assert_eq!(b[sq("d3")], 0);
    assert_eq!(b[sq("b3")], b'p');
}

#[test]
fn a_capture_needs_the_square_empty_on_the_other_board() {
    assert!(!legal("4k3/8/8/8/2b5/8/3N4/4K3|8/8/8/8/2r5/8/8/8 w - - 0 1").contains("Ad2c4"));
    assert!(legal("4k3/8/8/8/2b5/8/3N4/4K3|8/8/8/8/8/8/8/8 w - - 0 1").contains("Ad2c4"));
}

#[test]
fn pawn_captures_need_it_too() {
    let moves = legal("4k3/8/8/2p1p3/3P4/8/8/4K3|8/8/8/4n3/8/8/8/8 w - - 0 1");
    assert!(moves.contains("Ad4c5"));
    assert!(!moves.contains("Ad4e5"));
}

#[test]
fn blowing_up_the_enemy_king_wins() {
    let after = rules::play(&parse("8/5p2/8/7Q/8/8/8/4K3|4k3/8/8/8/8/8/8/8 w - - 0 1"), "Ah5f7").unwrap();
    assert!(rules::king_location(&after, b'b').is_none());
    assert_eq!(rules::outcome(&after, 1), Some(("1-0", "explosion")));
}

#[test]
fn blowing_up_your_own_king_is_illegal() {
    assert!(!legal("k7/8/8/8/8/8/2p5/2R5|8/8/8/8/8/8/3K4/8 w - - 0 1").contains("Ac1c2"));
    assert!(legal("k7/8/8/8/8/8/2pK4/2R5|8/8/8/8/8/8/8/8 w - - 0 1").contains("Ac1c2"));
}

#[test]
fn kings_cannot_capture() {
    assert!(!legal("4k3/8/8/8/8/8/3p4/4K3|8/8/8/8/8/8/8/8 w - - 0 1").contains("Ae1d2"));
}

#[test]
fn an_explosion_win_beats_a_check_on_your_own_king() {
    let afen = "8/5p2/8/7Q/8/8/8/8|4k3/8/8/8/8/8/8/r3K3 w - - 0 1";
    assert!(rules::in_check(&parse(afen), b'w'));
    assert!(legal(afen).contains("Ah5f7"));
}

// -- CheckTests ------------------------------------------------------------------

#[test]
fn a_piece_on_the_other_board_gives_no_check() {
    assert!(!rules::in_check(&parse("4k3/8/8/8/8/8/8/4K3|4r3/8/8/8/8/8/8/8 w - - 0 1"), b'w'));
}

#[test]
fn kings_side_by_side_still_check() {
    assert!(rules::in_check(&parse("8/8/8/8/3kK3/8/8/4r3|8/8/8/8/8/8/8/8 w - - 0 1"), b'w'));
}

#[test]
fn no_check_when_the_capture_could_not_be_made() {
    let base = |b: &str| parse(&format!("8/8/8/8/8/8/8/r3K3|{b} w - - 0 1"));
    assert!(rules::in_check(&base("7k/8/8/8/8/8/8/8"), b'w'));
    assert!(!rules::in_check(&base("7k/8/8/8/8/8/8/4N3"), b'w'));
    assert!(!rules::in_check(&base("8/8/8/8/8/8/5k2/8"), b'w'));
}

#[test]
fn checkmate_and_stalemate() {
    assert_eq!(rules::outcome(&parse("k7/1Q6/2K5/8/8/8/8/8|1N6/N7/8/8/8/8/8/8 b - - 0 1"), 1), Some(("1-0", "checkmate")));
    assert_eq!(rules::outcome(&parse("k7/2Q5/1K6/8/8/8/8/8|1N6/NN6/8/8/8/8/8/8 b - - 0 1"), 1), Some(("1/2-1/2", "stalemate")));
}

#[test]
fn a_king_in_check_can_escape_through_the_glass() {
    let state = parse("k7/1Q6/2K5/8/8/8/8/8|8/8/8/8/8/8/8/8 b - - 0 1");
    assert!(rules::in_check(&state, b'b'));
    assert_eq!(rules::outcome(&state, 1), None);
}

// -- NoEnPassantTests ------------------------------------------------------------

#[test]
fn a_double_step_beside_an_enemy_pawn_cannot_be_taken() {
    let after = rules::play(&parse("4k3/8/8/8/8/8/4P3/4K3|8/8/8/8/3p4/8/8/8 w - - 0 1"), "Ae2e4").unwrap();
    assert_eq!(rules::to_afen(&after).split(' ').nth(3), Some("-"));
    assert_eq!(after.boards[1][sq("e4")], b'P');
    assert!(!rules::legal_moves(&after).contains(&"Bd4e3".to_string()));
    assert!(rules::play(&after, "Bd4e3").is_err());
}

#[test]
fn an_old_position_with_a_square_reads_without_en_passant() {
    let old = "4k3/8/8/8/8/8/8/4K3|8/8/8/8/3pP3/8/8/8 b - Be3 0 1";
    let new = "4k3/8/8/8/8/8/8/4K3|8/8/8/8/3pP3/8/8/8 b - - 0 1";
    let state = parse(old);
    assert_eq!(rules::to_afen(&state), new);
    assert_eq!(rules::position_key(&state), rules::position_key(&parse(new)));
    assert_eq!(rules::legal_moves(&state), rules::legal_moves(&parse(new)));
    assert!(!rules::legal_moves(&state).contains(&"Bd4e3".to_string()));
}

#[test]
fn a_malformed_field_is_still_refused() {
    for field in ["e3", "Ce3", "Bz9", "Be33"] {
        assert!(rules::parse(&format!("4k3/8/8/8/8/8/8/4K3|8/8/8/8/8/8/8/8 w - {field} 0 1")).is_err(), "{field}");
    }
}

/// A small deterministic generator for the random games (v1 uses Python's
/// `random`; these tests check properties, not particular games).
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, p: f64) -> bool {
        (self.next() % 1_000_000) as f64 / 1e6 < p
    }
}

#[test]
fn the_field_stays_empty_through_random_games() {
    let mut rng = Lcg(20261115);
    for _game in 0..12 {
        let mut state = rules::start_state();
        for _ply in 0..120 {
            if rules::outcome(&state, 1).is_some() {
                break;
            }
            let legal = rules::legal_moves_detailed(&state);
            for (_m, after) in &legal {
                assert_eq!(rules::to_afen(after).split(' ').nth(3), Some("-"));
            }
            state = legal[rng.below(legal.len())].1.clone();
        }
    }
}

// -- CastlingTests ---------------------------------------------------------------

#[test]
fn both_pieces_pass_through() {
    let after = rules::play(&parse("r3k2r/8/8/8/8/8/8/R3K2R|8/8/8/8/8/8/8/8 w KQkq - 0 1"), "Ae1g1").unwrap();
    assert_eq!(after.boards[1][sq("g1")], b'K');
    assert_eq!(after.boards[1][sq("f1")], b'R');
    assert_eq!(after.castling, "kq");
}

#[test]
fn the_landing_squares_must_be_empty_on_the_other_board() {
    let moves = legal("r3k2r/8/8/8/8/8/8/R3K2R|8/8/8/8/8/8/8/6n1 w KQkq - 0 1");
    assert!(!moves.contains("Ae1g1"));
    assert!(moves.contains("Ae1c1"));
}

#[test]
fn not_through_an_attacked_square() {
    let moves = legal("r3k2r/5r2/8/8/8/8/8/R3K2R|8/8/8/8/8/8/8/8 w KQkq - 0 1");
    assert!(!moves.contains("Ae1g1"));
    assert!(moves.contains("Ae1c1"));
}

#[test]
fn castling_past_a_rook_that_cannot_really_take() {
    assert!(legal("r3k2r/4r3/8/8/8/8/8/R3K2R|8/8/8/8/8/8/8/4N3 w KQkq - 0 1").contains("Ae1g1"));
    assert!(legal("r6r/5r2/8/8/8/8/8/R3K2R|8/8/8/8/8/8/5k2/8 w KQ - 0 1").contains("Ae1g1"));
}

#[test]
fn a_rook_that_left_loses_the_right() {
    let after = rules::play(&parse("r3k2r/8/8/8/8/8/8/R3K2R|8/8/8/8/8/8/8/8 w KQkq - 0 1"), "Ah1h2").unwrap();
    assert_eq!(after.castling, "Qkq");
}

// -- DrawTests -------------------------------------------------------------------

const SHUFFLE: [&str; 4] = ["Ab1c3", "Ag8f6", "Bc3b1", "Bf6g8"];

#[test]
fn threefold_repetition() {
    assert_eq!(rules::replay(&SHUFFLE, rules::START_AFEN).unwrap().1, None);
    let twice: Vec<&str> = SHUFFLE.iter().chain(SHUFFLE.iter()).copied().collect();
    assert_eq!(rules::replay(&twice, rules::START_AFEN).unwrap().1, Some(("1/2-1/2", "repetition")));
}

#[test]
fn fifty_moves() {
    assert_eq!(rules::outcome(&parse("4k3/8/8/8/8/8/8/R3K3|8/8/8/8/8/8/8/8 w - - 100 80"), 1), Some(("1/2-1/2", "fifty-move")));
}

#[test]
fn no_move_after_the_end() {
    let mut moves: Vec<&str> = SHUFFLE.iter().chain(SHUFFLE.iter()).copied().collect();
    moves.push("Ab1c3");
    assert!(rules::replay(&moves, rules::START_AFEN).is_err());
}

// -- NoSquareOnBothBoardsTests ---------------------------------------------------

fn squares_on_both_boards(state: &State) -> Vec<String> {
    (0..64).filter(|&s| state.boards[0][s] != 0 && state.boards[1][s] != 0).map(rules::square_name).collect()
}

fn assert_every_move_keeps_it(state: &State) {
    for (m, after) in rules::legal_moves_detailed(state) {
        assert!(squares_on_both_boards(&after).is_empty(), "{} {}", rules::to_afen(state), rules::move_text(&m));
    }
}

#[test]
fn no_square_on_both_boards_in_the_perft_tree() {
    let mut frontier = vec![rules::start_state()];
    for _depth in 0..3 {
        let mut following = Vec::new();
        for state in &frontier {
            assert_every_move_keeps_it(state);
            following.extend(rules::legal_moves_detailed(state).into_iter().map(|(_, a)| a));
        }
        frontier = following;
    }
}

#[test]
fn no_square_on_both_boards_after_every_vector_move() {
    // Only the hand-made positions of v1's vectors may break it (set up to
    // pin a guard).
    // v1 `vectors.HANDMADE`.
    let handmade = [
        "4k3/8/8/8/8/8/4P3/4K3|8/8/8/8/3p4/8/8/8 w - - 0 1",
        "4k3/8/8/8/8/8/8/4K3|8/8/8/8/3pP3/8/8/8 b - - 0 1",
        "4k3/8/8/8/8/8/4P3/4K3|8/8/8/8/3p4/4n3/8/8 w - - 0 1",
        "r3k2r/8/8/8/8/8/8/R3K2R|8/8/8/8/8/8/8/6n1 w KQkq - 0 1",
        "r3k2r/8/8/8/8/8/8/R3K2R|8/8/8/8/8/8/8/8 b KQkq - 0 1",
        "r3k2r/5r2/8/8/8/8/8/R3K2R|8/8/8/8/8/8/8/8 w KQkq - 0 1",
        "r3k2r/4r3/8/8/8/8/8/R3K2R|8/8/8/8/8/8/8/4N3 w KQkq - 0 1",
        "r6r/5r2/8/8/8/8/8/R3K2R|8/8/8/8/8/8/5k2/8 w KQ - 0 1",
        "8/5p2/8/7Q/8/8/8/4K3|4k3/8/8/8/8/8/8/8 w - - 0 1",
        "4k3/8/8/8/2b5/8/3N4/4K3|8/8/8/8/2r5/8/8/8 w - - 0 1",
        "4k3/8/8/2n5/2b1p3/8/3N4/4K3|8/8/8/2r5/8/1p1q4/8/8 w - - 0 1",
        "k7/8/8/8/8/8/2p5/2R5|8/8/8/8/8/8/3K4/8 w - - 0 1",
        "8/8/8/8/3kK3/8/8/4r3|8/8/8/8/8/8/8/8 w - - 0 1",
        "8/8/8/8/8/8/8/r3K3|7k/8/8/8/8/8/8/4N3 w - - 0 1",
        "8/8/8/8/8/8/8/r3K3|8/8/8/8/8/8/5k2/8 w - - 0 1",
        "4k3/8/8/8/8/8/8/4K3|4r3/8/8/8/8/8/8/8 w - - 0 1",
        "4k3/8/8/8/8/8/8/8|8/8/8/8/8/8/8/r3K3 w - - 0 1",
        "2r1k3/3P4/8/8/8/8/8/4K3|8/8/8/8/8/8/8/8 w - - 0 1",
        "2r1k3/3P4/8/8/8/8/8/4K3|3n4/8/8/8/8/8/8/8 w - - 0 1",
        "k7/1Q6/2K5/8/8/8/8/8|8/8/8/8/8/8/8/8 b - - 0 1",
        "k7/2Q5/1K6/8/8/8/8/8|1N6/NN6/8/8/8/8/8/8 b - - 0 1",
        "k7/1Q6/2K5/8/8/8/8/8|1N6/N7/8/8/8/8/8/8 b - - 0 1",
        "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQ1BNR|8/8/8/8/8/8/8/8 w kq - 0 1",
    ];
    let mut unreachable = Vec::new();
    for p in vectors()["positions"].as_array().unwrap() {
        let state = parse(p["afen"].as_str().unwrap());
        if !squares_on_both_boards(&state).is_empty() {
            unreachable.push(rules::to_afen(&state));
            continue;
        }
        assert_every_move_keeps_it(&state);
    }
    assert!(unreachable.iter().all(|a| handmade.contains(&a.as_str())), "{unreachable:?}");
}

#[test]
fn no_square_on_both_boards_in_capture_heavy_random_games() {
    let mut rng = Lcg(20261115);
    for _game in 0..30 {
        let mut state = rules::start_state();
        for _ply in 0..160 {
            if rules::outcome(&state, 1).is_some() {
                break;
            }
            let legal = rules::legal_moves_detailed(&state);
            for (m, after) in &legal {
                assert!(squares_on_both_boards(after).is_empty(), "{} {}", rules::to_afen(&state), rules::move_text(m));
            }
            let captures: Vec<_> = legal.iter().filter(|(m, _)| m.kind == Kind::Capture).collect();
            state = if !captures.is_empty() && rng.chance(0.6) {
                captures[rng.below(captures.len())].1.clone()
            } else {
                legal[rng.below(legal.len())].1.clone()
            };
        }
    }
}

/// v1's halfmove rule, kept bug for bug: `piece in 'Pp'` is checked after a
/// promotion replaced the piece, so a quiet promotion counts as a quiet move.
#[test]
fn a_quiet_promotion_does_not_reset_the_counter() {
    let after = rules::play(&parse("4k3/3P4/8/8/8/8/8/4K3|8/8/8/8/8/8/8/8 w - - 7 30"), "Ad7d8q").unwrap();
    assert_eq!(after.halfmove, 8);
}
