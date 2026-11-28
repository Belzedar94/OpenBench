//! SOLVE certificates (SOL-1.1 to SOL-1.4): `atomicdb/solve.py` line by
//! line.  A volunteer's `PROVED` becomes a fact only after the server has
//! replayed the whole strategy with the pinned movegen.  Pure; runs in the
//! preparers.
//!
//! ```text
//! # atomicdb-proof/1
//! ruleset atomic-fide-claim-v1
//! goal WHITE_WIN
//! root <fen>
//! nodes <count>
//! ---
//! T <reason>              terminal node that achieves the goal
//! O <move>                attacker to move plays <move>; its subtree follows
//! A <n> <m1> ... <mn>     defender to move has exactly these n legal moves
//! ```
//!
//! Messages are v1's byte for byte (they become the task's `reject_reason`):
//! Python's `str.strip`/`split`, `int()` (signs, underscores, any Unicode
//! decimal digit) and `repr()` are reproduced in [`crate::py`], and the gzip
//! reader follows `gzip.GzipFile` ([`crate::container`]).  Checked against v1's
//! own `solve.py` on 1,704 random and mutated certificates
//! (`tests/v1diff_certs.rs`): every answer identical.
//!
//! The one addition: the header's root is an outside FEN, so it goes through
//! `validate_fen` before the movegen sees it (stage-a contract); v1 hands it
//! to pyffish as it is.  A root the library calls invalid is refused with
//! [`INVALID_ROOT`]; with an expected root (every server call) a root whose
//! board, side or castling differ is "a different position" first, as in v1.

use crate::py;
use crate::rejection::Rejection;
use av2_chess::{self as chess, FIFTY_MOVE_PLIES, RULESET_ID, canonical_fen, pf};
use av2_model::Status;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};

pub const CERTIFICATE_FORMAT: &str = "atomicdb-proof/1";
pub const MAX_COMPRESSED_BYTES: usize = crate::container::MAX_COMPRESSED_BYTES;
pub const MAX_TEXT_BYTES: usize = crate::container::MAX_TEXT_BYTES;
pub const MAX_NODES: u64 = 2_000_000;
pub const MAX_DEPTH: usize = 512;
pub const MAX_FANOUT: usize = 256;
pub const MAX_HEADER_LINES: usize = 32;
/// `SOLVER_GOALS`.
pub const SOLVER_GOALS: [&str; 2] = ["WHITE_WIN", "BLACK_WIN"];
/// v2 only: the header's root is not a position the library accepts.
pub const INVALID_ROOT: &str = "certificate root is not a valid position";

/// `CertificateError`: the rejection reason v1 records (`str(error)`, or
/// `"<Type>: <msg>"` where v1 raises something else).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CertificateError(pub String);

impl std::fmt::Display for CertificateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for CertificateError {}

impl From<Rejection> for CertificateError {
    fn from(r: Rejection) -> Self {
        CertificateError(r.reason())
    }
}

fn err(message: impl Into<String>) -> Rejection {
    Rejection::new(message)
}

/// SOL-1.1 `compress`: gzip, level 6 (mtime 0: v1 stamps the time, which
/// nothing reads).
pub fn compress(text: &str) -> Vec<u8> {
    crate::container::compress(text.as_bytes())
}

/// SOL-1.1 `decompress`: bounded gunzip, UTF-8, v1's messages.
pub fn decompress(blob: Option<&[u8]>, max_bytes: usize) -> Result<String, CertificateError> {
    crate::container::decompress(blob, max_bytes).map_err(CertificateError::from)
}

/// SOL-1.4: what a verified certificate says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub goal: String,
    /// The root as written in the header, counters included.
    pub root: String,
    pub nodes: u64,
    pub depth: usize,
    pub worst_reversible_run: u64,
    /// `slack_from_run(worst_reversible_run)`: never `None`.
    pub clock_slack: u8,
}

/// An ordered header (`dict`: the first insertion keeps its place, the last
/// value wins).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Header(pub Vec<(String, String)>);

impl Header {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }
    fn set(&mut self, name: &str, value: &str) {
        match self.0.iter_mut().find(|(n, _)| n == name) {
            Some(e) => e.1 = value.to_string(),
            None => self.0.push((name.to_string(), value.to_string())),
        }
    }
}

/// The header parser both formats share; `fail(code, message)` builds the
/// rejection so that the survival format can attach its codes.
pub(crate) fn parse_header_with(text: &str, format: &str, fail: &dyn Fn(&str, String) -> Rejection) -> Result<(Header, usize), Rejection> {
    let lines: Vec<&str> = text.split('\n').collect();
    if py::strip(lines[0]) != format!("# {format}") {
        return Err(fail("format-unknown", "unknown certificate format".into()));
    }
    let mut header = Header::default();
    for (index, raw) in lines.iter().enumerate().take(lines.len().min(MAX_HEADER_LINES)).skip(1) {
        let line = py::strip(raw);
        if line == "---" {
            return Ok((header, index + 1));
        }
        if line.is_empty() {
            continue;
        }
        let (name, value) = py::partition_space(line);
        if name.is_empty() || value.is_empty() {
            return Err(fail("header-line-malformed", format!("malformed header line: {}", py::repr(line))));
        }
        header.set(name, py::strip(value));
    }
    Err(fail("header-unterminated", "certificate header is not terminated".into()))
}

