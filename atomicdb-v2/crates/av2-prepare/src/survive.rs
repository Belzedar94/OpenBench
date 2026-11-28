//! SOL-3.1..SOL-3.3, SOL-3.5: SURVIVE50 certificates (`atomicdb/survive.py`).
//!
//! A survival certificate refutes the boolean goal WHITE_WIN (Black holds a
//! strategy that outlasts the fifty-move counter); it is never a closure
//! (SOL-3.4).  Line by line the reference verifier `survive.verify_certificate`,
//! with its stable rejection codes and messages, and its movegen budget counted
//! in the same currency (`legal_moves` 1, `advance` 1, `canonical` 2 when the
//! FEN declares en passant, `terminal_status` 3).
//!
//! Outside FENs: the states are validated before the movegen sees them (a
//! state the library refuses is `state-not-canonical`); the header's root is
//! only ever canonicalised (the movegen sees its first four fields when it
//! declares en passant, after validation; an invalid one keeps its square, as
//! v1's `except Exception: return True`).  v1 hands both to pyffish as they
//! are; the answers can only differ on FENs the library calls invalid.
//!
//! Routing (SOL-3.3): v1 runs a native C++ build of the same checks above
//! `NATIVE_VERIFIER_STATE_THRESHOLD` declared states when the binary is
//! present, with a 120 s wall-clock timeout.  v2's verifier *is* native code,
//! so it always runs this one; [`verify_certificate_auto`] keeps v1's routing
//! only for the report's `verifier` label, and drops the timeout (D1: the
//! movegen budget is the bound).  The native tool's messages differ from the
//! reference's in places (its budget message has no count); v2 always
//! answers with the reference's.

use crate::py;
use crate::rejection::Rejection;
use crate::solve::{Header, fifty_move_counter, parse_header_with};
use av2_chess::{CANONICAL_VERSION, FIFTY_MOVE_PLIES, RULESET_ID, canonical_fen, pf};
use av2_model::Status;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// `survive.CERTIFICATE_FORMAT`.
pub const CERTIFICATE_FORMAT: &str = "atomic-survival-threshold-v1";
/// `survive.REPETITION_MODE`.
pub const REPETITION_MODE: &str = "NO_REPETITION_SHORTCUTS";
/// `survive.TERMINAL_PRECEDENCE_ID`.
pub const TERMINAL_PRECEDENCE_ID: &str = "terminal-before-clock/1";
pub const TAU_MIN: i128 = 0;
pub const TAU_MAX: i128 = FIFTY_MOVE_PLIES as i128;
pub const MAX_STATES: usize = 20_000;
pub const MAX_EDGES: u64 = 200_000;
pub const MAX_FANOUT: usize = 256;
pub const MAX_POSITIONS: u64 = 200_000;
/// `survive.NATIVE_VERIFIER_STATE_THRESHOLD`.
pub const NATIVE_VERIFIER_STATE_THRESHOLD: i128 = 100;
/// `survive.STAGE_BUDGETS` (SOL-3.5).
pub const STAGE_BUDGETS: [(&str, u64); 5] =
    [("F0", 2_000_000), ("F1", 5_000_000), ("F2", 20_000_000), ("F3", 50_000_000), ("F4", 100_000_000)];

fn fail(code: &str, message: impl Into<String>) -> Rejection {
    Rejection::coded(code, message)
}

/// The limits (`verify_certificate`'s keyword arguments).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurvivalLimits {
    pub max_states: usize,
    pub max_edges: u64,
    pub max_fanout: usize,
    pub max_positions: u64,
}

impl Default for SurvivalLimits {
    fn default() -> Self {
        SurvivalLimits { max_states: MAX_STATES, max_edges: MAX_EDGES, max_fanout: MAX_FANOUT, max_positions: MAX_POSITIONS }
    }
}

