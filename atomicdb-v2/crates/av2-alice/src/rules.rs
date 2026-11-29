//! The rules of Alice Atomic: Alice chess on two boards, with atomic
//! captures.  A port of v1's `atomicdb/funquests/alice_atomic.py`, line by
//! line (the server's copy; the browser plays with
//! `static/atomicdb/funquests/alice_atomic.js`, unchanged).  The three copies
//! are kept in step by v1's shared vectors (`alice_atomic_vectors.json`:
//! positions with their legal moves, what each move leads to, check and the
//! outcome), which `tests/rules.rs` reads.
//!
//! THE RULES, as the page explains them (v1's docstring):
//!
//! * Two 8x8 boards, A and B.  The usual start position stands on A, B is
//!   empty, and White moves first.
//! * A move is made on the board the moving piece stands on, with ordinary
//!   chess movement on that board: only pieces on that board block it.
//! * A move to an empty square also needs that square to be empty on the
//!   OTHER board, and the piece then passes through to that square of the
//!   other board.
//! * A capture removes the captured piece from the board where the capture
//!   is made.  The capturing piece then passes through to the same square of
//!   the OTHER board and explodes there: it and every piece other than a pawn
//!   on the eight squares around that square of the other board are removed.
//!   Nothing explodes on the board where the capture was made.  A king
//!   cannot capture.
//! * No en passant.  A pawn's double step needs both squares empty on its
//!   board and the landing square empty on the other board (v1's code: the
//!   square passed over may be taken on the other board).
//! * Promotion as usual; the promoted piece passes through.
//! * Castling (always on board A): king and rook unmoved, the squares between
//!   empty, the king not in check on its start, crossing or landing square,
//!   the king's and the rook's landing squares empty on the other board.
//! * A king is in check when an enemy piece on the same board attacks it,
//!   unless the king's square is taken on the other board or the attacker's
//!   own king stands next to that square on the other board.  A move that
//!   leaves the mover's king in check, or that blows up the mover's own
//!   king, is illegal.  A move that blows up the enemy king wins at once.
//! * Checkmate wins; stalemate, threefold repetition and the fifty-move rule
//!   are draws.
//!
//! NOTATION.  `<board A>|<board B> <side> <castling> <en passant> <halfmove>
//! <fullmove>`; the en passant field is always written `-` (an old position
//! with `Be3` reads, the square ignored).  A move is the board letter and the
//! UCI: `Ae2e4`, `Bd7d8q`, `Ae1g1`.
//!
//! Squares are 0..63 with a1 = 0, h1 = 7, a8 = 56.  An empty square is `0`,
//! a piece its FEN letter.

pub const START_AFEN: &str = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR|8/8/8/8/8/8/8/8 w KQkq - 0 1";
pub const BOARD_LETTERS: [u8; 2] = *b"AB";
const FILES: &[u8; 8] = b"abcdefgh";

const KNIGHT_STEPS: [(i32, i32); 8] = [(1, 2), (2, 1), (-1, 2), (-2, 1), (1, -2), (2, -1), (-1, -2), (-2, -1)];
const KING_STEPS: [(i32, i32); 8] = [(1, 0), (-1, 0), (0, 1), (0, -1), (1, 1), (1, -1), (-1, 1), (-1, -1)];
const ROOK_DIRS: [(i32, i32); 4] = [(1, 0), (-1, 0), (0, 1), (0, -1)];
const BISHOP_DIRS: [(i32, i32); 4] = [(1, 1), (1, -1), (-1, 1), (-1, -1)];
const QUEEN_DIRS: [(i32, i32); 8] = [(1, 0), (-1, 0), (0, 1), (0, -1), (1, 1), (1, -1), (-1, 1), (-1, -1)];
const PROMOTIONS: &[u8; 4] = b"qrbn";

/// Move kinds (v1: `q`, `d`, `c`, `k`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Quiet,
    Double,
    Capture,
    Castle,
}

/// `(board, from, to, promotion, kind)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Move {
    pub board: usize,
    pub from: usize,
    pub to: usize,
    pub promo: Option<u8>,
    pub kind: Kind,
}

