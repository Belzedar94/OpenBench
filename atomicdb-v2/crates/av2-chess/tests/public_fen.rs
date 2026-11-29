//! The public FEN gate (`checked_fen`): v1's `_parse_public_fen` tests
//! (test_public_fen.py::PublicFenParserTests) and the regression corpus of
//! the fuzzer (`examples/fuzz_fen.rs`): inputs that crashed Fairy-Stockfish
//! must be refused before they reach it, and everything the gate accepts must
//! be safe to pass to every entry point.

use av2_chess::{self as chess, checked_fen, pf};

const OWNER_FEN: &str = "2r1B3/r1P5/8/3pp1pp/1B1PP1PP/8/7K/2N2bkR w - - 19";

#[test]
fn four_five_and_six_fields_all_parse_to_one_identity() {
    let board = "2r1B3/r1P5/8/3pp1pp/1B1PP1PP/8/7K/2N2bkR w - -";
    let a = checked_fen(board).unwrap();
    assert_eq!(checked_fen(&format!("{board} 19")).unwrap(), a);
    assert_eq!(checked_fen(&format!("{board} 19 42")).unwrap(), a);
    assert!(a.ends_with(" 0 1"));
}

#[test]
fn the_owners_exact_fen_is_accepted_and_underscores_are_spaces() {
    assert_eq!(checked_fen(OWNER_FEN).unwrap(), chess::canonical_fen(&format!("{OWNER_FEN} 1")));
    assert_eq!(checked_fen(&OWNER_FEN.replace(' ', "_")).unwrap(), checked_fen(OWNER_FEN).unwrap());
}

#[test]
fn each_refusal_says_which_one_it_is() {
    for (raw, reason) in [
        ("", "empty"),
        ("rubbish", "malformed"),
        ("8/8/8/8/8/8/8/8 w - -", "kings"),
        ("4k3/8/8/8/8/8/8/4K3 x - -", "malformed"),
        ("4k4/8/8/8/8/8/8/4K3 w - -", "ranks"),
    ] {
        assert_eq!(checked_fen(raw).unwrap_err().reason, reason, "{raw:?}");
    }
    assert_eq!(checked_fen(&"8/".repeat(200)).unwrap_err().reason, "malformed");
}

/// Fairy-Stockfish's own validator faulted on each of these (fuzzing,
/// 29-Nov: access violations, heap corruption, a stack overrun): the Rust
/// pre-check must refuse them before C++ sees them.
#[test]
fn the_validator_crash_corpus_never_reaches_cpp() {
    let long_tail = format!("1Q4r1/r3k2p/p1P1p3/3p1pp1/P3B3/3b4/7P/1RK5 w Q - 0 1{}", "Q".repeat(600));
    let e_tail = format!("rnbqkbnr7pppppppp/8/8/8/8/PPPPPPP/RNBQKBNR w KQkq - 0 1{}", "E".repeat(2000));
    for raw in
        ["4k3/8/8/8/8/8/PPp5/KQ6", "q/rkrbbnNppppp1pp12n2p2/8/8/2P2P2/PP1PP1PP/QNRKRBB/ w KQkq - 0 1", long_tail.as_str(), e_tail.as_str()]
    {
        assert_eq!(pf::validate_fen(raw), pf::FEN_UNSAFE, "{raw:?}");
        assert!(checked_fen(raw).is_err(), "{raw:?}");
    }
    // Well-formed FENs still get Fairy-Stockfish's own answer.
    assert_eq!(pf::validate_fen(&chess::start_fen()), 1);
}

/// Regression corpus: refused by v1's gate before the library sees them.
#[test]
fn the_regression_corpus_is_refused() {
    for (raw, reason) in [
        ("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkqZ - 0 1", "malformed"),
        ("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq e9 0 1", "malformed"),
        ("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBN9 w KQkq - 0 1", "malformed"),
        ("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR/8 w KQkq - 0 1", "malformed"),
        ("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP w KQkq - 0 1", "malformed"),
        ("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - -1 1", "malformed"),
        ("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1 7", "malformed"),
        ("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR\u{0}w KQkq - 0 1", "malformed"),
        ("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - \u{0663} 1", "malformed"),
        ("kkkkkkkk/KKKKKKKK/8/8/8/8/8/8 w - - 0 1", "kings"),
        ("7k/6p1/8/8/8/8/8/Q3K w - - 0 1", "ranks"),
        ("21rkrbbn/ppppp1pp/2nqp2/8/8/2P2P2/PP1PP1PP/QNRKRBBN w KQkq - 0 1", "ranks"),
    ] {
        assert_eq!(checked_fen(raw).map_err(|e| e.reason), Err(reason), "{raw:?}");
    }
}

/// Accepted inputs, including the odd but legal ones, are safe for every
/// entry point.
#[test]
fn accepted_inputs_are_safe_everywhere() {
    for raw in [
        "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 99999999999999999999 99999999999999999999",
        "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQKQkqkq - 0 1",
        "q1rkrbbn/ppppp1pp/2n2p2/8/8/2P2P2/PP1PP1PP/QNRKRBBN w CEce - 0 1",
        "4k3/8/8/8/8/8/8/R3K2R w KQ - 0 1",
        "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w - e3 0 1",
        "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR b - a6 0 1",
        "K7/8/8/8/8/8/8/7k w - - 0 1",
        "Kk6/8/8/8/8/8/8/8 w - - 0 1",
        "PPPPKPPP/8/8/8/8/8/8/ppppkppp b - - 0 1",
        // Castling rights without their rook: Fairy-Stockfish's parser
        // takes them (fuzzed one by one), as v1's gate does.
        "4k3/8/8/8/8/8/8/4K3 w K - 0 1",
        "4k3/8/8/8/8/8/8/4K3 w Q - 0 1",
        "4k3/8/8/8/8/8/8/R3K3 w K - 0 1",
        "r3k3/8/8/8/8/8/8/4K3 w k - 0 1",
        "4k3/8/8/8/8/8/K7/7R w K - 0 1",
        "4k3/8/8/8/8/8/8/R3K2R w C - 0 1",
    ] {
        let fen = checked_fen(raw).unwrap_or_else(|e| panic!("{raw}: {e}"));
        let _ = chess::key_of(&fen);
        let _ = chess::terminal_status(&fen);
        let _ = pf::is_immediate_game_end(&fen);
        let _ = pf::game_result(&fen);
        for m in chess::legal_moves(&fen).unwrap() {
            let _ = chess::apply_move(&fen, &m).unwrap();
            let _ = chess::is_zeroing(&fen, &m).unwrap();
            let _ = pf::san(&fen, &m);
        }
        let _ = chess::expansion(&fen).unwrap();
    }
}