/// The verification report (`SurvivalReport`), keys in v1's order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurvivalReport {
    pub result: String,
    pub root: String,
    pub entry_clock: i128,
    pub root_tau: i128,
    pub states: u64,
    pub edges: u64,
    pub reachable: u64,
    pub zeroing_edges: u64,
    pub terminal_exits: u64,
    pub max_tau: i128,
    pub positions: u64,
    /// `verifier` (`verify_certificate_auto` only): `native` or `reference`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verifier: Option<String>,
    /// `native_unavailable` (reference route of `verify_certificate_auto`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_unavailable: Option<bool>,
}

/// `_Movegen`: the library behind a counter.
struct Movegen {
    budget: u64,
    spent: u64,
}

impl Movegen {
    fn charge(&mut self, n: u64) -> Result<(), Rejection> {
        self.spent += n;
        if self.spent > self.budget {
            return Err(fail("budget-exceeded", format!("certificate exceeds the move generator budget ({} positions)", self.budget)));
        }
        Ok(())
    }
    fn legal_moves(&mut self, fen: &str) -> Result<Vec<String>, Rejection> {
        self.charge(1)?;
        Ok(pf::legal_moves(fen)?)
    }
    fn advance(&mut self, fen: &str, uci: &str) -> Result<String, Rejection> {
        self.charge(1)?;
        Ok(pf::get_fen(fen, &[uci])?)
    }
    /// Charge for a canonicalisation (2 when the FEN declares en passant).
    fn charge_canonical(&mut self, fen: &str) -> Result<(), Rejection> {
        let parts = py::split(fen);
        if parts.len() >= 4 && parts[3] != "-" {
            self.charge(2)?;
        }
        Ok(())
    }
    fn terminal_status(&mut self, fen: &str) -> Result<Option<Status>, Rejection> {
        self.charge(3)?;
        Ok(av2_chess::terminal_status(fen)?)
    }
}

/// `logic.canonical_fen` of an outside FEN that the movegen must not see
/// unvalidated: the en-passant question goes to the library only when the
/// first four fields (with counters `0 1`) are a valid position; otherwise
/// the square is kept, which is what v1's `except Exception: return True`
/// does when pyffish raises.
pub(crate) fn safe_canonical(fen: &str) -> String {
    let parts: Vec<&str> = fen.split_whitespace().collect();
    if parts.len() >= 4 && parts[3] != "-" && pf::validate_fen(&format!("{} 0 1", parts[..4].join(" "))) != 1 {
        return format!("{} 0 1", parts[..4].join(" "));
    }
    canonical_fen(fen)
}

/// `survive.parse_header`.
pub fn parse_header(text: &str) -> Result<(Header, usize), Rejection> {
    parse_header_with(text, CERTIFICATE_FORMAT, &|code, m| fail(code, m))
}

/// `_check_header`: the root as written and the entry clock.
fn check_header(header: &Header, root_fen: Option<&str>) -> Result<(String, i128), Rejection> {
    if header.get("ruleset") != Some(RULESET_ID) {
        return Err(fail(
            "ruleset-mismatch",
            format!("certificate ruleset {} is not {}", py::repr_opt(header.get("ruleset")), py::repr(RULESET_ID)),
        ));
    }
    if header.get("repetition") != Some(REPETITION_MODE) {
        return Err(fail(
            "repetition-mismatch",
            format!("certificate repetition mode {} is not {}", py::repr_opt(header.get("repetition")), py::repr(REPETITION_MODE)),
        ));
    }
    if header.get("terminal_precedence") != Some(TERMINAL_PRECEDENCE_ID) {
        return Err(fail(
            "precedence-mismatch",
            format!(
                "certificate terminal precedence {} is not {}",
                py::repr_opt(header.get("terminal_precedence")),
                py::repr(TERMINAL_PRECEDENCE_ID)
            ),
        ));
    }
    if header.get("canonical") != Some(CANONICAL_VERSION.to_string().as_str()) {
        return Err(fail(
            "canonical-version-mismatch",
            format!("certificate canonical version {} is not {}", py::repr_opt(header.get("canonical")), CANONICAL_VERSION),
        ));
    }
    let cert_root = match header.get("root") {
        Some(r) if !r.is_empty() => r.to_string(),
        _ => return Err(fail("root-missing", "certificate has no root position")),
    };
    if let Some(expected) = root_fen
        && safe_canonical(&cert_root) != canonical_fen(expected)
    {
        return Err(fail("root-mismatch", "certificate refutes a different position"));
    }
    let Some(declared) = header.get("entry_clock") else { return Err(fail("entry-clock-missing", "certificate has no entry clock")) };
    let Some(entry_clock) = py::int(declared) else { return Err(fail("entry-clock-malformed", "certificate entry clock is malformed")) };
    if !(0..=TAU_MAX).contains(&entry_clock) {
        return Err(fail("entry-clock-range", "certificate entry clock is out of range"));
    }
    let actual = fifty_move_counter(root_fen.unwrap_or(&cert_root));
    if entry_clock != actual.min(TAU_MAX) {
        return Err(fail(
            "entry-clock-mismatch",
            format!("certificate entry clock {entry_clock} does not match the root position's halfmove counter {actual}"),
        ));
    }
    Ok((cert_root, entry_clock))
}

