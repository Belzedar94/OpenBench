//! `test_survive.py::SurvivalCertificateTests`, `test_survive_mined.py`,
//! `test_survive_native.py` (reference half), `test_survive_fleet.py`
//! (routing and classifier) (SOL-3).

mod common;

use av2_chess::{canonical_fen, legal_moves, terminal_status};
use av2_model::Status;
use av2_prepare::container::{MAX_TEXT_BYTES, compress, decompress};
use av2_prepare::rejection::Rejection as CertificateError;
use av2_prepare::survive::{self, SurvivalLimits, SurvivalReport, fortress_indicators, fortress_suspected, verify_certificate};
use common::*;
use serde_json::json;
use std::sync::OnceLock;

fn fx() -> &'static Fixtures {
    static F: OnceLock<Fixtures> = OnceLock::new();
    F.get_or_init(fixtures)
}

fn verify(text: &str, root: Option<&str>) -> Result<SurvivalReport, CertificateError> {
    verify_certificate(text, root, SurvivalLimits::default())
}

fn reject_with(text: &str, root: Option<&str>, limits: SurvivalLimits, fragment: &str) -> CertificateError {
    match verify_certificate(text, root, limits) {
        Ok(r) => panic!("accepted {r:?}, wanted {fragment:?}"),
        Err(e) => {
            assert!(e.message.contains(fragment), "{:?} does not contain {fragment:?}", e.message);
            e
        }
    }
}

fn reject(text: &str, fragment: &str) -> CertificateError {
    reject_with(text, None, SurvivalLimits::default(), fragment)
}

#[test]
fn test_the_fixtures_are_closed_fortresses() {
    let f = fx();
    assert_eq!(f.walk.fens.len(), 14);
    assert!(f.walk_tau.iter().all(|&t| t == 0));
    assert_eq!(f.reset.fens.len(), 28);
    assert!(f.reset_tau.iter().all(|&t| t == 0));
    assert_eq!(f.reset.white.values().flatten().filter(|e| e.2).count(), 7);
    assert_eq!(f.walk.white.values().flatten().filter(|e| e.2).count(), 0);
}

#[test]
fn test_accepts_a_real_closed_fortress() {
    let r = verify(&fx().walk_text, Some(KING_WALK_ROOT)).unwrap();
    assert_eq!(r.result, "DISPROVED_WHITE_WIN");
    assert_eq!(r.root_tau, 0);
    assert_eq!(r.states, 14);
    assert_eq!(r.reachable, 14);
    assert_eq!(r.zeroing_edges, 0);
    assert!(r.positions < 6 * r.states + 2 * r.edges);
}

#[test]
fn test_accepts_a_region_whose_white_moves_reset_the_clock() {
    let r = verify(&fx().reset_text, Some(PAWN_RESET_ROOT)).unwrap();
    assert_eq!(r.states, 28);
    assert_eq!(r.zeroing_edges, 7);
    assert_eq!(r.result, "DISPROVED_WHITE_WIN");
}

#[test]
fn test_a_repeated_position_is_the_point_not_an_error() {
    let f = fx();
    let mut succ: std::collections::BTreeMap<usize, Vec<usize>> = Default::default();
    for (s, edges) in &f.walk.white {
        succ.insert(*s, edges.iter().filter(|e| e.1 != "T").map(|e| e.1[1..].parse().unwrap()).collect());
    }
    for (s, e) in &f.walk.black {
        succ.insert(*s, if e.1 != "T" { vec![e.1[1..].parse().unwrap()] } else { vec![] });
    }
    let (mut reach, mut stack) = (std::collections::BTreeSet::new(), vec![0usize]);
    while let Some(n) = stack.pop() {
        for &x in &succ[&n] {
            if reach.insert(x) {
                stack.push(x);
            }
        }
    }
    assert!(reach.contains(&0), "the fixture must contain a cycle");
    verify(&f.walk_text, Some(KING_WALK_ROOT)).unwrap();
}

