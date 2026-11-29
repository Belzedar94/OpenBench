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

/// v1's sentences, as `&'static str` (the error type predates the gate).
const DETAILS: [&str; 6] = [
    "no FEN given",
    "FEN is too long",
    "expected \"board side castling en-passant [halfmove] [fullmove]\"",
    "an atomic position needs exactly one king per side",
    "every rank must describe 8 squares",
    "the atomic rules reject this position",
];

/// The canonical FEN of a public FEN, or why it is refused: the one gate,
/// `av2_chess::checked_fen` (v1's `_parse_public_fen` plus the structural
/// pre-check that keeps a malformed FEN away from Fairy-Stockfish, #417).
pub fn parse_public_fen(raw: &str) -> Result<String, FenError> {
    av2_chess::checked_fen(raw).map_err(|e| {
        let detail = DETAILS.iter().copied().find(|d| *d == e.detail).unwrap_or(DETAILS[5]);
        err(e.reason, detail)
    })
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