struct Body {
    /// `(tau, canonical fen)` per state id.
    states: Vec<(i128, String)>,
    by_fen: HashMap<String, usize>,
    white: BTreeMap<usize, Vec<(String, String)>>,
    black: BTreeMap<usize, (String, String)>,
    edges: u64,
}

/// `_parse_body`.
fn parse_body(lines: &[&str], start: usize, limits: &SurvivalLimits) -> Result<Body, Rejection> {
    let mut b = Body { states: Vec::new(), by_fen: HashMap::new(), white: BTreeMap::new(), black: BTreeMap::new(), edges: 0 };
    let mut seen_edge = false;
    for raw in lines.iter().skip(start) {
        let line = py::strip(raw);
        if line.is_empty() {
            continue;
        }
        let (kind, rest) = py::partition_space(line);
        match kind {
            "S" => {
                if seen_edge {
                    return Err(fail("state-after-edge", "a state is declared after an edge"));
                }
                let parts: Vec<&str> = rest.splitn(3, ' ').collect();
                let malformed = || fail("state-record-malformed", format!("malformed state record: {}", py::repr(line)));
                if parts.len() != 3 {
                    return Err(malformed());
                }
                let (Some(state_id), Some(tau)) = (py::int(parts[0]), py::int(parts[1])) else { return Err(malformed()) };
                if state_id != b.states.len() as i128 {
                    return Err(fail("state-id-gap", "state identifiers must run from 0 without gaps"));
                }
                if b.states.len() >= limits.max_states {
                    return Err(fail("state-limit", "certificate exceeds the state limit"));
                }
                if !(TAU_MIN..=TAU_MAX).contains(&tau) {
                    return Err(fail("tau-range", format!("state {state_id} has tau {tau} outside [0, {TAU_MAX}]")));
                }
                let fen = py::strip(parts[2]).to_string();
                if let Some(&other) = b.by_fen.get(&fen) {
                    return Err(fail("state-duplicate", format!("state {state_id} repeats the position of state {other}")));
                }
                b.by_fen.insert(fen.clone(), b.states.len());
                b.states.push((tau, fen));
            }
            "W" | "B" => {
                seen_edge = true;
                let parts = py::split(rest);
                let malformed = || fail("edge-record-malformed", format!("malformed edge record: {}", py::repr(line)));
                if parts.len() != 3 {
                    return Err(malformed());
                }
                let Some(state_id) = py::int(parts[0]) else { return Err(malformed()) };
                if !(0..b.states.len() as i128).contains(&state_id) {
                    return Err(fail("edge-unknown-state", format!("edge cites unknown state {state_id}")));
                }
                let id = state_id as usize;
                b.edges += 1;
                if b.edges > limits.max_edges {
                    return Err(fail("edge-limit", "certificate exceeds the edge limit"));
                }
                let entry = (parts[1].to_string(), parts[2].to_string());
                if kind == "W" {
                    let bucket = b.white.entry(id).or_default();
                    if bucket.len() >= limits.max_fanout {
                        return Err(fail("fanout-limit", "a White state exceeds the fan-out limit"));
                    }
                    bucket.push(entry);
                } else {
                    if b.black.contains_key(&id) {
                        return Err(fail("black-reply-duplicate", format!("state {id} has more than one Black reply")));
                    }
                    b.black.insert(id, entry);
                }
            }
            _ => return Err(fail("record-kind-unknown", format!("unknown record kind {}", py::repr(kind)))),
        }
    }
    Ok(b)
}

