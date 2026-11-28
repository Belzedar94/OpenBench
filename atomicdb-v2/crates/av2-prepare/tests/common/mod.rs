//! Fixture builders shared by the tests: v1's `test_survive.py` helpers
//! (`_expand`, `_thresholds`, `_emit`, `_rewrite`, `_renumber`, `_drop_line`,
//! `_append`) and the fixed SOLVE certificates of `test_solve.py`.
#![allow(dead_code)]

use av2_chess::{CANONICAL_VERSION, RULESET_ID, canonical_fen, legal_moves, pf, terminal_status};
use av2_model::Status;
use av2_prepare::survive;
use std::collections::{BTreeMap, HashMap};

pub const MATE_IN_ONE_FEN: &str = "7k/6p1/8/8/8/8/8/Q3K3 w - - 0 1";
pub const MATE_IN_ONE_CERT: &str = "# atomicdb-proof/1
ruleset atomic-fide-claim-v1
goal WHITE_WIN
root 7k/6p1/8/8/8/8/8/Q3K3 w - - 0 1
nodes 2
---
O a1g7
T explosion
";

pub const DEEP_FEN: &str = "r6k/6pp/8/8/8/8/6PP/3QK2R w K - 0 1";
pub const DEEP_CERT: &str = "# atomicdb-proof/1
ruleset atomic-fide-claim-v1
goal WHITE_WIN
root r6k/6pp/8/8/8/8/6PP/3QK2R w K - 0 1
nodes 40
---
O d1d8
A 1 a8d8
O h1f1
A 5 g7g6 h7h6 g7g5 h7h5 h8g8
O f1f8
A 1 h8g7
O f8f7
A 3 g7h8 g7g8 g7h6
O f7h7
T explosion
O f7h7
T explosion
O f7h7
T explosion
O f1f8
A 1 h8h7
O f8h8
A 1 h7g6
O h8h6
T explosion
O f1f8
A 1 h8g7
O f8f7
A 4 g7h8 g7g8 g7h6 g7g6
O f7h7
T explosion
O f7h7
T explosion
O f7h7
T explosion
O f7h7
T explosion
O f1f8
A 1 h8h7
O f8h8
A 1 h7g6
O h8h5
T explosion
O f1f8
T mate
";

pub const KING_WALK_ROOT: &str = "6r1/k7/8/8/8/8/8/7K w - - 0 1";
pub const PAWN_RESET_ROOT: &str = "6r1/k7/1p6/8/1P6/8/8/7K w - - 0 1";
pub const MATE_IN_ONE: &str = "7k/6p1/8/8/8/8/8/Q3K3 w - - 0 1";
pub const STALEMATE: &str = "k7/1R6/8/8/8/6K1/8/8 b - - 0 1";
pub const KING_GONE: &str = "8/8/8/8/8/8/5K2/8 b - - 0 1";

/// `(move, target, zeroing)`.
pub type Out = (String, String, bool);

pub struct Region {
    pub fens: Vec<String>,
    pub white: BTreeMap<usize, Vec<Out>>,
    pub black: BTreeMap<usize, Out>,
}

/// `_shuffle_policy`.
pub fn shuffle_policy(fen: &str, moves: &[String]) -> String {
    for c in ["a7b7", "b7a7"] {
        if moves.iter().any(|m| m == c) {
            return c.to_string();
        }
    }
    panic!("no policy move available at {fen}");
}

/// `_with_clock`.
pub fn with_clock(fen: &str, clock: u32) -> String {
    let mut parts: Vec<String> = fen.split_whitespace().map(str::to_string).collect();
    parts[4] = clock.to_string();
    parts.join(" ")
}

/// `_expand(root, policy)`: every legal White move, one Black reply.
pub fn expand(root: &str, policy: &dyn Fn(&str, &[String]) -> String) -> Region {
    let mut fens = vec![canonical_fen(root)];
    let mut ids: HashMap<String, usize> = HashMap::from([(fens[0].clone(), 0)]);
    let (mut white, mut black) = (BTreeMap::new(), BTreeMap::new());
    let mut queue = vec![0usize];
    while let Some(state) = queue.pop() {
        let fen = fens[state].clone();
        let white_to_move = fen.split(' ').nth(1) == Some("w");
        let moves = legal_moves(&fen).unwrap();
        let chosen = if white_to_move { moves.clone() } else { vec![policy(&fen, &moves)] };
        let mut outgoing = Vec::new();
        for mv in chosen {
            let child = pf::get_fen(&fen, &[&mv]).unwrap();
            let zeroing = child.split(' ').nth(4) == Some("0");
            if let Some(st) = terminal_status(&child).unwrap() {
                assert_ne!(st, Status::WhiteWin, "{fen} loses to {mv}");
                outgoing.push((mv, "T".to_string(), zeroing));
                continue;
            }
            let key = canonical_fen(&child);
            let id = *ids.entry(key.clone()).or_insert_with(|| {
                fens.push(key);
                queue.push(fens.len() - 1);
                fens.len() - 1
            });
            outgoing.push((mv, format!("#{id}"), zeroing));
        }
        if white_to_move {
            white.insert(state, outgoing);
        } else {
            black.insert(state, outgoing.remove(0));
        }
    }
    Region { fens, white, black }
}

