//! SOLVE certificates (SOL-1.1 to SOL-1.4): `atomicdb/solve.py` line by
//! line.  A volunteer's `PROVED` becomes a fact only after the server has
//! replayed the whole strategy with the pinned movegen.  Pure; runs in the
//! preparers.

use av2_chess::{self as chess, pf};
use std::collections::HashSet;
use std::io::Read;

pub const CERTIFICATE_FORMAT: &str = "atomicdb-proof/1";
pub const MAX_COMPRESSED_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_TEXT_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_NODES: u64 = 2_000_000;
pub const MAX_DEPTH: usize = 512;
pub const MAX_FANOUT: usize = 256;
pub const MAX_HEADER_LINES: usize = 32;
/// `SOLVER_GOALS`.
pub const SOLVER_GOALS: [&str; 2] = ["WHITE_WIN", "BLACK_WIN"];

/// `CertificateError`: the message v1 raises.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CertificateError(pub String);

impl std::fmt::Display for CertificateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for CertificateError {}

fn err<T>(s: impl Into<String>) -> Result<T, CertificateError> {
    Err(CertificateError(s.into()))
}

/// SOL-1.1 `compress`: gzip, level 6.
pub fn compress(text: &str) -> Vec<u8> {
    use std::io::Write;
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(6));
    e.write_all(text.as_bytes()).expect("in-memory gzip");
    e.finish().expect("in-memory gzip")
}

/// SOL-1.1 `decompress`: bounded gunzip, UTF-8.
pub fn decompress(blob: Option<&[u8]>, max_bytes: usize) -> Result<String, CertificateError> {
    let Some(blob) = blob else { return err("certificate is empty") };
    if blob.len() > MAX_COMPRESSED_BYTES {
        return err("certificate exceeds the compressed size limit");
    }
    let mut data = Vec::new();
    let mut d = flate2::read::MultiGzDecoder::new(blob).take(max_bytes as u64 + 1);
    if let Err(e) = d.read_to_end(&mut data) {
        return err(format!("certificate is not valid gzip: {e}"));
    }
    if data.len() > max_bytes {
        return err("certificate exceeds the uncompressed limit");
    }
    String::from_utf8(data).map_err(|e| CertificateError(format!("certificate is not valid UTF-8: {e}")))
}

/// SOL-1.2 `parse_header`: fields and the index the node stream starts at.
pub fn parse_header(text: &str, format: &str) -> Result<(std::collections::HashMap<String, String>, usize), CertificateError> {
    let lines: Vec<&str> = text.split('\n').collect();
    if lines.is_empty() || lines[0].trim() != format!("# {format}") {
        return err("unknown certificate format");
    }
    let mut header = std::collections::HashMap::new();
    for (index, raw) in lines.iter().enumerate().take(lines.len().min(MAX_HEADER_LINES)).skip(1) {
        let line = raw.trim();
        if line == "---" {
            return Ok((header, index + 1));
        }
        if line.is_empty() {
            continue;
        }
        let (name, value) = line.split_once(' ').unwrap_or((line, ""));
        if name.is_empty() || value.is_empty() {
            return err(format!("malformed header line: {line:?}"));
        }
        header.insert(name.to_string(), value.trim().to_string());
    }
    err("certificate header is not terminated")
}

fn fifty_move_counter(fen: &str) -> i64 {
    fen.split_whitespace().nth(4).and_then(|s| s.parse().ok()).unwrap_or(0)
}

/// SOL-1.4: what a verified certificate says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub goal: String,
    pub root: String,
    pub nodes: u64,
    pub depth: usize,
    pub worst_reversible_run: u64,
    pub clock_slack: u8,
}

fn advance(fen: &str, uci: &str, run: u64) -> Result<(String, u64), CertificateError> {
    let child = pf::get_fen(fen, &[uci]).map_err(|e| CertificateError(e.to_string()))?;
    let zeroed = fifty_move_counter(&child) == 0;
    Ok((child, if zeroed { 0 } else { run + 1 }))
}