/// v1's `IllegalMove` (a move that is not legal here, or after the end).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IllegalMove(pub String);

/// v1's `ValueError` of a malformed position.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BadPosition(pub String);

pub type Board = [u8; 64];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub boards: [Board; 2],
    /// `b'w'` or `b'b'`.
    pub turn: u8,
    /// A subset of `KQkq`, in that order.
    pub castling: String,
    pub halfmove: i64,
    pub fullmove: i64,
}

pub fn square_name(sq: usize) -> String {
    format!("{}{}", FILES[sq % 8] as char, sq / 8 + 1)
}

pub fn parse_square(name: &str) -> Result<usize, BadPosition> {
    let b = name.as_bytes();
    if b.len() != 2 || !FILES.contains(&b[0]) || !(b'1'..=b'8').contains(&b[1]) {
        return Err(BadPosition(format!("bad square {name:?}")));
    }
    Ok((b[0] - b'a') as usize + 8 * (b[1] - b'1') as usize)
}

pub fn color_of(piece: u8) -> u8 {
    if piece.is_ascii_uppercase() { b'w' } else { b'b' }
}

pub fn opponent(color: u8) -> u8 {
    if color == b'w' { b'b' } else { b'w' }
}

// -- reading and writing positions -------------------------------------------

fn parse_placement(text: &str) -> Result<Board, BadPosition> {
    let ranks: Vec<&str> = text.split('/').collect();
    if ranks.len() != 8 {
        return Err(BadPosition("a board needs 8 ranks".into()));
    }
    let mut board = [0u8; 64];
    for (i, row) in ranks.iter().enumerate() {
        let rank = 7 - i;
        let mut file = 0usize;
        for ch in row.chars() {
            if let Some(d) = ch.to_digit(10) {
                file += d as usize;
            } else if "pnbrqkPNBRQK".contains(ch) {
                if file > 7 {
                    return Err(BadPosition("rank too long".into()));
                }
                board[rank * 8 + file] = ch as u8;
                file += 1;
            } else {
                return Err(BadPosition(format!("bad piece {ch:?}")));
            }
        }
        if file != 8 {
            return Err(BadPosition("rank of the wrong length".into()));
        }
    }
    Ok(board)
}

fn placement(board: &Board) -> String {
    let mut rows = Vec::with_capacity(8);
    for rank in (0..8).rev() {
        let mut row = String::new();
        let mut empty = 0;
        for file in 0..8 {
            let piece = board[rank * 8 + file];
            if piece != 0 {
                if empty > 0 {
                    row.push_str(&empty.to_string());
                    empty = 0;
                }
                row.push(piece as char);
            } else {
                empty += 1;
            }
        }
        if empty > 0 {
            row.push_str(&empty.to_string());
        }
        rows.push(row);
    }
    rows.join("/")
}

/// Python's `int(text)` for the counters (an optional sign, digits).
fn py_int(text: &str) -> Result<i64, BadPosition> {
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return Err(BadPosition(format!("invalid literal for int() with base 10: {text:?}")));
    }
    text.parse::<i64>().map_err(|_| BadPosition(format!("counter out of range: {text:?}")))
}

pub fn parse(afen: &str) -> Result<State, BadPosition> {
    let parts: Vec<&str> = afen.split_whitespace().collect();
    if parts.len() != 6 {
        return Err(BadPosition("a position has six fields".into()));
    }
    let (boards_text, turn, castling, ep, halfmove, fullmove) = (parts[0], parts[1], parts[2], parts[3], parts[4], parts[5]);
    let halves: Vec<&str> = boards_text.split('|').collect();
    if halves.len() != 2 {
        return Err(BadPosition("a position has two boards".into()));
    }
    if turn != "w" && turn != "b" {
        return Err(BadPosition("bad side to move".into()));
    }
    if castling != "-" && (castling.is_empty() || castling.chars().any(|c| !"KQkq".contains(c))) {
        return Err(BadPosition("bad castling field".into()));
    }
    if ep != "-" {
        // No en passant: a well-formed square is read and ignored.
        let e = ep.as_bytes();
        if ep.chars().count() != 3 || !BOARD_LETTERS.contains(&e[0]) {
            return Err(BadPosition("bad en passant field".into()));
        }
        parse_square(&ep[1..])?;
    }
    let rights: String = "KQkq".chars().filter(|c| castling.contains(*c)).collect();
    let boards = [parse_placement(halves[0])?, parse_placement(halves[1])?];
    Ok(State { boards, turn: turn.as_bytes()[0], castling: rights, halfmove: py_int(halfmove)?, fullmove: py_int(fullmove)? })
}

