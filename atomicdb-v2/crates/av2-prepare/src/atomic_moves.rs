//! The legal moves of atomic chess and what each one leaves the opponent,
//! without playing the ordinary ones.
//!
//! shakmaty plays every move on a copy of the board to see whether it is
//! legal, and its caller plays it again to see whether it gives check.  The
//! walk of a proof does that for a hundred million moves an hour.  Here the
//! occupied squares after the move are enough, except for castling and en
//! passant, which are played.  The moves come in shakmaty's own order.

use shakmaty::variant::Atomic;
use shakmaty::{Bitboard, CastlingSide, Color, File, Move, MoveList, Piece, Position, Role, Square, attacks};
use std::ops::ControlFlow;

/// What a legal move leaves the opponent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Leaves {
    /// A king that is not attacked.
    Calm,
    Check,
    /// No king: the move ends the game.
    Nothing,
}

/// A position with both kings, as its side to move looks at it.
pub struct Look<'a> {
    pos: &'a Atomic,
    us: Color,
    occupied: Bitboard,
    king: Square,
    their_king: Square,
    /// The kings stand next to each other: no check counts.
    touching: bool,
    /// Our pieces out of these squares uncover nothing: nobody attacks our
    /// king, and it does not see them.
    free: Bitboard,
}

impl<'a> Look<'a> {
    /// `None` where a king is missing.
    pub fn new(pos: &'a Atomic) -> Option<Look<'a>> {
        let (us, board) = (pos.turn(), pos.board());
        let (king, their_king) = (board.king_of(us)?, board.king_of(!us)?);
        let occupied = board.occupied();
        let safe = board.attacks_to(king, !us, occupied).is_empty();
        let free = if safe { !attacks::queen_attacks(king, Bitboard(0)) } else { Bitboard(0) };
        Some(Look { pos, us, occupied, king, their_king, touching: attacks::king_attacks(king).contains(their_king), free })
    }

    /// What a capture takes off the board, the piece that captures too.
    fn gone(&self, from: Square, to: Square) -> Bitboard {
        (attacks::king_attacks(to) & self.occupied & !self.pos.board().pawns()).with(from).with(to)
    }

    fn played(&self, m: Move) -> Atomic {
        let mut next = self.pos.clone();
        next.play_unchecked(m);
        next
    }

    /// Whether a move of [`Look::moves`] is legal.
    fn legal(&self, m: Move) -> bool {
        let board = self.pos.board();
        match m {
            Move::Normal { role: Role::King, from, capture: None, to, .. } => {
                attacks::king_attacks(to).contains(self.their_king)
                    || board.attacks_to(to, !self.us, self.occupied.without(from).with(to)).is_empty()
            }
            Move::Normal { from, capture: None, to, .. } => {
                self.touching
                    || self.free.contains(from)
                    || board.attacks_to(self.king, !self.us, self.occupied.without(from).with(to)).is_empty()
            }
            Move::Normal { role, from, to, .. } if role != Role::King => {
                let gone = self.gone(from, to);
                !gone.contains(self.king)
                    && (self.touching
                        || gone.contains(self.their_king)
                        || (board.attacks_to(self.king, !self.us, self.occupied & !gone) & !gone).is_empty())
            }
            _ => {
                let next = self.played(m);
                next.board().king_of(self.us).is_some_and(|king| next.king_attackers(king, !self.us, next.board().occupied()).is_empty())
            }
        }
    }

    /// What a legal move leaves.
    pub fn leaves(&self, m: Move) -> Leaves {
        let board = self.pos.board();
        let check = |yes: bool| if yes { Leaves::Check } else { Leaves::Calm };
        match m {
            Move::Normal { role, from, capture: None, to, promotion } => {
                let touching = if role == Role::King { attacks::king_attacks(to).contains(self.their_king) } else { self.touching };
                if touching {
                    return Leaves::Calm;
                }
                let occupied = self.occupied.without(from).with(to);
                let piece = Piece { color: self.us, role: promotion.unwrap_or(role) };
                check(
                    attacks::attacks(to, piece, occupied).contains(self.their_king)
                        || (board.attacks_to(self.their_king, self.us, occupied) & !Bitboard::from(from)).any(),
                )
            }
            Move::Normal { role, from, to, .. } if role != Role::King => {
                let gone = self.gone(from, to);
                if gone.contains(self.their_king) {
                    return Leaves::Nothing;
                }
                check(!self.touching && (board.attacks_to(self.their_king, self.us, self.occupied & !gone) & !gone).any())
            }
            _ => {
                let next = self.played(m);
                if next.board().king_of(!self.us).is_none() { Leaves::Nothing } else { check(next.is_check()) }
            }
        }
    }

    /// Whether a legal move wins at once: the king explodes or is mated.
    pub fn wins(&self, m: Move, leaves: Leaves) -> bool {
        match leaves {
            Leaves::Calm => false,
            Leaves::Nothing => true,
            Leaves::Check => !any_legal(&self.played(m)),
        }
    }

    /// The moves by the way the pieces go, legal or not, until `f` breaks.
    fn moves(&self, mut f: impl FnMut(Move) -> ControlFlow<()>) -> ControlFlow<()> {
        let (pos, us, board) = (self.pos, self.us, self.pos.board());
        let normal = |role, from, to| Move::Normal { role, from, capture: board.role_at(to), to, promotion: None };
        let pawns = pos.our(Role::Pawn);
        if let Some(to) = pos.maybe_ep_square() {
            for from in pawns & attacks::pawn_attacks(!us, to) {
                f(Move::EnPassant { from, to })?;
            }
        }
        // To the left, to the right, one step, two steps.
        let up = us.fold_wb(8, -8);
        let left = (pawns & !Bitboard::from_file(File::A)).shift(up - 1) & pos.them();
        let right = (pawns & !Bitboard::from_file(File::H)).shift(up + 1) & pos.them();
        let one = pawns.shift(up) & !self.occupied;
        let two = one.shift(up) & us.fold_wb(Bitboard::SOUTH, Bitboard::NORTH) & !self.occupied;
        for (to_all, step) in [(left, up - 1), (right, up + 1), (one, up), (two, 2 * up)] {
            for to in to_all & !Bitboard::BACKRANKS {
                f(normal(Role::Pawn, back(to, step), to))?;
            }
            for to in to_all & Bitboard::BACKRANKS {
                let (from, capture) = (back(to, step), board.role_at(to));
                for role in [Role::Queen, Role::Rook, Role::Bishop, Role::Knight] {
                    f(Move::Normal { role: Role::Pawn, from, capture, to, promotion: Some(role) })?;
                }
            }
        }
        for role in [Role::Knight, Role::Bishop, Role::Rook, Role::Queen] {
            for from in pos.our(role) {
                for to in attacks::attacks(from, Piece { color: us, role }, self.occupied) & !pos.us() {
                    f(normal(role, from, to))?;
                }
            }
        }
        for to in attacks::king_attacks(self.king) & !self.occupied {
            f(normal(Role::King, self.king, to))?;
        }
        for side in [CastlingSide::KingSide, CastlingSide::QueenSide] {
            if let Some(m) = self.castle(side) {
                f(m)?;
            }
        }
        ControlFlow::Continue(())
    }

    /// Castling, where nothing is in the way and no square of the king's is
    /// attacked.
    fn castle(&self, side: CastlingSide) -> Option<Move> {
        let (pos, us, king) = (self.pos, self.us, self.king);
        let rook = pos.castles().rook(us, side)?;
        let attacked = |sq, occupied| pos.king_attackers(sq, !us, occupied).any();
        let to = side.king_to(us);
        let ended = self.occupied.toggled(king).toggled(rook).toggled(side.rook_to(us));
        if (pos.castles().path(us, side) & self.occupied).any() || attacked(to, ended) {
            return None;
        }
        let mut way = attacks::between(king, to).with(king).into_iter();
        (!way.any(|sq| attacked(sq, self.occupied.toggled(king)))).then_some(Move::Castle { king, rook })
    }
}

/// The square `step` before `to`.
fn back(to: Square, step: i32) -> Square {
    Square::new((to as i32 - step) as u32)
}

/// shakmaty's `legal_moves`.
pub fn legal_moves(pos: &Atomic) -> MoveList {
    let Some(look) = Look::new(pos) else { return pos.legal_moves() };
    let mut moves = MoveList::new();
    let _ = look.moves(|m| {
        if look.legal(m) {
            moves.push(m);
        }
        ControlFlow::Continue(())
    });
    moves
}

/// Whether there is a legal move.
pub fn any_legal(pos: &Atomic) -> bool {
    match Look::new(pos) {
        Some(look) => look.moves(|m| if look.legal(m) { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }).is_break(),
        None => !pos.legal_moves().is_empty(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shakmaty::CastlingMode;
    use shakmaty::fen::Fen;

    /// Every position of games at random from each of these: the same moves in
    /// the same order as shakmaty, and the same word on each as when it is
    /// played.
    fn games(most: u32) -> (u64, [u64; 3], u64) {
        let starts = [
            "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1",
            "r3k2r/pppq1ppp/2npbn2/4p3/4P3/2NPBN2/PPPQ1PPP/R3K2R w KQkq - 0 1",
            "r3k2r/8/8/8/8/8/8/R3K2R b KQkq - 0 1",
            "4k3/PPPPPPPP/8/8/8/8/pppppppp/4K3 w - - 0 1",
            "8/2p1p1p1/8/1P1P1P2/1p1p1p2/8/2P1P1P1/K6k w - - 0 1",
            "8/8/2p5/3k4/3K4/5Q2/1r6/8 w - - 0 1",
            "3q4/8/2nkb3/3r4/3R4/2NKB3/8/3Q4 b - - 0 1",
            "rnb1kb1r/pp1pp1pp/2p2p2/8/3PP3/8/P1P2PPP/3QKB1R w Kkq - 0 1",
        ];
        let (mut positions, mut left, mut played, mut seed) = (0, [0u64; 3], [0u64; 2], 0x9e37_79b9_7f4a_7c15u64);
        for game in 0..most {
            let fen: Fen = starts[game as usize % starts.len()].parse().unwrap();
            let mut pos: Atomic =
                fen.into_position(CastlingMode::Standard).or_else(shakmaty::PositionError::ignore_too_much_material).unwrap();
            for _ in 0..200 {
                let legal = pos.legal_moves();
                positions += 1;
                assert_eq!(legal_moves(&pos), legal, "{pos:?}");
                assert_eq!(any_legal(&pos), !legal.is_empty(), "{pos:?}");
                let Some(look) = Look::new(&pos) else { break };
                for &m in &legal {
                    let mut next = pos.clone();
                    next.play_unchecked(m);
                    let boom = next.board().king_of(next.turn()).is_none();
                    let truth = if boom {
                        Leaves::Nothing
                    } else if next.is_check() {
                        Leaves::Check
                    } else {
                        Leaves::Calm
                    };
                    assert_eq!(look.leaves(m), truth, "{pos:?} {m:?}");
                    let mate = next.is_check() && next.legal_moves().is_empty();
                    assert_eq!(look.wins(m, truth), boom || mate, "{pos:?} {m:?}");
                    left[truth as usize] += 1;
                    played[usize::from(mate)] += 1;
                }
                // Mostly moves that do not end the game.
                let going: Vec<Move> = legal.iter().copied().filter(|m| look.leaves(*m) != Leaves::Nothing).collect();
                if going.is_empty() {
                    break;
                }
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                pos.play_unchecked(going[(seed % going.len() as u64) as usize]);
            }
        }
        (positions, left, played[1])
    }

    #[test]
    fn they_are_the_moves_of_shakmaty() {
        let (positions, left, mates) = games(160);
        assert!(positions > 5_000 && left.iter().all(|n| *n > 500) && mates > 5, "{positions} {left:?} {mates}");
    }

    #[test]
    #[ignore = "minutes without optimizations"]
    fn they_are_the_moves_of_shakmaty_in_many_games() {
        let (positions, left, mates) = games(40_000);
        println!("{positions} positions, {left:?} moves, {mates} mates");
        assert!(positions > 1_000_000);
    }
}