fn terminal(fen: &str) -> Result<Option<av2_model::Status>, CertificateError> {
    chess::terminal_status(fen).map_err(|e| CertificateError(e.to_string()))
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
    let (header, start) = parse_header(text, CERTIFICATE_FORMAT)?;
    let ruleset = header.get("ruleset").map(String::as_str);
    if ruleset != Some(chess::RULESET_ID) {
        return err(format!("certificate ruleset {} is not '{}'", py_repr(ruleset), chess::RULESET_ID));
    }
    let cert_goal = header.get("goal").map(String::as_str);
    let Some(cert_goal) = cert_goal.filter(|g| SOLVER_GOALS.contains(g)) else {
        return err(format!("unknown goal {}", py_repr(cert_goal)));
    };
    if goal.is_some_and(|g| g != cert_goal) {
        return err("certificate proves a different goal");
    }
    let Some(cert_root) = header.get("root").filter(|r| !r.is_empty()) else {
        return err("certificate has no root position");
    };
    if let Some(r) = root_fen
        && chess::canonical_fen(cert_root) != chess::canonical_fen(r)
    {
        return err("certificate proves a different position");
    }
    let winner = if cert_goal == "WHITE_WIN" { av2_model::Status::WhiteWin } else { av2_model::Status::BlackWin };
    let attacker_white = cert_goal == "WHITE_WIN";
    let lines: Vec<&str> = text.split('\n').skip(start).collect();
    let mut at = 0usize;
    let next_line = |at: &mut usize| -> Result<&str, CertificateError> {
        while *at < lines.len() {
            let l = lines[*at].trim();
            *at += 1;
            if !l.is_empty() {
                return Ok(l);
            }
        }
        err("certificate ended before its tree did")
    };
    struct Frame {
        fen: String,
        path: std::rc::Rc<HashSet<String>>,
        run: u64,
        depth: usize,
    }
    let mut root_path = HashSet::new();
    root_path.insert(chess::canonical_fen(cert_root));
    let mut stack = vec![Frame { fen: cert_root.clone(), path: std::rc::Rc::new(root_path), run: 0, depth: 0 }];
    let (mut nodes, mut deepest, mut worst_run) = (0u64, 0usize, 0u64);
    while let Some(Frame { fen, path, run, depth }) = stack.pop() {
        deepest = deepest.max(depth);
        if depth > max_depth {
            return err("certificate exceeds the depth limit");
        }
        nodes += 1;
        if nodes > max_nodes {
            return err("certificate exceeds the node limit");
        }
        let line = next_line(&mut at)?;
        let (kind, rest) = line.split_once(' ').unwrap_or((line, ""));
        if kind == "T" {
            match terminal(&fen)? {
                None => return err(format!("claimed terminal node is not terminal: {fen}")),
                Some(s) if s != winner => return err(format!("terminal node does not achieve {cert_goal}: {fen}")),
                _ => {}
            }
            worst_run = worst_run.max(run);
            continue;
        }
        if terminal(&fen)?.is_some() {
            return err(format!("interior node is already terminal: {fen}"));
        }
        if fifty_move_counter(&fen) >= i64::from(chess::FIFTY_MOVE_PLIES) {
            return err("branch reaches the fifty-move horizon before the goal");
        }
        let stm_white = fen.split_whitespace().nth(1) == Some("w");
        let attacker_to_move = stm_white == attacker_white;
        let legal = chess::legal_moves(&fen).map_err(|e| CertificateError(e.to_string()))?;
        match kind {
            "O" => {
                if !attacker_to_move {
                    return err("OR node claimed where the defender is to move");
                }
                let m = rest.trim();
                if !legal.iter().any(|l| l == m) {
                    return err(format!("illegal witness move {}", py_repr(Some(m))));
                }
                let (child, child_run) = advance(&fen, m, run)?;
                let canon = chess::canonical_fen(&child);
                if path.contains(&canon) {
                    return err("witness repeats a position on its own branch");
                }
                let mut p = (*path).clone();
                p.insert(canon);
                stack.push(Frame { fen: child, path: std::rc::Rc::new(p), run: child_run, depth: depth + 1 });
            }
            "A" => {
                if attacker_to_move {
                    return err("AND node claimed where the attacker is to move");
                }
                let parts: Vec<&str> = rest.split_whitespace().collect();
                if parts.is_empty() {
                    return err("AND node has no move count");
                }
                let Ok(declared) = parts[0].parse::<i64>() else { return err("AND node has a malformed move count") };
                let moves = &parts[1..];
                if declared != moves.len() as i64 {
                    return err("AND node move count does not match its list");
                }
                if declared as usize > max_fanout {
                    return err("AND node exceeds the fan-out limit");
                }
                let set: HashSet<&str> = moves.iter().copied().collect();
                if set.len() != moves.len() {
                    return err("AND node repeats a move");
                }
                let legal_set: HashSet<&str> = legal.iter().map(String::as_str).collect();
                if set != legal_set {
                    let mut missing: Vec<&str> = legal_set.difference(&set).copied().collect();
                    let mut extra: Vec<&str> = set.difference(&legal_set).copied().collect();
                    missing.sort_unstable();
                    extra.sort_unstable();
                    return err(format!(
                        "AND node does not cover exactly the legal replies (missing={}, extra={})",
                        py_list(&missing),
                        py_list(&extra)
                    ));
                }
                let mut children = Vec::with_capacity(moves.len());
                for m in moves {
                    let (child, child_run) = advance(&fen, m, run)?;
                    let canon = chess::canonical_fen(&child);
                    if path.contains(&canon) {
                        return err("defender can repeat a position on this branch");
                    }
                    let mut p = (*path).clone();
                    p.insert(canon);
                    children.push(Frame { fen: child, path: std::rc::Rc::new(p), run: child_run, depth: depth + 1 });
                }
                stack.extend(children.into_iter().rev());
            }
            other => return err(format!("unknown node kind {}", py_repr(Some(other)))),
        }
    }
    if lines[at.min(lines.len())..].iter().any(|l| !l.trim().is_empty()) {
        return err("certificate has trailing content");
    }
    if let Some(d) = header.get("nodes") {
        let Ok(declared) = d.trim().parse::<i64>() else { return err("certificate node count is malformed") };
        if declared != nodes as i64 {
            return err("certificate node count does not match its tree");
        }
    }
    Ok(Report {
        goal: cert_goal.to_string(),
        root: cert_root.clone(),
        nodes,
        depth: deepest,
        worst_reversible_run: worst_run,
        clock_slack: av2_rules::exact::slack_from_run(Some(worst_run as i64)).unwrap_or(0),
    })
}

/// Python's `repr` of an optional string (for error messages).
fn py_repr(s: Option<&str>) -> String {
    match s {
        None => "None".into(),
        Some(s) if s.contains('\'') && !s.contains('"') => format!("\"{s}\""),
        Some(s) => format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'")),
    }
}

fn py_list(v: &[&str]) -> String {
    format!("[{}]", v.iter().map(|s| py_repr(Some(s))).collect::<Vec<_>>().join(", "))
}
