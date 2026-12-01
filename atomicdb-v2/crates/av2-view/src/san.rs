//! `atomicdb/san.py`: SAN read off the FEN, the move generator asked only
//! to tell apart two pieces that reach the same square.  A move this cannot
//! read keeps its UCI (no piece on its square, or not among the legal moves
//! given).  Unlike v1 (pyffish writes atomic SAN without check marks), the
//! named moves carry the atomic check suffix of `av2_chess::san_plus`: `+`
//! when the opponent's king is attacked and the kings do not touch, `#` when
//! the game is over (checkmate, or the opponent's king exploded).

use std::collections::{BTreeMap, HashSet};

type Board = BTreeMap<(i32, i32), char>;

fn board(fen: &str) -> Option<Board> {
    let mut b = Board::new();
    let placement = fen.split_whitespace().next()?;
    for (row, text) in placement.split('/').enumerate() {
        let mut file = 0i32;
        for ch in text.chars() {
            if let Some(d) = ch.to_digit(10) {
                file += d as i32;
            } else {
                b.insert((file, 7 - row as i32), ch);
                file += 1;
            }
        }
    }
    Some(b)
}

fn square(name: &[u8]) -> Option<(i32, i32)> {
    if name.len() < 2 || !name[1].is_ascii_digit() {
        return None;
    }
    Some((name[0] as i32 - 97, name[1] as i32 - b'1' as i32))
}

fn name(sq: (i32, i32)) -> String {
    format!("{}{}", (97 + sq.0) as u8 as char, sq.1 + 1)
}

const DIAG: [(i32, i32); 4] = [(1, 1), (1, -1), (-1, 1), (-1, -1)];
const ORTH: [(i32, i32); 4] = [(1, 0), (-1, 0), (0, 1), (0, -1)];

fn reaches(b: &Board, kind: char, src: (i32, i32), dst: (i32, i32)) -> bool {
    let (df, dr) = (dst.0 - src.0, dst.1 - src.1);
    if kind == 'N' {
        let (a, c) = (df.abs(), dr.abs());
        return (a == 1 && c == 2) || (a == 2 && c == 1);
    }
    if (df, dr) == (0, 0) {
        return false;
    }
    let step = (df.signum(), dr.signum());
    let dirs: &[(i32, i32)] = match kind {
        'B' => &DIAG,
        'R' => &ORTH,
        _ => &[(1, 1), (1, -1), (-1, 1), (-1, -1), (1, 0), (-1, 0), (0, 1), (0, -1)],
    };
    if !dirs.contains(&step) || (df != 0 && dr != 0 && df.abs() != dr.abs()) {
        return false;
    }
    let mut at = (src.0 + step.0, src.1 + step.1);
    while at != dst {
        if b.contains_key(&at) {
            return false;
        }
        at = (at.0 + step.0, at.1 + step.1);
    }
    true
}

enum Read {
    San(String),
    NeedsLegal,
    Unknown,
}

fn read(b: &Board, uci: &str, legal: Option<&HashSet<String>>) -> Read {
    let u = uci.as_bytes();
    let (Some(src), Some(dst)) = (square(u), u.get(2..4).and_then(square)) else { return Read::Unknown };
    let Some(&piece) = b.get(&src) else { return Read::Unknown };
    let kind = piece.to_ascii_uppercase();
    let target = b.get(&dst).copied();
    let own_target = target.is_some_and(|t| t.is_ascii_uppercase() == piece.is_ascii_uppercase());
    if kind == 'K' {
        if src.1 == dst.1 && ((dst.0 - src.0).abs() == 2 || (own_target && target.unwrap().eq_ignore_ascii_case(&'R'))) {
            return Read::San(if dst.0 > src.0 { "O-O" } else { "O-O-O" }.into());
        }
        if target.is_some() {
            return Read::Unknown;
        }
        return Read::San(format!("K{}", name(dst)));
    }
    if own_target {
        return Read::Unknown;
    }
    if kind == 'P' {
        let mut san = String::new();
        if src.0 != dst.0 {
            san.push(u[0] as char);
            san.push('x');
        }
        san.push_str(&name(dst));
        if u.len() > 4 {
            san.push('=');
            san.push((u[4] as char).to_ascii_uppercase());
        }
        return Read::San(san);
    }
    if !"NBRQ".contains(kind) {
        return Read::Unknown;
    }
    let mut others: Vec<(i32, i32)> =
        b.iter().filter(|&(&sq, &other)| other == piece && sq != src && reaches(b, kind, sq, dst)).map(|(&sq, _)| sq).collect();
    if !others.is_empty() {
        let Some(legal) = legal else { return Read::NeedsLegal };
        let to = &uci[2..4];
        others.retain(|&sq| legal.contains(&format!("{}{to}", name(sq))));
    }
    let wh = if others.is_empty() {
        String::new()
    } else if others.iter().all(|sq| sq.0 != src.0) {
        uci[..1].to_string()
    } else if others.iter().all(|sq| sq.1 != src.1) {
        uci[1..2].to_string()
    } else {
        uci[..2].to_string()
    };
    Read::San(format!("{kind}{wh}{}{}", if target.is_some() { "x" } else { "" }, name(dst)))
}