#[test]
fn test_accepts_at_the_threshold_and_rejects_one_ply_below() {
    let f = fx();
    let raised = vec![50u32; f.walk.fens.len()];
    let at = emit(&with_clock(KING_WALK_ROOT, 50), 50, &f.walk, &raised);
    let r = verify(&at, None).unwrap();
    assert_eq!((r.root_tau, r.entry_clock), (50, 50));
    let below = emit(&with_clock(KING_WALK_ROOT, 49), 49, &f.walk, &raised);
    reject(&below, "survival only from clock 50");
}

#[test]
fn test_rejects_an_entry_clock_that_is_not_the_root_counter() {
    reject(&rewrite(&fx().walk_text, "entry_clock 0", "entry_clock 40"), "does not match");
}

#[test]
fn test_rejects_a_tau_outside_the_range() {
    reject(&rewrite(&fx().walk_text, "S 0 0 ", "S 0 101 "), "outside");
}

fn first_white() -> (usize, String, String) {
    let f = fx();
    let (s, edges) = f.walk.white.iter().next().unwrap();
    (*s, edges[0].0.clone(), edges[0].1.clone())
}

#[test]
fn test_rejects_an_omitted_white_move() {
    let (s, m, t) = first_white();
    reject(&drop_line(&fx().walk_text, &format!("W {s} {m} {t}")), "does not cover exactly the legal White moves");
}

#[test]
fn test_rejects_an_invented_white_move() {
    let (s, _, _) = first_white();
    reject(&append(&fx().walk_text, &format!("W {s} a1a2 T")), "does not cover exactly the legal White moves");
}

#[test]
fn test_rejects_a_repeated_white_move() {
    let (s, m, t) = first_white();
    reject(&append(&fx().walk_text, &format!("W {s} {m} {t}")), "repeats a White move");
}

#[test]
fn test_rejects_a_black_reply_at_a_white_state() {
    let (s, _, _) = first_white();
    reject(&append(&fx().walk_text, &format!("B {s} a1a2 T")), "has a Black reply but White is to move");
}

#[test]
fn test_rejects_a_missing_or_doubled_black_reply() {
    let f = fx();
    let (s, (m, t, _)) = f.walk.black.iter().next().unwrap();
    reject(&drop_line(&f.walk_text, &format!("B {s} {m} {t}")), "has no Black reply");
    reject(&append(&f.walk_text, &format!("B {s} {m} {t}")), "more than one Black reply");
}

#[test]
fn test_rejects_an_illegal_black_reply() {
    let f = fx();
    let (s, (m, t, _)) = f.walk.black.iter().next().unwrap();
    reject(&rewrite(&f.walk_text, &format!("B {s} {m} {t}"), &format!("B {s} h7h6 {t}")), "selects illegal reply");
}

#[test]
fn test_rejects_a_reset_whose_target_is_not_certified_at_tau_zero() {
    let f = fx();
    let target = f.reset.white.values().flatten().find(|e| e.2).unwrap().1.clone();
    let victim: usize = target[1..].parse().unwrap();
    let text = rewrite(&f.reset_text, &format!("S {victim} 0 "), &format!("S {victim} 1 "));
    let e = reject(&text, "zeroing move");
    assert!(e.message.contains("not 0"));
}

#[test]
fn test_rejects_a_quiet_edge_that_breaks_the_inequality() {
    reject(&rewrite(&fx().walk_text, "S 1 0 ", "S 1 2 "), "quiet move");
}

#[test]
fn test_a_quiet_edge_may_climb_by_exactly_one() {
    let f = fx();
    let mut raised = vec![50u32; f.walk.fens.len()];
    raised[1] = 51;
    verify(&emit(&with_clock(KING_WALK_ROOT, 51), 51, &f.walk, &raised), None).unwrap();
}

#[test]
fn test_rejects_an_edge_that_lands_on_a_different_position() {
    let (s, m, t) = first_white();
    let other = if t != "#2" { "#2" } else { "#3" };
    reject(&rewrite(&fx().walk_text, &format!("W {s} {m} {t}"), &format!("W {s} {m} {other}")), "but claims state");
}

fn lost_position_certificate(moves: &[String]) -> String {
    let mut lines = one_state_header(MATE_IN_ONE);
    lines.extend(moves.iter().map(|m| format!("W 0 {m} T")));
    lines.join("\n") + "\n"
}