/// SOL-1.2 `parse_header`: fields and the index the node stream starts at.
pub fn parse_header(text: &str, format: &str) -> Result<(HashMap<String, String>, usize), CertificateError> {
    let (h, start) = parse_header_with(text, format, &|_, m| Rejection::new(m))?;
    Ok((h.0.into_iter().collect(), start))
}

/// `_fifty_move_counter`: the halfmove field, 0 when absent or not an int.
pub fn fifty_move_counter(fen: &str) -> i128 {
    py::split(fen).get(4).and_then(|f| py::int(f)).unwrap_or(0)
}

/// `logic.terminal_status` on a position whose legal moves are known.
fn terminal_with(fen: &str, legal: &[String]) -> Result<Option<Status>, Rejection> {
    if !legal.is_empty() && !chess::immediate_end(fen)? {
        return Ok(None);
    }
    Ok(chess::terminal_status(fen)?)
}

/// The canonical form of an outside root FEN, compared with the expected
/// root when there is one (`canonical_fen(cert_root) != canonical_fen(root)`).
/// v1's canonical form keeps the first three fields as written, so a root
/// whose board, side or castling differ from the expected root's is "a
/// different position" before anything asks the movegen; only then is the
/// root validated and canonicalised.
fn checked_root(cert_root: &str, root_fen: Option<&str>) -> Result<String, Rejection> {
    let expected = root_fen.map(canonical_fen);
    if let Some(e) = &expected {
        let a: Vec<&str> = cert_root.split_whitespace().take(3).collect();
        let b: Vec<&str> = e.split_whitespace().take(3).collect();
        if a != b {
            return Err(err("certificate proves a different position"));
        }
    }
    if pf::validate_fen(cert_root) != 1 {
        return Err(err(INVALID_ROOT));
    }
    let canon = canonical_fen(cert_root);
    if let Some(e) = expected
        && canon != e
    {
        return Err(err("certificate proves a different position"));
    }
    Ok(canon)
}

fn stm_white(fen: &str) -> bool {
    py::split(fen).get(1) == Some(&"w")
}

/// `_advance`: the child with its counters, and its reversible run.
fn advance(fen: &str, uci: &str, run: u64) -> Result<(String, u64), Rejection> {
    let child = pf::get_fen(fen, &[uci])?;
    let zeroed = fifty_move_counter(&child) == 0;
    Ok((child, if zeroed { 0 } else { run + 1 }))
}

struct Node {
    fen: String,
    canon: String,
    run: u64,
    depth: usize,
}

/// SOL-1.2/1.3/1.4 `verify_certificate(text, root_fen, goal)`.
pub fn verify_certificate(text: &str, root_fen: Option<&str>, goal: Option<&str>) -> Result<Report, CertificateError> {
    verify_certificate_limits(text, root_fen, goal, MAX_NODES, MAX_DEPTH, MAX_FANOUT)
}

pub fn verify_certificate_limits(
    text: &str,
    root_fen: Option<&str>,
    goal: Option<&str>,
    max_nodes: u64,
    max_depth: usize,
    max_fanout: usize,
) -> Result<Report, CertificateError> {
    verify(text, root_fen, goal, max_nodes, max_depth, max_fanout).map_err(CertificateError::from)
}

