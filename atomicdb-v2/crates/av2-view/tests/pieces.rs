//! The piece count the entropy reads (`PackedFen::pieces_after`, from the
//! parent's board alone) against the move generator, over random games.

use av2_model::{Move, PackedFen};

#[test]
fn the_pieces_after_a_move_are_the_pieces_of_the_position_it_reaches() {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    let (mut checked, mut captures, mut en_passant) = (0, 0, 0);
    for _ in 0..60 {
        let mut fen = av2_chess::start_fen();
        for _ in 0..80 {
            let moves = av2_chess::legal_moves(&fen).unwrap();
            if moves.is_empty() {
                break;
            }
            let board = PackedFen::pack(&fen).unwrap();
            let before = board.pieces().unwrap();
            assert_eq!(before as usize, av2_chess::piece_count(&fen), "{fen}");
            for uci in &moves {
                let after = av2_chess::fen_after(&fen, uci).unwrap();
                let want = av2_chess::piece_count(&after) as u32;
                assert_eq!(board.pieces_after(Move::parse(uci).unwrap()), Some(want), "{fen} {uci}");
                checked += 1;
                captures += u32::from(want < before);
            }
            en_passant += av2_chess::legal_en_passant_moves(&fen).unwrap().len();
            fen = av2_chess::canonical_fen(&av2_chess::fen_after(&fen, &moves[next(moves.len())]).unwrap());
        }
    }
    assert!(checked > 20_000 && captures > 1_000 && en_passant > 0, "{checked} moves, {captures} captures, {en_passant} en passant");
}