/// `_resolve`: `#id` to a state index, `T` to `None`.
fn resolve(target: &str, states: usize) -> Result<Option<usize>, Rejection> {
    if target == "T" {
        return Ok(None);
    }
    let malformed = || fail("edge-target-malformed", format!("malformed edge target {}", py::repr(target)));
    let Some(rest) = target.strip_prefix('#') else { return Err(malformed()) };
    let Some(index) = py::int(rest) else { return Err(malformed()) };
    if !(0..states as i128).contains(&index) {
        return Err(fail("edge-target-unknown", format!("edge target #{index} is not a state")));
    }
    Ok(Some(index as usize))
}

/// `survive.verify_certificate(text, root_fen, ...)`: the reference verifier.
pub fn verify_certificate(text: &str, root_fen: Option<&str>, limits: SurvivalLimits) -> Result<SurvivalReport, Rejection> {
    let (header, start) = parse_header(text)?;
    let (cert_root, entry_clock) = check_header(&header, root_fen)?;
    let lines: Vec<&str> = text.split('\n').collect();
    let body = parse_body(&lines, start, &limits)?;
    let Body { states, by_fen, white, black, edges } = body;

    if states.is_empty() {
        return Err(fail("states-empty", "certificate has no states"));
    }
    for (name, value) in [("states", states.len() as i128), ("edges", edges as i128)] {
        let Some(declared) = header.get(name) else { continue };
        let Some(expected) = py::int(declared) else {
            return Err(fail("count-malformed", format!("certificate {name} count is malformed")));
        };
        if expected != value {
            return Err(fail("count-mismatch", format!("certificate declares {expected} {name} but carries {value}")));
        }
    }

    let mut movegen = Movegen { budget: limits.max_positions, spent: 0 };
    let (mut zeroing_edges, mut terminal_exits) = (0u64, 0u64);

    // Pass one: the states in isolation.
    let mut plan: Vec<Vec<(String, String)>> = Vec::with_capacity(states.len());
    for (state_id, (_, fen)) in states.iter().enumerate() {
        movegen.charge_canonical(fen)?;
        if pf::validate_fen(fen) != 1 || canonical_fen(fen) != *fen {
            return Err(fail("state-not-canonical", format!("state {state_id} is not in canonical form: {fen}")));
        }
        if let Some(status) = movegen.terminal_status(fen)? {
            return Err(fail("state-terminal", format!("state {state_id} is already terminal ({}): {fen}", status.v1())));
        }
        let white_to_move = py::split(fen).get(1) == Some(&"w");
        let legal = movegen.legal_moves(fen)?;
        if white_to_move {
            if black.contains_key(&state_id) {
                return Err(fail("white-state-has-black-reply", format!("state {state_id} has a Black reply but White is to move")));
            }
            let listed = white.get(&state_id).cloned().unwrap_or_default();
            let moves: Vec<&str> = listed.iter().map(|(m, _)| m.as_str()).collect();
            let set: BTreeSet<&str> = moves.iter().copied().collect();
            if set.len() != moves.len() {
                return Err(fail("white-move-duplicate", format!("state {state_id} repeats a White move")));
            }
            let legal_set: BTreeSet<&str> = legal.iter().map(String::as_str).collect();
            if set != legal_set {
                let missing: Vec<String> = legal_set.difference(&set).map(|s| s.to_string()).collect();
                let extra: Vec<String> = set.difference(&legal_set).map(|s| s.to_string()).collect();
                return Err(fail(
                    "white-coverage-mismatch",
                    format!(
                        "state {state_id} does not cover exactly the legal White moves (missing={}, extra={})",
                        py::repr_list(&missing),
                        py::repr_list(&extra)
                    ),
                ));
            }
            plan.push(listed);
        } else {
            if white.contains_key(&state_id) {
                return Err(fail("black-state-has-white-moves", format!("state {state_id} has White moves but Black is to move")));
            }
            let Some((mv, target)) = black.get(&state_id) else {
                return Err(fail("black-reply-missing", format!("state {state_id} has no Black reply")));
            };
            if !legal.iter().any(|m| m == mv) {
                return Err(fail("black-reply-illegal", format!("state {state_id} selects illegal reply {}", py::repr(mv))));
            }
            plan.push(vec![(mv.clone(), target.clone())]);
        }
    }

    // Pass two: the edges and the two local inequalities.
    for (state_id, outgoing) in plan.iter().enumerate() {
        let (tau, fen) = &states[state_id];
        for (mv, target) in outgoing {
            let child = movegen.advance(fen, mv)?;
            let zeroing = fifty_move_counter(&child) == 0;
            match resolve(target, states.len())? {
                None => {
                    let status = movegen.terminal_status(&child)?;
                    match status {
                        None => {
                            return Err(fail(
                                "terminal-claim-but-game-continues",
                                format!("state {state_id}: move {mv} is declared terminal but the game continues"),
                            ));
                        }
                        Some(Status::WhiteWin) => {
                            return Err(fail("terminal-reaches-white-win", format!("state {state_id}: move {mv} reaches a White win")));
                        }
                        Some(_) => {}
                    }
                    terminal_exits += 1;
                    zeroing_edges += zeroing as u64;
                }
                Some(index) => {
                    movegen.charge_canonical(&child)?;
                    let child_canonical = canonical_fen(&child);
                    if states[index].1 != child_canonical {
                        return Err(fail(
                            "edge-lands-elsewhere",
                            format!("state {state_id}: move {mv} lands on {child_canonical} but claims state {index}"),
                        ));
                    }
                    let child_tau = states[index].0;
                    if zeroing {
                        if child_tau != 0 {
                            return Err(fail(
                                "reset-into-nonzero-tau",
                                format!("state {state_id}: zeroing move {mv} enters state {index} with tau {child_tau}, not 0"),
                            ));
                        }
                        zeroing_edges += 1;
                    } else if child_tau > tau + 1 {
                        return Err(fail(
                            "quiet-tau-inequality",
                            format!(
                                "state {state_id} (tau {tau}): quiet move {mv} enters state {index} with tau {child_tau} > {}",
                                tau + 1
                            ),
                        ));
                    }
                }
            }
        }
    }

    let root_canonical = safe_canonical(&cert_root);
    let Some(&root_id) = by_fen.get(&root_canonical) else {
        return Err(fail("root-not-a-state", "the root position is not among the states"));
    };
    let root_tau = states[root_id].0;
    if root_tau > entry_clock {
        return Err(fail(
            "root-tau-above-clock",
            format!("certificate proves survival only from clock {root_tau}, but the root enters at {entry_clock}"),
        ));
    }

    let mut reached: BTreeSet<usize> = BTreeSet::from([root_id]);
    let mut stack = vec![root_id];
    while let Some(current) = stack.pop() {
        let out: Vec<&(String, String)> = match white.get(&current) {
            Some(v) if !v.is_empty() => v.iter().collect(),
            _ => black.get(&current).into_iter().collect(),
        };
        for (_, target) in out {
            if let Some(index) = resolve(target, states.len())?
                && reached.insert(index)
            {
                stack.push(index);
            }
        }
    }

    Ok(SurvivalReport {
        result: "DISPROVED_WHITE_WIN".to_string(),
        root: cert_root,
        entry_clock,
        root_tau,
        states: states.len() as u64,
        edges,
        reachable: reached.len() as u64,
        zeroing_edges,
        terminal_exits,
        max_tau: states.iter().map(|(t, _)| *t).max().unwrap_or(0),
        positions: movegen.spent,
        verifier: None,
        native_unavailable: None,
    })
}