pub fn to_afen(state: &State) -> String {
    format!(
        "{}|{} {} {} - {} {}",
        placement(&state.boards[0]),
        placement(&state.boards[1]),
        state.turn as char,
        if state.castling.is_empty() { "-" } else { &state.castling },
        state.halfmove,
        state.fullmove
    )
}

/// What threefold repetition compares: everything but the counters.
pub fn position_key(state: &State) -> String {
    let afen = to_afen(state);
    afen.split(' ').take(4).collect::<Vec<_>>().join(" ")
}

/// `sha1(position_key)[:16]`.
pub fn position_hash(state: &State) -> String {
    crate::sha1::hex(position_key(state).as_bytes())[..16].to_string()
}

pub fn start_state() -> State {
    parse(START_AFEN).expect("the start position")
}

// -- attacks and check -------------------------------------------------------

fn on_board(file: i32, rank: i32) -> bool {
    (0..8).contains(&file) && (0..8).contains(&rank)
}

fn at(file: i32, rank: i32) -> usize {
    (rank * 8 + file) as usize
}

/// Whether a piece of colour `by` other than its king attacks `sq` on
/// `board`.  A king never attacks: it cannot capture.
pub fn attacked(board: &Board, sq: usize, by: u8) -> bool {
    let (f, r) = ((sq % 8) as i32, (sq / 8) as i32);
    let white = by == b'w';
    let pawn_rank = if white { r - 1 } else { r + 1 };
    let pawn = if white { b'P' } else { b'p' };
    if (0..8).contains(&pawn_rank) {
        for df in [-1, 1] {
            if on_board(f + df, pawn_rank) && board[at(f + df, pawn_rank)] == pawn {
                return true;
            }
        }
    }
    let knight = if white { b'N' } else { b'n' };
    for (df, dr) in KNIGHT_STEPS {
        if on_board(f + df, r + dr) && board[at(f + df, r + dr)] == knight {
            return true;
        }
    }
    for (dirs, movers) in [(&ROOK_DIRS, b"RQ"), (&BISHOP_DIRS, b"BQ")] {
        let movers: [u8; 2] = if white { *movers } else { [movers[0].to_ascii_lowercase(), movers[1].to_ascii_lowercase()] };
        for (df, dr) in dirs.iter() {
            let (mut ff, mut rr) = (f + df, r + dr);
            while on_board(ff, rr) {
                let piece = board[at(ff, rr)];
                if piece != 0 {
                    if movers.contains(&piece) {
                        return true;
                    }
                    break;
                }
                ff += df;
                rr += dr;
            }
        }
    }
    false
}

pub fn king_location(state: &State, color: u8) -> Option<(usize, usize)> {
    let king = if color == b'w' { b'K' } else { b'k' };
    for (b, board) in state.boards.iter().enumerate() {
        if let Some(sq) = board.iter().position(|&p| p == king) {
            return Some((b, sq));
        }
    }
    None
}

fn kings_adjacent(board: &Board, sq: usize, color: u8) -> bool {
    let enemy_king = if color == b'w' { b'k' } else { b'K' };
    let (f, r) = ((sq % 8) as i32, (sq / 8) as i32);
    KING_STEPS.iter().any(|(df, dr)| on_board(f + df, r + dr) && board[at(f + df, r + dr)] == enemy_king)
}