#[test]
fn test_rejects_a_move_that_reaches_a_white_win() {
    let moves = legal_moves(&canonical_fen(MATE_IN_ONE)).unwrap();
    assert!(moves.iter().any(|m| m == "a1g7"));
    let mut ordered = vec!["a1g7".to_string()];
    ordered.extend(moves.into_iter().filter(|m| m != "a1g7"));
    reject(&lost_position_certificate(&ordered), "reaches a White win");
}

#[test]
fn test_a_lost_position_cannot_be_certified_either_way() {
    let moves = legal_moves(&canonical_fen(MATE_IN_ONE)).unwrap();
    let mut ordered = vec!["a1g7".to_string()];
    ordered.extend(moves.iter().filter(|m| *m != "a1g7").cloned());
    reject(&lost_position_certificate(&ordered), "reaches a White win");
    let without: Vec<String> = moves.into_iter().filter(|m| m != "a1g7").collect();
    reject(&lost_position_certificate(&without), "does not cover exactly the legal White moves");
}

#[test]
fn test_rejects_a_terminal_state() {
    reject(&(one_state_header(STALEMATE).join("\n") + "\n"), "already terminal");
}

#[test]
fn test_rejects_a_terminal_claim_where_the_game_continues() {
    let (s, m, t) = first_white();
    reject(&rewrite(&fx().walk_text, &format!("W {s} {m} {t}"), &format!("W {s} {m} T")), "declared terminal but the game continues");
}

#[test]
fn test_the_claim_automaton_is_blind_to_the_clock() {
    for clock in [0, 98, 99, 100, 120] {
        assert_eq!(terminal_status(&with_clock(KING_GONE, clock)).unwrap(), Some(Status::WhiteWin));
        assert_eq!(terminal_status(&with_clock(STALEMATE, clock)).unwrap(), Some(Status::Draw));
    }
}

#[test]
fn test_rejects_a_foreign_statement() {
    let w = &fx().walk_text;
    for (field, value, fragment) in [
        (format!("ruleset {}", av2_chess::RULESET_ID), "ruleset atomic-other-v1", "is not"),
        (format!("repetition {}", survive::REPETITION_MODE), "repetition ALLOW_REPETITION", "repetition mode"),
        (
            format!("terminal_precedence {}", survive::TERMINAL_PRECEDENCE_ID),
            "terminal_precedence clock-before-terminal/1",
            "terminal precedence",
        ),
        (format!("canonical {}", av2_chess::CANONICAL_VERSION), "canonical 1", "canonical version"),
    ] {
        reject(&rewrite(w, &field, value), fragment);
    }
}

#[test]
fn test_rejects_an_unknown_format() {
    reject(&rewrite(&fx().walk_text, &format!("# {}", survive::CERTIFICATE_FORMAT), "# atomicdb-proof/1"), "unknown certificate format");
}

#[test]
fn test_rejects_a_certificate_about_another_position() {
    reject_with(&fx().walk_text, Some(PAWN_RESET_ROOT), SurvivalLimits::default(), "refutes a different position");
}

#[test]
fn test_rejects_a_non_canonical_state() {
    let f = fx();
    let fen = &f.walk.fens[1];
    reject(&rewrite(&f.walk_text, &format!("S 1 0 {fen}"), &format!("S 1 0 {}", with_clock(fen, 7))), "not in canonical form");
}

#[test]
fn test_rejects_a_repeated_state() {
    let f = fx();
    reject(
        &rewrite(&f.walk_text, &format!("S 1 0 {}", f.walk.fens[1]), &format!("S 1 0 {}", f.walk.fens[0])),
        "repeats the position of state",
    );
}

#[test]
fn test_rejects_sparse_state_identifiers() {
    reject(&rewrite(&fx().walk_text, "S 1 0 ", "S 4 0 "), "without gaps");
}

#[test]
fn test_rejects_a_root_outside_the_states() {
    reject(&rewrite(&fx().walk_text, &format!("root {KING_WALK_ROOT}"), &format!("root {STALEMATE}")), "not among the states");
}

#[test]
fn test_rejects_declared_counts_that_do_not_match() {
    reject(&rewrite(&fx().walk_text, "states 14", "states 13"), "declares 13 states");
    reject(&rewrite(&fx().walk_text, "edges 19", "edges 40"), "declares 40 edges");
}