/// `declared_states`: the header's state count, for routing only (0 when
/// unreadable).
pub fn declared_states(text: &str) -> i128 {
    match parse_header(text) {
        Ok((h, _)) => match h.get("states") {
            None => 0,
            Some(v) => py::int(v).unwrap_or(0),
        },
        Err(_) => 0,
    }
}

/// `verify_certificate_auto`: v1's routing decides the label; the check is
/// always the reference (see the module doc).  `native_present` is whether
/// v1's native binary would be found (`tools/survive50-verify`).
pub fn verify_certificate_auto(
    text: &str,
    root_fen: Option<&str>,
    native_present: bool,
    limits: SurvivalLimits,
) -> Result<SurvivalReport, Rejection> {
    let native = native_present && declared_states(text) >= NATIVE_VERIFIER_STATE_THRESHOLD;
    let mut report = verify_certificate(text, root_fen, limits)?;
    if native {
        report.verifier = Some("native".into());
    } else {
        report.verifier = Some("reference".into());
        report.native_unavailable = Some(!native_present);
    }
    Ok(report)
}

// ---------------------------------------------------------------- SOL-3.5

pub const FORTRESS_TT_HIT: f64 = 0.65;
pub const FORTRESS_QUIET_SCC: f64 = 0.50;
pub const FORTRESS_RESET_MAX: f64 = 0.05;
pub const FORTRESS_STAGNATION_MAX: f64 = 2.0;
pub const FORTRESS_INDICATORS_REQUIRED: usize = 3;
/// The keys as stored (the submit view strips the `fortress_` prefix).
pub const TELEMETRY_KEYS: [&str; 4] = ["tt_hit", "quiet_scc", "reset_rate", "stagnation"];