/// Whether a king of `color` standing on `sq` of `board` would be in check
/// there; `other` is the other board.  The capture would land and explode on
/// the other board: impossible if that square is taken there, or if the
/// blast would take the capturer's own king.
fn square_in_check(board: &Board, other: &Board, sq: usize, color: u8) -> bool {
    if other[sq] != 0 || kings_adjacent(other, sq, color) {
        return false;
    }
    attacked(board, sq, opponent(color))
}

pub fn in_check(state: &State, color: u8) -> bool {
    match king_location(state, color) {
        None => false,
        Some((b, sq)) => square_in_check(&state.boards[b], &state.boards[1 - b], sq, color),
    }
}

// -- move generation ---------------------------------------------------------

pub fn move_text(m: &Move) -> String {
    let mut s = String::with_capacity(6);
    s.push(BOARD_LETTERS[m.board] as char);
    s.push_str(&square_name(m.from));
    s.push_str(&square_name(m.to));
    if let Some(p) = m.promo {
        s.push(p as char);
    }
    s
}

fn pseudo_moves(state: &State) -> Vec<Move> {
    let turn = state.turn;
    let white = turn == b'w';
    let mut moves = Vec::with_capacity(64);
    let mv = |board, from, to, promo, kind| Move { board, from, to, promo, kind };
    for b in 0..2 {
        let board = &state.boards[b];
        let other = &state.boards[1 - b];
        for sq in 0..64 {
            let piece = board[sq];
            if piece == 0 || color_of(piece) != turn {
                continue;
            }
            let kind = piece.to_ascii_uppercase();
            let (f, r) = ((sq % 8) as i32, (sq / 8) as i32);
            if kind == b'P' {
                let step: i32 = if white { 8 } else { -8 };
                let start_rank = if white { 1 } else { 6 };
                let last_rank = if white { 7 } else { 0 };
                let one = sq as i32 + step;
                if (0..64).contains(&one) && board[one as usize] == 0 {
                    let one = one as usize;
                    if other[one] == 0 {
                        if one / 8 == last_rank {
                            for p in PROMOTIONS {
                                moves.push(mv(b, sq, one, Some(*p), Kind::Quiet));
                            }
                        } else {
                            moves.push(mv(b, sq, one, None, Kind::Quiet));
                        }
                    }
                    let two = (one as i32 + step) as usize;
                    if r == start_rank && board[two] == 0 && other[two] == 0 {
                        moves.push(mv(b, sq, two, None, Kind::Double));
                    }
                }
                let rr = r + if white { 1 } else { -1 };
                for df in [-1, 1] {
                    if !on_board(f + df, rr) {
                        continue;
                    }
                    let target = at(f + df, rr);
                    if other[target] != 0 {
                        continue; // a capture passes through too
                    }
                    let victim = board[target];
                    if victim != 0 && color_of(victim) != turn {
                        if rr == last_rank as i32 {
                            for p in PROMOTIONS {
                                moves.push(mv(b, sq, target, Some(*p), Kind::Capture));
                            }
                        } else {
                            moves.push(mv(b, sq, target, None, Kind::Capture));
                        }
                    }
                }
                continue;
            }
            if kind == b'N' || kind == b'K' {
                let steps: &[(i32, i32)] = if kind == b'N' { &KNIGHT_STEPS } else { &KING_STEPS };
                for (df, dr) in steps {
                    if !on_board(f + df, r + dr) {
                        continue;
                    }
                    let target = at(f + df, r + dr);
                    let victim = board[target];
                    if victim == 0 {
                        if other[target] == 0 {
                            moves.push(mv(b, sq, target, None, Kind::Quiet));
                        }
                    } else if color_of(victim) != turn && kind != b'K' && other[target] == 0 {
                        moves.push(mv(b, sq, target, None, Kind::Capture));
                    }
                }
                if kind == b'K' {
                    moves.extend(castling_moves(state, b, sq));
                }
                continue;
            }
            let dirs: &[(i32, i32)] = match kind {
                b'R' => &ROOK_DIRS,
                b'B' => &BISHOP_DIRS,
                _ => &QUEEN_DIRS,
            };
            for (df, dr) in dirs {
                let (mut ff, mut rr) = (f + df, r + dr);
                while on_board(ff, rr) {
                    let target = at(ff, rr);
                    let victim = board[target];
                    if victim == 0 {
                        if other[target] == 0 {
                            moves.push(mv(b, sq, target, None, Kind::Quiet));
                        }
                    } else {
                        if color_of(victim) != turn && other[target] == 0 {
                            moves.push(mv(b, sq, target, None, Kind::Capture));
                        }
                        break;
                    }
                    ff += df;
                    rr += dr;
                }
            }
        }
    }
    moves
}