/// `_thresholds`: the tau fixed point.
pub fn thresholds(r: &Region) -> Vec<u32> {
    let max = survive::TAU_MAX as u32;
    let mut tau = vec![max; r.fens.len()];
    let mut changed = true;
    while changed {
        changed = false;
        for s in 0..r.fens.len() {
            let (outgoing, is_white): (Vec<&Out>, bool) = match r.white.get(&s) {
                Some(v) => (v.iter().collect(), true),
                None => (vec![&r.black[&s]], false),
            };
            let needs: Vec<u32> = outgoing
                .iter()
                .map(|(_, target, zeroing)| {
                    if target == "T" {
                        return 0;
                    }
                    let child = tau[target[1..].parse::<usize>().unwrap()];
                    if *zeroing { if child == 0 { 0 } else { max } } else { (child.saturating_sub(1)).min(max) }
                })
                .collect();
            let value = if is_white { *needs.iter().max().unwrap() } else { *needs.iter().min().unwrap() }.min(max);
            if value < tau[s] {
                tau[s] = value;
                changed = true;
            }
        }
    }
    tau
}

/// `_emit`.
pub fn emit(root_fen: &str, entry_clock: u32, r: &Region, tau: &[u32]) -> String {
    let total = r.white.values().map(|v| v.len()).sum::<usize>() + r.black.len();
    let mut lines = vec![
        format!("# {}", survive::CERTIFICATE_FORMAT),
        format!("ruleset {RULESET_ID}"),
        format!("canonical {CANONICAL_VERSION}"),
        format!("repetition {}", survive::REPETITION_MODE),
        format!("terminal_precedence {}", survive::TERMINAL_PRECEDENCE_ID),
        format!("root {root_fen}"),
        format!("entry_clock {entry_clock}"),
        format!("states {}", r.fens.len()),
        format!("edges {total}"),
        "---".to_string(),
    ];
    for (i, fen) in r.fens.iter().enumerate() {
        lines.push(format!("S {i} {} {fen}", tau[i]));
    }
    for (s, edges) in &r.white {
        for (m, t, _) in edges {
            lines.push(format!("W {s} {m} {t}"));
        }
    }
    for (s, (m, t, _)) in &r.black {
        lines.push(format!("B {s} {m} {t}"));
    }
    lines.join("\n") + "\n"
}

/// `_rewrite` (first occurrence).
pub fn rewrite(text: &str, old: &str, new: &str) -> String {
    assert!(text.contains(old), "fixture does not contain {old:?}");
    text.replacen(old, new, 1)
}