/// Which of the four indicators fired (`fortress_indicators`); `None` when
/// the telemetry is not an object (v1 returns `{}`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct FortressIndicators {
    pub tt_hit: bool,
    pub quiet_scc: bool,
    pub few_resets: bool,
    pub stagnant: bool,
}

impl FortressIndicators {
    pub fn count(&self) -> usize {
        [self.tt_hit, self.quiet_scc, self.few_resets, self.stagnant].iter().filter(|&&b| b).count()
    }
}

/// Python's `float(x)` on a JSON value: numbers, booleans, numeric strings.
fn py_float(v: Option<&serde_json::Value>) -> Option<f64> {
    use serde_json::Value;
    match v? {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::String(s) => {
            let t = py::strip(s).to_ascii_lowercase().replace('_', "");
            match t.as_str() {
                "nan" | "+nan" | "-nan" => Some(f64::NAN),
                "inf" | "+inf" | "infinity" | "+infinity" => Some(f64::INFINITY),
                "-inf" | "-infinity" => Some(f64::NEG_INFINITY),
                _ => t.parse::<f64>().ok(),
            }
        }
        _ => None,
    }
}

/// `fortress_indicators(telemetry)`.
pub fn fortress_indicators(telemetry: &serde_json::Value) -> Option<FortressIndicators> {
    let obj = telemetry.as_object()?;
    let n = |k: &str| py_float(obj.get(k));
    let (tt, scc, reset, stag) = (n("tt_hit"), n("quiet_scc"), n("reset_rate"), n("stagnation"));
    Some(FortressIndicators {
        tt_hit: tt.is_some_and(|v| v >= FORTRESS_TT_HIT),
        quiet_scc: scc.is_some_and(|v| v >= FORTRESS_QUIET_SCC),
        few_resets: reset.is_some_and(|v| v <= FORTRESS_RESET_MAX),
        stagnant: stag.is_some_and(|v| 0.0 < v && v < FORTRESS_STAGNATION_MAX),
    })
}

/// `fortress_suspected`: three of four.  Scheduling only.
pub fn fortress_suspected(telemetry: &serde_json::Value) -> bool {
    fortress_indicators(telemetry).map(|f| f.count()).unwrap_or(0) >= FORTRESS_INDICATORS_REQUIRED
}