/// `san.sans(fen, ucis, legal)`: `{uci: SAN}` for moves of one position.
/// `legal` is that position's legal moves when the caller has them; without
/// them a move that needs them costs one move generation for the batch.
pub fn sans(fen: &str, ucis: &[&str], legal: Option<&[String]>) -> BTreeMap<String, String> {
    let ucis: Vec<&str> = ucis.iter().copied().filter(|u| !u.is_empty()).collect();
    let mut named = BTreeMap::new();
    let Some(b) = board(fen) else {
        for u in ucis {
            named.insert(u.to_string(), u.to_string());
        }
        return named;
    };
    let given = legal.is_some();
    let mut legal: Option<HashSet<String>> = legal.map(|l| l.iter().cloned().collect());
    for uci in ucis {
        let mut san = None;
        if !uci.is_ascii() {
            named.insert(uci.to_string(), uci.to_string());
            continue;
        }
        if !given || legal.as_ref().is_some_and(|l| l.contains(uci)) {
            match read(&b, uci, legal.as_ref()) {
                Read::San(s) => san = Some(s),
                Read::NeedsLegal => {
                    if let Ok(l) = av2_chess::legal_moves(fen) {
                        legal = Some(l.into_iter().collect());
                        if let Read::San(s) = read(&b, uci, legal.as_ref()) {
                            san = Some(s);
                        }
                    }
                }
                Read::Unknown => {}
            }
        }
        named.insert(uci.to_string(), san.unwrap_or_else(|| uci.to_string()));
    }
    // Check marks (Lichess / python-chess atomic SAN): one movegen call for
    // every move named here, the position set up once.
    let read: Vec<String> = named.iter().filter(|(u, s)| u != s).map(|(u, _)| u.clone()).collect();
    let refs: Vec<&str> = read.iter().map(String::as_str).collect();
    let marks = match refs.len() {
        0 => Ok(Vec::new()),
        // One move: the single call skips naming every legal move.
        1 => av2_chess::check_suffix(fen, refs[0]).map(|m| vec![Some(m)]),
        _ => av2_chess::check_suffixes(fen, &refs),
    };
    if let Ok(marks) = marks {
        for (u, m) in read.iter().zip(marks) {
            if let (Some(m), Some(s)) = (m, named.get_mut(u)) {
                s.push_str(m);
            }
        }
    }
    named
}

/// `san.san(fen, uci, legal)`: one move in SAN, its UCI when it cannot be named.
pub fn san(fen: &str, uci: &str, legal: Option<&[String]>) -> String {
    if fen.is_empty() || uci.is_empty() {
        return uci.to_string();
    }
    sans(fen, &[uci], legal).remove(uci).unwrap_or_else(|| uci.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: &str = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";

    #[test]
    fn reads_the_common_moves() {
        let l: Vec<String> = ["e2e4", "g1f3", "b1c3"].iter().map(|s| s.to_string()).collect();
        let s = sans(START, &["e2e4", "g1f3", "e2e5"], Some(&l));
        assert_eq!(s["e2e4"], "e4");
        assert_eq!(s["g1f3"], "Nf3");
        assert_eq!(s["e2e5"], "e2e5", "not among the legal moves: kept in UCI");
        assert_eq!(san("8/8/8/8/8/8/4P3/4K2R w K - 0 1", "e1g1", None), "O-O");
        assert_eq!(san("8/8/8/8/8/8/4P3/4K2R w K - 0 1", "e1h1", None), "O-O");
        assert_eq!(san("4k3/1P6/8/8/8/8/8/4K3 w - - 0 1", "b7b8q", None), "b8=Q+");
        assert_eq!(san("3k4/1P6/8/8/8/8/8/4K3 w - - 0 1", "b7b8q", None), "b8=Q+");
        assert_eq!(san("8/1P6/8/8/8/8/k7/4K3 w - - 0 1", "b7b8q", None), "b8=Q");
        assert_eq!(san("not a fen", "e2e4", None), "e2e4");
        assert_eq!(san(START, "", None), "");
    }

    #[test]
    fn disambiguates_from_the_legal_moves() {
        // Two knights reach d2: b1 and f3.
        let fen = "4k3/8/8/8/8/5N2/8/1N2K3 w - - 0 1";
        let legal: Vec<String> = ["b1d2", "f3d2"].iter().map(|s| s.to_string()).collect();
        assert_eq!(san(fen, "b1d2", Some(&legal)), "Nbd2");
        // Two rooks on one file.
        let fen = "4k3/8/8/R7/8/8/8/R3K3 w - - 0 1";
        let legal: Vec<String> = ["a1a3", "a5a3"].iter().map(|s| s.to_string()).collect();
        assert_eq!(san(fen, "a1a3", Some(&legal)), "R1a3");
        // Only one of the two is legal: no disambiguation.
        let only: Vec<String> = vec!["a1a3".into()];
        assert_eq!(san(fen, "a1a3", Some(&only)), "Ra3");
    }

    #[test]
    fn named_moves_carry_atomic_check_marks() {
        let fen = "4k3/4p3/8/8/8/8/8/R3R1K1 w - - 0 1";
        let s = sans(fen, &["a1a8", "e1e7", "a1a2"], None);
        assert_eq!(s["a1a8"], "Ra8+");
        assert_eq!(s["e1e7"], "Rxe7#", "the capture explodes the king");
        assert_eq!(s["a1a2"], "Ra2");
        // Kings touching: no check although the rook attacks the king.
        assert_eq!(san("8/8/8/8/8/8/3k4/R2K4 w - - 0 1", "a1a2", None), "Ra2");
        // Back-rank mate.
        assert_eq!(san("6k1/5ppp/8/8/8/8/8/R5K1 w - - 0 1", "a1a8", None), "Ra8#");
    }
}
