//! The gate in front of the library: `views._parse_public_fen` of v1, line
//! by line, and the structural pre-check that keeps malformed FENs away from
//! Fairy-Stockfish's own validator, which fuzzing showed can corrupt the heap
//! (MoKy's review, 29-Nov).  Every FEN that
//! does not come from the movegen itself (the explorer's FEN box, the public
//! request API, a FEN in a URL) goes through [`checked_fen`] before any other
//! function of this crate sees it.

use crate::{canonical_fen, legal_moves};

/// `PublicFenError`: why a public FEN cannot be a position.  `reason` is
/// v1's code (`empty`, `malformed`, `kings`, `ranks`, `illegal`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicFenError {
    pub reason: &'static str,
    pub detail: String,
}

impl std::fmt::Display for PublicFenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}
impl std::error::Error for PublicFenError {}

fn err(reason: &'static str, detail: &str) -> PublicFenError {
    PublicFenError { reason, detail: detail.to_string() }
}

/// v1's `FEN_SHAPE`:
/// `^[pnbrqkPNBRQK1-8]+(/[pnbrqkPNBRQK1-8]+){7} [wb] (-|[KQkqA-Ha-h]+) (-|[a-h][36])( \d+)?( \d+)?$`
/// (`\d` is ASCII here: Python's would also take other Unicode digits in
/// the counters, which the canonical FEN drops anyway).
fn fen_shape(raw: &str) -> bool {
    let f: Vec<&str> = raw.split(' ').collect();
    if !(4..=6).contains(&f.len()) {
        return false;
    }
    let ranks: Vec<&str> = f[0].split('/').collect();
    if ranks.len() != 8 || ranks.iter().any(|r| r.is_empty() || !r.bytes().all(|c| b"pnbrqkPNBRQK12345678".contains(&c))) {
        return false;
    }
    if f[1] != "w" && f[1] != "b" {
        return false;
    }
    if f[2] != "-"
        && (f[2].is_empty() || !f[2].bytes().all(|c| b"KQkq".contains(&c) || (b'A'..=b'H').contains(&c) || (b'a'..=b'h').contains(&c)))
    {
        return false;
    }
    let ep = f[3].as_bytes();
    if f[3] != "-" && !(ep.len() == 2 && (b'a'..=b'h').contains(&ep[0]) && (ep[1] == b'3' || ep[1] == b'6')) {
        return false;
    }
    f[4..].iter().all(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
}

/// The structure Fairy-Stockfish's parsers can take without faulting, checked
/// in Rust before any FEN crosses into C++ (`pf::validate_fen` runs it first,
/// so its callers are protected too).  Four to six fields separated by single
/// spaces, ASCII; a board of 8 ranks of 8 squares with piece letters
/// `pnbrqkPNBRQK` and digits 1-8; side `w`/`b`; castling `-` or
/// `KQkqA-Ha-h` letters (Fairy-Stockfish's position parser takes rights
/// without their rook: fuzzed); en passant `-` or a file and rank 3/6; counters
/// of at most 9 digits.  It says nothing about legality.
pub fn structurally_safe(fen: &str) -> bool {
    if fen.is_empty() || fen.len() > 200 || !fen.is_ascii() {
        return false;
    }
    let f: Vec<&str> = fen.split(' ').collect();
    if !(4..=6).contains(&f.len()) {
        return false;
    }
    let ranks: Vec<&str> = f[0].split('/').collect();
    if ranks.len() != 8 {
        return false;
    }
    for r in &ranks {
        if r.is_empty() || !r.bytes().all(|c| b"pnbrqkPNBRQK12345678".contains(&c)) {
            return false;
        }
        let n: u32 = r.bytes().map(|c| if c.is_ascii_digit() { u32::from(c - b'0') } else { 1 }).sum();
        if n != 8 {
            return false;
        }
    }
    if let Some(side) = f.get(1)
        && *side != "w"
        && *side != "b"
    {
        return false;
    }
    if let Some(c) = f.get(2) {
        let letters = *c == "-"
            || (!c.is_empty() && c.bytes().all(|x| b"KQkq".contains(&x) || (b'A'..=b'H').contains(&x) || (b'a'..=b'h').contains(&x)));
        if !letters {
            return false;
        }
    }
    if let Some(ep) = f.get(3) {
        let b = ep.as_bytes();
        if *ep != "-" && !(b.len() == 2 && (b'a'..=b'h').contains(&b[0]) && (b[1] == b'3' || b[1] == b'6')) {
            return false;
        }
    }
    f.iter().skip(4).all(|n| !n.is_empty() && n.len() <= 9 && n.bytes().all(|c| c.is_ascii_digit()))
}

/// `views._parse_public_fen(raw)`: the canonical FEN of a public FEN, or why
/// not.  Underscores are spaces (FENs in URLs), runs of whitespace collapse,
/// at most 100 characters, v1's shape, exactly one king per side, 8 squares
/// per rank, missing counters filled, then the movegen must accept it.
pub fn checked_fen(raw: &str) -> Result<String, PublicFenError> {
    parse(raw, true)
}

/// v1's gate exactly, without the safety check (for the fuzzer's evidence:
/// `examples/fuzz_fen.rs --v1`).  Do not use it on input from outside.
#[doc(hidden)]
pub fn checked_fen_v1_only(raw: &str) -> Result<String, PublicFenError> {
    parse(raw, false)
}

fn parse(raw: &str, safety: bool) -> Result<String, PublicFenError> {
    let raw = raw.replace('_', " ");
    let raw: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if raw.is_empty() {
        return Err(err("empty", "no FEN given"));
    }
    if raw.chars().count() > 100 {
        return Err(err("malformed", "FEN is too long"));
    }
    if !raw.is_ascii() || !fen_shape(&raw) {
        return Err(err("malformed", "expected \"board side castling en-passant [halfmove] [fullmove]\""));
    }
    let board = raw.split(' ').next().unwrap_or("");
    if board.matches('K').count() != 1 || board.matches('k').count() != 1 {
        return Err(err("kings", "an atomic position needs exactly one king per side"));
    }
    for rank in board.split('/') {
        let n: u32 = rank.bytes().map(|c| if c.is_ascii_digit() { u32::from(c - b'0') } else { 1 }).sum();
        if n != 8 {
            return Err(err("ranks", "every rank must describe 8 squares"));
        }
    }
    let mut fields: Vec<String> = raw.split(' ').map(str::to_string).collect();
    while fields.len() < 6 {
        fields.push(if fields.len() == 4 { "0".into() } else { "1".into() });
    }
    let fen = canonical_fen(&fields.join(" "));
    if safety && !structurally_safe(&fen) {
        return Err(err("malformed", "expected \"board side castling en-passant [halfmove] [fullmove]\""));
    }
    if legal_moves(&fen).is_err() {
        return Err(err("illegal", "the atomic rules reject this position"));
    }
    Ok(fen)
}