#[test]
fn test_enforces_the_move_generator_budget() {
    reject_with(&fx().reset_text, None, SurvivalLimits { max_positions: 12, ..Default::default() }, "move generator budget");
}

#[test]
fn test_enforces_the_structural_limits() {
    let w = &fx().walk_text;
    reject_with(w, None, SurvivalLimits { max_states: 4, ..Default::default() }, "state limit");
    reject_with(w, None, SurvivalLimits { max_edges: 4, ..Default::default() }, "edge limit");
    reject_with(w, None, SurvivalLimits { max_fanout: 1, ..Default::default() }, "fan-out limit");
}

#[test]
fn test_rejects_malformed_records() {
    let w = &fx().walk_text;
    reject(&append(w, "X 0 nonsense"), "unknown record kind");
    reject(&rewrite(w, "S 1 0 ", "S 1 x "), "malformed state record");
    reject(&append(w, "W 99 a1a2 T"), "unknown state 99");
    reject(&rewrite(w, "\n---\n", "\n"), "header is not terminated");
    let (s, m, t) = first_white();
    reject(&rewrite(w, &format!("W {s} {m} {t}"), &format!("W {s} {m} @9")), "malformed edge target");
}

#[test]
fn test_rejects_a_state_declared_after_an_edge() {
    reject(&append(&fx().walk_text, &format!("S 14 0 {STALEMATE}")), "declared after an edge");
}

#[test]
fn test_round_trips_through_gzip() {
    let w = &fx().walk_text;
    assert_eq!(&decompress(Some(&compress(w.as_bytes())), MAX_TEXT_BYTES).unwrap(), w);
}

// ---- test_survive_native.py (the reference half) ---------------------------

#[test]
fn test_the_reference_case_expectations_hold() {
    for (name, text, root, code) in corruption_corpus() {
        let r = verify(&text, root.as_deref());
        match (code, r) {
            (None, Ok(_)) => {}
            (Some(c), Err(e)) => assert_eq!(e.code.as_deref(), Some(c), "{name}: {}", e.message),
            (c, r) => panic!("{name}: wanted {c:?}, got {r:?}"),
        }
    }
}

#[test]
fn test_the_corpus_covers_both_outcomes() {
    let cases = corruption_corpus();
    assert!(cases.iter().filter(|c| c.3.is_none()).count() >= 4);
    assert!(cases.iter().filter(|c| c.3.is_some()).count() >= 30);
}

// ---- test_survive_mined.py ----------------------------------------------

const MINED_ROOT: &str = "6r1/k7/8/8/8/8/8/7K w - - 0 1";

fn mined() -> String {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../atomicdb/data/survive50/mined_king_walk.cert");
    std::fs::read_to_string(path).expect("v1's mined fixture").replace("\r\n", "\n")
}

#[test]
fn test_the_fixture_is_the_engine_output_we_think_it_is() {
    let text = mined();
    assert!(text.starts_with(&format!("# {}", survive::CERTIFICATE_FORMAT)));
    let (h, _) = survive::parse_header(&text).unwrap();
    assert_eq!(h.get("root"), Some(MINED_ROOT));
    assert_eq!(h.get("states"), Some("263"));
    assert_eq!(h.get("terminal_precedence"), Some(survive::TERMINAL_PRECEDENCE_ID));
}

#[test]
fn test_the_reference_accepts_what_our_fork_mined() {
    let r = verify(&mined(), Some(MINED_ROOT)).unwrap();
    assert_eq!(r.result, "DISPROVED_WHITE_WIN");
    assert_eq!((r.root_tau, r.entry_clock, r.states, r.edges, r.reachable), (0, 0, 263, 844, 263));
    assert_eq!((r.zeroing_edges, r.terminal_exits, r.max_tau), (0, 0, 0));
}

#[test]
fn test_a_mined_certificate_is_still_only_a_disproof() {
    let r = verify(&mined(), Some(MINED_ROOT)).unwrap();
    assert_eq!(r.result, "DISPROVED_WHITE_WIN");
    assert_ne!(r.result, "PROVEN_BLACK_WIN");
}

