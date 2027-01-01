//! `pf::children` makes and takes back every move on one position: each child
//! must be what `get_fen` gives for the move alone, on a position of its own.

use av2_chess::pf;

/// A small generator, the same walk every time.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

fn same(fen: &str) -> Vec<(String, String)> {
    let kids = pf::children(fen).unwrap();
    let moves = pf::legal_moves(fen).unwrap();
    assert_eq!(pf::has_legal_move(fen).unwrap(), !moves.is_empty(), "{fen}");
    assert_eq!(kids.iter().map(|(m, _)| m).collect::<Vec<_>>(), moves.iter().collect::<Vec<_>>(), "{fen}");
    for (uci, after) in &kids {
        assert_eq!(*after, pf::get_fen(fen, &[uci]).unwrap(), "{fen} {uci}");
    }
    kids
}

#[test]
fn children_are_the_positions_after_each_move_alone() {
    // Castling both ways, en passant, promotions with and without a capture,
    // explosions next to kings, rooks and pawns, counters of two digits.
    for fen in [
        "r3k2r/pppq1ppp/2npbn2/2b1p3/2B1P3/2NPBN2/PPPQ1PPP/R3K2R w KQkq - 6 8",
        "r3k2r/pppq1ppp/2npbn2/2b1p3/2B1P3/2NPBN2/PPPQ1PPP/R3K2R b KQkq - 49 108",
        "rnbqkbnr/ppp1p1pp/8/3pPp2/8/8/PPPP1PPP/RNBQKBNR w KQkq f6 0 3",
        "4k3/8/8/8/3pP3/8/8/4K3 b - e3 0 1",
        "1n2k3/P1P5/8/8/8/8/p1p5/1N2K3 w - - 12 40",
        "1n2k3/P1P5/8/8/8/8/p1p5/1N2K3 b - - 12 40",
        "r3k2r/1P4P1/8/8/8/8/1p4p1/R3K2R w KQkq - 0 1",
        "8/8/8/3k4/4K3/8/3Q4/8 w - - 99 120",
        // No legal move: mate, stalemate, and a king that is gone.
        "7k/6Q1/8/8/8/8/8/K7 b - - 0 1",
        "7k/8/5RQ1/8/8/8/8/K7 b - - 0 1",
        "8/8/8/8/8/8/3Q4/K7 b - - 0 1",
    ] {
        same(fen);
    }
    let (mut rng, mut seen, mut captures) = (Rng(0x9E37_79B9_7F4A_7C15), 0, 0);
    for _ in 0..150 {
        let mut fen = pf::start_fen();
        for _ in 0..120 {
            let kids = same(&fen);
            seen += kids.len();
            if kids.is_empty() || pf::is_immediate_game_end(&fen).unwrap().0 {
                break;
            }
            let men = |f: &str| f.split(' ').next().unwrap().chars().filter(|c| c.is_alphabetic()).count();
            let next = kids[rng.below(kids.len())].1.clone();
            captures += usize::from(men(&next) < men(&fen));
            fen = next;
        }
    }
    assert!(seen > 50_000 && captures > 500, "the walks meet enough moves: {seen}, {captures} captures");
}