/// `_renumber`.
pub fn renumber(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let states = lines.iter().filter(|l| l.starts_with("S ")).count();
    let edges = lines.iter().filter(|l| l.starts_with("W ") || l.starts_with("B ")).count();
    lines
        .iter()
        .map(|l| {
            if l.starts_with("states ") {
                format!("states {states}")
            } else if l.starts_with("edges ") {
                format!("edges {edges}")
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `_drop_line`.
pub fn drop_line(text: &str, prefix: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let kept: Vec<&str> = lines.iter().copied().filter(|l| !l.starts_with(prefix)).collect();
    assert!(kept.len() < lines.len(), "no line starts with {prefix:?}");
    renumber(&kept.join("\n"))
}

/// `_append`.
pub fn append(text: &str, line: &str) -> String {
    renumber(&format!("{text}{line}\n"))
}

pub struct Fixtures {
    pub walk: Region,
    pub walk_tau: Vec<u32>,
    pub walk_text: String,
    pub reset: Region,
    pub reset_tau: Vec<u32>,
    pub reset_text: String,
}

pub fn fixtures() -> Fixtures {
    let walk = expand(KING_WALK_ROOT, &shuffle_policy);
    let walk_tau = thresholds(&walk);
    let walk_text = emit(KING_WALK_ROOT, 0, &walk, &walk_tau);
    let reset = expand(PAWN_RESET_ROOT, &shuffle_policy);
    let reset_tau = thresholds(&reset);
    let reset_text = emit(PAWN_RESET_ROOT, 0, &reset, &reset_tau);
    Fixtures { walk, walk_tau, walk_text, reset, reset_tau, reset_text }
}

/// The header of a one-state certificate on `root` (the mate-in-one and
/// stalemate fixtures).
pub fn one_state_header(root: &str) -> Vec<String> {
    vec![
        format!("# {}", survive::CERTIFICATE_FORMAT),
        format!("ruleset {RULESET_ID}"),
        format!("canonical {CANONICAL_VERSION}"),
        format!("repetition {}", survive::REPETITION_MODE),
        format!("terminal_precedence {}", survive::TERMINAL_PRECEDENCE_ID),
        format!("root {root}"),
        "entry_clock 0".to_string(),
        "---".to_string(),
        format!("S 0 0 {}", canonical_fen(root)),
    ]
}

/// `corruption_corpus()` of `test_survive.py`: `(name, text, root, code)`,
/// `code` `None` for the cases that must be accepted.
pub fn corruption_corpus() -> Vec<(String, String, Option<String>, Option<&'static str>)> {
    let f = fixtures();
    let walk = &f.walk_text;
    let reset = &f.reset_text;
    let mut cases = Vec::new();
    let mut add = |name: &str, text: String, code: Option<&'static str>, root: Option<&str>| {
        cases.push((name.to_string(), text, root.map(str::to_string), code));
    };
    let first_white = *f.walk.white.keys().next().unwrap();
    let (first_move, first_target, _) = f.walk.white[&first_white][0].clone();
    let (&black_state, (black_move, black_target, _)) = f.walk.black.iter().next().unwrap();
    let raised = vec![50u32; f.walk.fens.len()];
    let mut climbing = raised.clone();
    climbing[1] = 51;
    let (_push_state, _push_move, push_target) = f
        .reset
        .white
        .iter()
        .flat_map(|(s, edges)| edges.iter().filter(|e| e.2).map(move |e| (*s, e.0.clone(), e.1.clone())))
        .next()
        .unwrap();
    let mate_fen = canonical_fen(MATE_IN_ONE);
    let mate_moves = legal_moves(&mate_fen).unwrap();
    let mate_header = one_state_header(MATE_IN_ONE);

    add("accept: the king-walk fortress", walk.clone(), None, Some(KING_WALK_ROOT));
    add("accept: a region whose White moves reset", reset.clone(), None, Some(PAWN_RESET_ROOT));
    add("accept: at the threshold", emit(&with_clock(KING_WALK_ROOT, 50), 50, &f.walk, &raised), None, None);
    add("accept: a quiet edge climbing by exactly one", emit(&with_clock(KING_WALK_ROOT, 51), 51, &f.walk, &climbing), None, None);
    add(
        "reject: one ply below the threshold",
        emit(&with_clock(KING_WALK_ROOT, 49), 49, &f.walk, &raised),
        Some("root-tau-above-clock"),
        None,
    );
    add(
        "reject: entry clock is not the root counter",
        rewrite(walk, "entry_clock 0", "entry_clock 40"),
        Some("entry-clock-mismatch"),
        None,
    );
    add("reject: tau out of range", rewrite(walk, "S 0 0 ", "S 0 101 "), Some("tau-range"), None);
    add(
        "reject: an omitted White move",
        drop_line(walk, &format!("W {first_white} {first_move} {first_target}")),
        Some("white-coverage-mismatch"),
        None,
    );
    add("reject: an invented White move", append(walk, &format!("W {first_white} a1a2 T")), Some("white-coverage-mismatch"), None);
    add(
        "reject: a repeated White move",
        append(walk, &format!("W {first_white} {first_move} {first_target}")),
        Some("white-move-duplicate"),
        None,
    );
    add(
        "reject: a Black reply at a White state",
        append(walk, &format!("B {first_white} a1a2 T")),
        Some("white-state-has-black-reply"),
        None,
    );
    add(
        "reject: a missing Black reply",
        drop_line(walk, &format!("B {black_state} {black_move} {black_target}")),
        Some("black-reply-missing"),
        None,
    );
    add(
        "reject: a doubled Black reply",
        append(walk, &format!("B {black_state} {black_move} {black_target}")),
        Some("black-reply-duplicate"),
        None,
    );
    add(
        "reject: an illegal Black reply",
        rewrite(walk, &format!("B {black_state} {black_move} {black_target}"), &format!("B {black_state} h7h6 {black_target}")),
        Some("black-reply-illegal"),
        None,
    );
    let victim: usize = push_target[1..].parse().unwrap();
    add(
        "reject: a reset into a child that is not certified at tau 0",
        rewrite(reset, &format!("S {victim} 0 "), &format!("S {victim} 1 ")),
        Some("reset-into-nonzero-tau"),
        None,
    );
    add("reject: a quiet edge breaking the inequality", rewrite(walk, "S 1 0 ", "S 1 2 "), Some("quiet-tau-inequality"), None);
    let other = if first_target != "#2" { "#2" } else { "#3" };
    add(
        "reject: an edge landing on a different position",
        rewrite(walk, &format!("W {first_white} {first_move} {first_target}"), &format!("W {first_white} {first_move} {other}")),
        Some("edge-lands-elsewhere"),
        None,
    );
    let mut lines = mate_header.clone();
    lines.push("W 0 a1g7 T".into());
    lines.extend(mate_moves.iter().filter(|m| *m != "a1g7").map(|m| format!("W 0 {m} T")));
    add("reject: a move reaching a White win", lines.join("\n") + "\n", Some("terminal-reaches-white-win"), None);
    let mut lines = mate_header.clone();
    lines.extend(mate_moves.iter().filter(|m| *m != "a1g7").map(|m| format!("W 0 {m} T")));
    add("reject: the same lost position with the mate omitted", lines.join("\n") + "\n", Some("white-coverage-mismatch"), None);
    add("reject: a terminal state", one_state_header(STALEMATE).join("\n") + "\n", Some("state-terminal"), None);
    add(
        "reject: a terminal claim where the game continues",
        rewrite(walk, &format!("W {first_white} {first_move} {first_target}"), &format!("W {first_white} {first_move} T")),
        Some("terminal-claim-but-game-continues"),
        None,
    );
    add(
        "reject: a foreign ruleset",
        rewrite(walk, &format!("ruleset {RULESET_ID}"), "ruleset atomic-other-v1"),
        Some("ruleset-mismatch"),
        None,
    );
    add(
        "reject: a foreign repetition mode",
        rewrite(walk, &format!("repetition {}", survive::REPETITION_MODE), "repetition ALLOW_REPETITION"),
        Some("repetition-mismatch"),
        None,
    );
    add(
        "reject: a foreign terminal precedence",
        rewrite(walk, &format!("terminal_precedence {}", survive::TERMINAL_PRECEDENCE_ID), "terminal_precedence clock-before-terminal/1"),
        Some("precedence-mismatch"),
        None,
    );
    add(
        "reject: a foreign canonical version",
        rewrite(walk, &format!("canonical {CANONICAL_VERSION}"), "canonical 1"),
        Some("canonical-version-mismatch"),
        None,
    );
    add(
        "reject: an unknown format",
        rewrite(walk, &format!("# {}", survive::CERTIFICATE_FORMAT), "# atomicdb-proof/1"),
        Some("format-unknown"),
        None,
    );
    add("reject: a certificate about another position", walk.clone(), Some("root-mismatch"), Some(PAWN_RESET_ROOT));
    add(
        "reject: a non-canonical state",
        rewrite(walk, &format!("S 1 0 {}", f.walk.fens[1]), &format!("S 1 0 {}", with_clock(&f.walk.fens[1], 7))),
        Some("state-not-canonical"),
        None,
    );
    add(
        "reject: a repeated state",
        rewrite(walk, &format!("S 1 0 {}", f.walk.fens[1]), &format!("S 1 0 {}", f.walk.fens[0])),
        Some("state-duplicate"),
        None,
    );
    add("reject: sparse state identifiers", rewrite(walk, "S 1 0 ", "S 4 0 "), Some("state-id-gap"), None);
    add(
        "reject: a root outside the states",
        rewrite(walk, &format!("root {KING_WALK_ROOT}"), &format!("root {STALEMATE}")),
        Some("root-not-a-state"),
        None,
    );
    add("reject: a declared state count that does not match", rewrite(walk, "states 14", "states 13"), Some("count-mismatch"), None);
    add("reject: a declared edge count that does not match", rewrite(walk, "edges 19", "edges 40"), Some("count-mismatch"), None);
    add("reject: an unknown record kind", append(walk, "X 0 nonsense"), Some("record-kind-unknown"), None);
    add("reject: a malformed state record", rewrite(walk, "S 1 0 ", "S 1 x "), Some("state-record-malformed"), None);
    add("reject: an edge citing an unknown state", append(walk, "W 99 a1a2 T"), Some("edge-unknown-state"), None);
    add("reject: an unterminated header", rewrite(walk, "\n---\n", "\n"), Some("header-unterminated"), None);
    add(
        "reject: a malformed edge target",
        rewrite(walk, &format!("W {first_white} {first_move} {first_target}"), &format!("W {first_white} {first_move} @9")),
        Some("edge-target-malformed"),
        None,
    );
    add("reject: a state declared after an edge", append(walk, &format!("S 14 0 {STALEMATE}")), Some("state-after-edge"), None);
    cases
}
