//! `views._parse_public_fen` (`docs/api-contract.md`, 1.6).

/// Why a public FEN was refused (`PublicFenError.reason` and its sentence).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FenError {
    pub reason: &'static str,
    pub detail: &'static str,
}

const fn err(reason: &'static str, detail: &'static str) -> FenError {
    FenError { reason, detail }
}

/// `FEN_SHAPE`: `^[pnbrqkPNBRQK1-8]+(/[pnbrqkPNBRQK1-8]+){7} [wb]
/// (-|[KQkqA-Ha-h]+) (-|[a-h][36])( \d+)?( \d+)?$` on the collapsed text.
fn shape_ok(raw: &str) -> bool {
    let fields: Vec<&str> = raw.split(' ').collect();
    if !(4..=6).contains(&fields.len()) {
        return false;
    }
    let ranks: Vec<&str> = fields[0].split('/').collect();
    let piece = |c: char| "pnbrqkPNBRQK12345678".contains(c);
    if ranks.len() != 8 || ranks.iter().any(|r| r.is_empty() || !r.chars().all(piece)) {
        return false;
    }
    if fields[1] != "w" && fields[1] != "b" {
        return false;
    }
    let castling = fields[2];
    if castling != "-" && (castling.is_empty() || !castling.chars().all(|c| "KQkqABCDEFGHabcdefgh".contains(c))) {
        return false;
    }
    let ep = fields[3].as_bytes();
    if fields[3] != "-" && !(ep.len() == 2 && (b'a'..=b'h').contains(&ep[0]) && (ep[1] == b'3' || ep[1] == b'6')) {
        return false;
    }
    // `\d` is any Unicode digit for Python's `re`.
    fields[4..].iter().all(|f| !f.is_empty() && f.chars().all(char::is_numeric))
}

/// The canonical FEN of a public FEN, or why it is refused.
pub fn parse_public_fen(raw: &str) -> Result<String, FenError> {
    let raw = raw.replace('_', " ");
    let raw = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if raw.is_empty() {
        return Err(err("empty", "no FEN given"));
    }
    if raw.chars().count() > 100 {
        return Err(err("malformed", "FEN is too long"));
    }
    if !shape_ok(&raw) {
        return Err(err("malformed", "expected \"board side castling en-passant [halfmove] [fullmove]\""));
    }
    let board = raw.split(' ').next().unwrap();
    if board.matches('K').count() != 1 || board.matches('k').count() != 1 {
        return Err(err("kings", "an atomic position needs exactly one king per side"));
    }
    for rank in board.split('/') {
        let squares: u32 = rank.chars().map(|c| c.to_digit(10).unwrap_or(1)).sum();
        if squares != 8 {
            return Err(err("ranks", "every rank must describe 8 squares"));
        }
    }
    let mut fields: Vec<String> = raw.split(' ').map(str::to_string).collect();
    while fields.len() < 6 {
        fields.push(if fields.len() == 4 { "0".into() } else { "1".into() });
    }
    let illegal = err("illegal", "the atomic rules reject this position");
    let fen = std::panic::catch_unwind(|| av2_chess::canonical_fen(&fields.join(" "))).map_err(|_| illegal.clone())?;
    match av2_chess::legal_moves(&fen) {
        Ok(_) => Ok(fen),
        Err(_) => Err(illegal),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusals_as_v1() {
        assert_eq!(parse_public_fen("").unwrap_err().reason, "empty");
        assert_eq!(parse_public_fen("   ").unwrap_err().reason, "empty");
        assert_eq!(parse_public_fen("x".repeat(101).as_str()).unwrap_err().reason, "malformed");
        assert_eq!(parse_public_fen("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP w KQkq -").unwrap_err().reason, "malformed");
        assert_eq!(parse_public_fen("rnbqqbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq -").unwrap_err().reason, "kings");
        assert_eq!(parse_public_fen("rnbqkbnr/ppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq -").unwrap_err().reason, "ranks");
    }

    #[test]
    fn counters_are_filled_and_underscores_read_as_spaces() {
        let fen = parse_public_fen("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR_w_KQkq_-").unwrap();
        assert_eq!(fen, "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1");
    }
}