#[test]
fn test_corrupting_one_mined_white_move_is_caught() {
    let text = mined();
    let lines: Vec<&str> = text.split('\n').collect();
    let victim = lines.iter().position(|l| l.starts_with("W ")).unwrap();
    let tampered: Vec<String> = lines
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != victim)
        .map(|(_, l)| if l.starts_with("edges ") { "edges 843".to_string() } else { l.to_string() })
        .collect();
    let e = verify(&tampered.join("\n"), Some(MINED_ROOT)).unwrap_err();
    assert_eq!(e.code.as_deref(), Some("white-coverage-mismatch"));
}

// ---- test_survive_fleet.py ----------------------------------------------

#[test]
fn test_the_state_count_is_read_from_the_header_for_routing() {
    let f = fx();
    assert_eq!(survive::declared_states(&f.walk_text), 14);
    assert_eq!(survive::declared_states(&mined()), 263);
    assert_eq!(survive::declared_states("garbage"), 0);
    assert_eq!(survive::declared_states(&rewrite(&f.walk_text, "states 14\n", "")), 0);
}

#[test]
fn test_a_small_certificate_takes_the_reference() {
    let r = survive::verify_certificate_auto(&fx().walk_text, Some(KING_WALK_ROOT), true, SurvivalLimits::default()).unwrap();
    assert_eq!(r.verifier.as_deref(), Some("reference"));
    assert_eq!(r.native_unavailable, Some(false));
    let r = survive::verify_certificate_auto(&mined(), Some(MINED_ROOT), true, SurvivalLimits::default()).unwrap();
    assert_eq!(r.verifier.as_deref(), Some("native"));
    assert_eq!(r.native_unavailable, None);
    let r = survive::verify_certificate_auto(&mined(), Some(MINED_ROOT), false, SurvivalLimits::default()).unwrap();
    assert_eq!((r.verifier.as_deref(), r.native_unavailable), (Some("reference"), Some(true)));
}

#[test]
fn test_the_ladder_is_monotone_and_matches_the_doc() {
    let b: Vec<u64> = survive::STAGE_BUDGETS.iter().map(|s| s.1).collect();
    assert!(b.windows(2).all(|w| w[0] < w[1]));
    assert_eq!(survive::STAGE_BUDGETS[0], ("F0", 2_000_000));
    assert_eq!(survive::STAGE_BUDGETS[4], ("F4", 100_000_000));
}

#[test]
fn test_three_of_four_is_the_bar() {
    let three = json!({"tt_hit": 0.9, "quiet_scc": 0.9, "reset_rate": 0.01, "stagnation": 0.0});
    assert!(fortress_suspected(&three));
    let two = json!({"tt_hit": 0.9, "quiet_scc": 0.9, "reset_rate": 0.5, "stagnation": 0.0});
    assert!(!fortress_suspected(&two));
    let four = json!({"tt_hit": 0.9, "quiet_scc": 0.9, "reset_rate": 0.01, "stagnation": 1.0});
    assert_eq!(fortress_indicators(&four).unwrap().count(), 4);
}

#[test]
fn test_each_indicator_is_reported_separately() {
    let f = fortress_indicators(&json!({"tt_hit": 0.65, "quiet_scc": 0.49, "reset_rate": 0.05, "stagnation": 2.0})).unwrap();
    assert!(f.tt_hit && !f.quiet_scc && f.few_resets && !f.stagnant);
}

#[test]
fn test_missing_or_junk_telemetry_never_fires() {
    assert!(fortress_indicators(&json!(null)).is_none());
    assert!(fortress_indicators(&json!([1, 2])).is_none());
    let f = fortress_indicators(&json!({"tt_hit": "junk", "quiet_scc": null, "stagnation": -1})).unwrap();
    assert_eq!(f.count(), 0);
    assert!(!fortress_suspected(&json!({})));
}

/// Writes the king-walk fortress certificate for av2-closure's tests
/// (`crates/av2-closure/tests/fixtures/king_walk.cert`).
#[test]
#[ignore]
fn dump_king_walk_fixture() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../av2-closure/tests/fixtures/king_walk.cert");
    std::fs::create_dir_all(std::path::Path::new(path).parent().unwrap()).unwrap();
    std::fs::write(path, &fx().walk_text).unwrap();
}