/// Castling, always on board A: the rights only survive while king and rook
/// stand untouched on their start squares of board A.
fn castling_moves(state: &State, b: usize, sq: usize) -> Vec<Move> {
    let white = state.turn == b'w';
    let home = if white { 0 } else { 56 };
    if b != 0 || sq != home + 4 {
        return Vec::new();
    }
    let (board, other) = (&state.boards[0], &state.boards[1]);
    let color = state.turn;
    let rook = if white { b'R' } else { b'r' };
    let mut out = Vec::new();
    // (right, rook file, files between, king to, rook to, files not in check)
    type Side = (char, usize, &'static [usize], usize, usize, [usize; 3]);
    let sides: [Side; 2] =
        [(if white { 'K' } else { 'k' }, 7, &[5, 6], 6, 5, [4, 5, 6]), (if white { 'Q' } else { 'q' }, 0, &[1, 2, 3], 2, 3, [4, 3, 2])];
    for (right, rook_file, between, king_to, rook_to, safe) in sides {
        if !state.castling.contains(right) {
            continue;
        }
        if board[home + rook_file] != rook {
            continue;
        }
        if between.iter().any(|f| board[home + f] != 0) {
            continue;
        }
        if other[home + king_to] != 0 || other[home + rook_to] != 0 {
            continue;
        }
        if safe.iter().any(|f| square_in_check(board, other, home + f, color)) {
            continue;
        }
        out.push(Move { board: 0, from: home + 4, to: home + king_to, promo: None, kind: Kind::Castle });
    }
    out
}

/// The position after `m`, which must come from the generator.  The mover's
/// own king may be gone afterwards: legality is checked apart.
pub fn apply_move(state: &State, m: &Move) -> State {
    let mut s = state.clone();
    let white = state.turn == b'w';
    let (b, frm, to) = (m.board, m.from, m.to);
    let (board, other) = {
        let (lo, hi) = s.boards.split_at_mut(1);
        if b == 0 { (&mut lo[0], &mut hi[0]) } else { (&mut hi[0], &mut lo[0]) }
    };
    let mut piece = board[frm];
    board[frm] = 0;
    match m.kind {
        Kind::Castle => {
            let home = frm - 4;
            let (rook_from, rook_to) = if to == home + 6 { (home + 7, home + 5) } else { (home, home + 3) };
            let rook = board[rook_from];
            board[rook_from] = 0;
            other[to] = piece;
            other[rook_to] = rook;
        }
        Kind::Capture => {
            board[to] = 0;
            // The capturer passes through to `to` of the other board (empty
            // there: the generator checked) and explodes on that board.
            let (f, r) = ((to % 8) as i32, (to / 8) as i32);
            for (df, dr) in KING_STEPS {
                if on_board(f + df, r + dr) {
                    let n = at(f + df, r + dr);
                    if other[n] != 0 && other[n] != b'P' && other[n] != b'p' {
                        other[n] = 0;
                    }
                }
            }
        }
        Kind::Quiet | Kind::Double => {
            if let Some(p) = m.promo {
                piece = if white { p.to_ascii_uppercase() } else { p };
            }
            other[to] = piece;
        }
    }
    let a = &s.boards[0];
    let mut rights = String::new();
    for (right, home, king) in [('K', 0usize, b'K'), ('Q', 0, b'K'), ('k', 56, b'k'), ('q', 56, b'k')] {
        if !state.castling.contains(right) {
            continue;
        }
        let rook_sq = home + if right == 'K' || right == 'k' { 7 } else { 0 };
        if a[home + 4] == king && a[rook_sq] == (if king == b'K' { b'R' } else { b'r' }) {
            rights.push(right);
        }
    }
    s.castling = rights;
    // v1: `piece in 'Pp'` after a promotion has replaced `piece`, so a quiet
    // promotion does not reset the counter (ported as is).
    if piece == b'P' || piece == b'p' || m.kind == Kind::Capture {
        s.halfmove = 0;
    } else {
        s.halfmove = state.halfmove + 1;
    }
    if !white {
        s.fullmove = state.fullmove + 1;
    }
    s.turn = opponent(state.turn);
    s
}

fn is_legal_result(after: &State, mover: u8) -> bool {
    if king_location(after, mover).is_none() {
        return false;
    }
    if king_location(after, opponent(mover)).is_none() {
        return true;
    }
    !in_check(after, mover)
}

/// Every legal move with the position it leads to.
pub fn legal_moves_detailed(state: &State) -> Vec<(Move, State)> {
    pseudo_moves(state)
        .into_iter()
        .filter_map(|m| {
            let after = apply_move(state, &m);
            is_legal_result(&after, state.turn).then_some((m, after))
        })
        .collect()
}

pub fn legal_moves(state: &State) -> Vec<String> {
    legal_moves_detailed(state).iter().map(|(m, _)| move_text(m)).collect()
}

/// The position after the move written `text`; `IllegalMove` if it is not
/// legal here.
pub fn play(state: &State, text: &str) -> Result<State, IllegalMove> {
    legal_moves_detailed(state)
        .into_iter()
        .find(|(m, _)| move_text(m) == text)
        .map(|(_, after)| after)
        .ok_or_else(|| IllegalMove(text.to_string()))
}

// -- game end ----------------------------------------------------------------

/// `(result, reason)` when a game is over.
pub type Outcome = Option<(&'static str, &'static str)>;

/// `(result, reason)` when the game is over in `state`, else `None`.
/// `repetitions` is how many times this position has stood on the board with
/// the same side to move, this time included.
pub fn outcome(state: &State, repetitions: usize) -> Outcome {
    if king_location(state, b'w').is_none() {
        return Some(("0-1", "explosion"));
    }
    if king_location(state, b'b').is_none() {
        return Some(("1-0", "explosion"));
    }
    if legal_moves_detailed(state).is_empty() {
        if in_check(state, state.turn) {
            return Some((if state.turn == b'w' { "0-1" } else { "1-0" }, "checkmate"));
        }
        return Some(("1/2-1/2", "stalemate"));
    }
    if repetitions >= 3 {
        return Some(("1/2-1/2", "repetition"));
    }
    if state.halfmove >= 100 {
        return Some(("1/2-1/2", "fifty-move"));
    }
    None
}

/// Play `moves` from `afen`: the position and its outcome; `IllegalMove` on
/// the first illegal one or on a move after the end.
pub fn replay(moves: &[&str], afen: &str) -> Result<(State, Outcome), IllegalMove> {
    let mut state = parse(afen).map_err(|e| IllegalMove(e.0))?;
    let mut seen: std::collections::HashMap<String, usize> = [(position_hash(&state), 1)].into_iter().collect();
    for text in moves {
        if outcome(&state, seen.get(&position_hash(&state)).copied().unwrap_or(1)).is_some() {
            return Err(IllegalMove(text.to_string()));
        }
        state = play(&state, text)?;
        if state.halfmove == 0 {
            seen.clear();
        }
        *seen.entry(position_hash(&state)).or_insert(0) += 1;
    }
    let reps = seen.get(&position_hash(&state)).copied().unwrap_or(1);
    let found = outcome(&state, reps);
    Ok((state, found))
}

pub fn perft(state: &State, depth: u32) -> u64 {
    if depth == 0 {
        return 1;
    }
    let mut total = 0;
    for (_m, after) in legal_moves_detailed(state) {
        if depth == 1 {
            total += 1;
        } else if king_location(&after, opponent(state.turn)).is_none() {
            continue; // the game ended on this move: no deeper nodes
        } else {
            total += perft(&after, depth - 1);
        }
    }
    total
}