/// The verifier, with the rejection as a [`Rejection`].
pub fn verify(
    text: &str,
    root_fen: Option<&str>,
    goal: Option<&str>,
    max_nodes: u64,
    max_depth: usize,
    max_fanout: usize,
) -> Result<Report, Rejection> {
    let (header, start) = parse_header_with(text, CERTIFICATE_FORMAT, &|_, m| Rejection::new(m))?;
    if header.get("ruleset") != Some(RULESET_ID) {
        return Err(err(format!("certificate ruleset {} is not {}", py::repr_opt(header.get("ruleset")), py::repr(RULESET_ID))));
    }
    let cert_goal = header.get("goal");
    let Some(cert_goal) = cert_goal.filter(|g| SOLVER_GOALS.contains(g)) else {
        return Err(err(format!("unknown goal {}", py::repr_opt(cert_goal))));
    };
    if let Some(g) = goal
        && cert_goal != g
    {
        return Err(err("certificate proves a different goal"));
    }
    let cert_root = match header.get("root") {
        Some(r) if !r.is_empty() => r.to_string(),
        _ => return Err(err("certificate has no root position")),
    };
    let root_canon = checked_root(&cert_root, root_fen)?;

    let attacker_white = cert_goal == "WHITE_WIN";
    let winner = Status::from_v1(cert_goal).unwrap();
    let lines: Vec<&str> = text.split('\n').skip(start).collect();
    let mut cursor = 0usize;
    let mut stack = vec![Node { fen: cert_root.clone(), canon: root_canon, run: 0, depth: 0 }];
    // DFS preorder: when a node of depth d is popped, the first d entries are
    // its ancestors (v1 carries the same set as a frozenset per node).
    let mut path: Vec<String> = Vec::new();
    let (mut nodes, mut deepest, mut worst_run) = (0u64, 0usize, 0u64);

    while let Some(node) = stack.pop() {
        deepest = deepest.max(node.depth);
        if node.depth > max_depth {
            return Err(err("certificate exceeds the depth limit"));
        }
        nodes += 1;
        if nodes > max_nodes {
            return Err(err("certificate exceeds the node limit"));
        }
        let line = loop {
            if cursor >= lines.len() {
                return Err(err("certificate ended before its tree did"));
            }
            let l = py::strip(lines[cursor]);
            cursor += 1;
            if !l.is_empty() {
                break l;
            }
        };
        let (kind, rest) = py::partition_space(line);
        let fen = &node.fen;
        path.truncate(node.depth);
        path.push(node.canon.clone());

        let legal = pf::legal_moves(fen)?;
        let terminal = terminal_with(fen, &legal)?;
        if kind == "T" {
            match terminal {
                None => return Err(err(format!("claimed terminal node is not terminal: {fen}"))),
                Some(t) if t != winner => return Err(err(format!("terminal node does not achieve {cert_goal}: {fen}"))),
                Some(_) => {}
            }
            worst_run = worst_run.max(node.run);
            continue;
        }
        if terminal.is_some() {
            return Err(err(format!("interior node is already terminal: {fen}")));
        }
        if fifty_move_counter(fen) >= FIFTY_MOVE_PLIES as i128 {
            return Err(err("branch reaches the fifty-move horizon before the goal"));
        }
        let attacker_to_move = stm_white(fen) == attacker_white;

        match kind {
            "O" => {
                if !attacker_to_move {
                    return Err(err("OR node claimed where the defender is to move"));
                }
                let mv = py::strip(rest);
                if !legal.iter().any(|m| m == mv) {
                    return Err(err(format!("illegal witness move {}", py::repr(mv))));
                }
                let (child, run) = advance(fen, mv, node.run)?;
                let canon = canonical_fen(&child);
                if path.contains(&canon) {
                    return Err(err("witness repeats a position on its own branch"));
                }
                stack.push(Node { fen: child, canon, run, depth: node.depth + 1 });
            }
            "A" => {
                if attacker_to_move {
                    return Err(err("AND node claimed where the attacker is to move"));
                }
                let parts = py::split(rest);
                if parts.is_empty() {
                    return Err(err("AND node has no move count"));
                }
                let Some(declared) = py::int(parts[0]) else { return Err(err("AND node has a malformed move count")) };
                let moves = &parts[1..];
                if declared != moves.len() as i128 {
                    return Err(err("AND node move count does not match its list"));
                }
                if declared > max_fanout as i128 {
                    return Err(err("AND node exceeds the fan-out limit"));
                }
                let set: BTreeSet<&str> = moves.iter().copied().collect();
                if set.len() != moves.len() {
                    return Err(err("AND node repeats a move"));
                }
                let legal_set: BTreeSet<&str> = legal.iter().map(String::as_str).collect();
                if set != legal_set {
                    let missing: Vec<String> = legal_set.difference(&set).map(|s| s.to_string()).collect();
                    let extra: Vec<String> = set.difference(&legal_set).map(|s| s.to_string()).collect();
                    return Err(err(format!(
                        "AND node does not cover exactly the legal replies (missing={}, extra={})",
                        py::repr_list(&missing),
                        py::repr_list(&extra)
                    )));
                }
                let mut children = Vec::with_capacity(moves.len());
                for mv in moves {
                    let (child, run) = advance(fen, mv, node.run)?;
                    let canon = canonical_fen(&child);
                    if path.contains(&canon) {
                        return Err(err("defender can repeat a position on this branch"));
                    }
                    children.push(Node { fen: child, canon, run, depth: node.depth + 1 });
                }
                stack.extend(children.into_iter().rev());
            }
            _ => return Err(err(format!("unknown node kind {}", py::repr(kind)))),
        }
    }

    if lines[cursor.min(lines.len())..].iter().any(|l| !py::strip(l).is_empty()) {
        return Err(err("certificate has trailing content"));
    }
    if let Some(declared) = header.get("nodes") {
        let Some(d) = py::int(declared) else { return Err(err("certificate node count is malformed")) };
        if d != nodes as i128 {
            return Err(err("certificate node count does not match its tree"));
        }
    }
    let slack = av2_rules::exact::slack_from_run(Some(worst_run as i64)).unwrap_or(0);
    Ok(Report { goal: cert_goal.to_string(), root: cert_root, nodes, depth: deepest, worst_reversible_run: worst_run, clock_slack: slack })
}
