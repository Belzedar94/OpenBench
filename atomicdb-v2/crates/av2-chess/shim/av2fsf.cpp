/*
  AtomicDB v2: a small C ABI over the Fairy-Stockfish sources that pyffish
  0.0.89 is built from (vendored in ../fsf, see ../fsf/VENDOR.md).

  Every function mirrors one pyffish call that atomicdb/logic.py makes, with
  the same initialisation (PyInit_pyffish) and the same position set-up
  (buildPosition): variant "atomic", chess960 false, Threads.main() as the
  position's thread.  Nothing here reimplements a rule.

  Thread safety.  The global tables (piece map, attack tables, Zobrist keys,
  variant definitions) are written once, in av2fsf_init, under std::call_once,
  and only read afterwards.  Each call builds its own Position and StateInfo
  on the calling thread's stack.  The only shared object a call touches is
  Threads.main(), whose pointer Position::set stores; with NO_THREADS defined
  (build.rs) do_move no longer bumps its node counter or prefetches its
  material table.  Results are returned in a thread_local buffer that stays
  valid until the next call on the same thread.

  Scaling.  Nothing on a call's path takes a lock or writes memory another
  thread writes: no iostreams (their locale lock: see ../fsf/VENDOR.md), the
  FEN handed in and the FENs written are kept in thread_local buffers so that
  the shared heap is not asked on every call (examples/proof_threads.rs).
*/

#include <cstring>
#include <deque>
#include <memory>
#include <mutex>
#include <sstream>
#include <string>

#include "misc.h"
#include "movegen.h"
#include "types.h"
#include "bitboard.h"
#include "evaluate.h"
#include "position.h"
#include "search.h"
#include "syzygy/tbprobe.h"
#include "thread.h"
#include "tt.h"
#include "uci.h"
#include "piece.h"
#include "variant.h"
#include "apiutil.h"
#include "psqt.h"
#include "av2_fenio.h"

using namespace Stockfish;

namespace {

std::once_flag initFlag;
const Variant* atomicVariant = nullptr;
thread_local std::string outBuf;
// The FEN handed to Position::set, kept per thread so that its buffer is
// reused instead of allocated on every call (the process heap is shared).
thread_local std::string inBuf;

void init_once() {
    // PyInit_pyffish, in the same order.
    pieceMap.init();
    variants.init();
    UCI::init(Options);
    PSQT::init(variants.find(Options["UCI_Variant"])->second);
    Bitboards::init();
    Position::init();
    Bitbases::init();
    Search::init();
    Threads.set(Options["Threads"]);
    Search::clear();
    // The first buildPosition("atomic", ...) of a pyffish process.
    atomicVariant = variants.find(std::string("atomic"))->second;
    UCI::init_variant(atomicVariant);
}

// buildPosition with an empty move list.  Position::set copies what it needs
// and keeps no reference to the string.
inline void set_position(Position& pos, StateInfo& st, const char* fen) {
    inBuf.assign(fen);
    pos.set(atomicVariant, inBuf, false, &st, Threads.main());
}

inline const char* hand_out(size_t* len) {
    *len = outBuf.size();
    return outBuf.data();
}

// The check suffix of a legal move in atomic SAN, as Lichess and python-chess
// write it (FSF's own move_to_san never adds one in atomic: its gives_check
// only looks for a KING, and atomic's king is a pseudo-royal COMMONER).
//   '#'  the game is over after the move: the opponent's king exploded, or it
//        is attacked and the opponent has no legal move;
//   '+'  the opponent's king is attacked and the kings do not touch
//        (Position::checked_pseudo_royals: FSF's own atomic check);
//   0    otherwise (no extra mark for explosion threats).
inline char atomic_check_suffix(Position& pos, Move m) {
    StateInfo st;
    pos.do_move(m, st);
    Color them = pos.side_to_move();
    char s = 0;
    if (!pos.count<COMMONER>(them))
        s = '#';
    else if (pos.checked_pseudo_royals(them))
        s = MoveList<LEGAL>(pos).size() ? '+' : '#';
    pos.undo_move(m);
    return s;
}

} // namespace

extern "C" {

int av2fsf_init(void) {
    try {
        std::call_once(initFlag, init_once);
        return atomicVariant ? 0 : -1;
    } catch (...) {
        return -2;
    }
}

// engine_info(), as pyffish.info().  The banner embeds __DATE__; builds made
// with -Brepro (cc-rs on MSVC) have no date and engine_info() throws on it,
// so the banner then names the vendored commit instead.
const char* av2fsf_info(size_t* len) {
    try {
        outBuf = engine_info();
    } catch (...) {
        outBuf = "Fairy-Stockfish b523fd1d LB by Fabian Fichter";
    }
    return hand_out(len);
}

// pf.start_fen('atomic').
const char* av2fsf_start_fen(size_t* len) {
    outBuf = atomicVariant->startFen;
    return hand_out(len);
}

// pf.validate_fen(fen, 'atomic'): FEN::FEN_OK (1) or a negative code.
int av2fsf_validate_fen(const char* fen) {
    try {
        return int(FEN::validate_fen(std::string(fen), atomicVariant, false));
    } catch (...) {
        return -100;
    }
}

// pf.legal_moves('atomic', fen, []): UCI moves in movegen order, separated by
// one space.  Returns the number of moves, or -1 on an exception.
int av2fsf_legal_moves(const char* fen, const char** out, size_t* len) {
    try {
        StateInfo st;
        Position pos;
        set_position(pos, st, fen);
        outBuf.clear();
        int n = 0;
        for (const auto& m : MoveList<LEGAL>(pos)) {
            if (n++)
                outBuf.push_back(' ');
            outBuf += UCI::move(pos, m);
        }
        *out = hand_out(len);
        return n;
    } catch (...) {
        return -1;
    }
}

// len(pf.legal_moves('atomic', fen, [])): the same movegen, without the
// move strings.  Returns the number of moves, or -1 on an exception.
int av2fsf_legal_move_count(const char* fen) {
    try {
        StateInfo st;
        Position pos;
        set_position(pos, st, fen);
        return int(MoveList<LEGAL>(pos).size());
    } catch (...) {
        return -1;
    }
}

// len(pf.legal_moves('atomic', fen, [])) > 0: generate<LEGAL> (movegen.cpp)
// up to its first legal move.  1, 0, or -1 on an exception.
int av2fsf_has_legal_move(const char* fen) {
    try {
        StateInfo st;
        Position pos;
        set_position(pos, st, fen);
        if (pos.is_immediate_game_end())
            return 0;
        ExtMove list[MAX_MOVES];
        const ExtMove* end = pos.checkers() ? generate<EVASIONS>(pos, list) : generate<NON_EVASIONS>(pos, list);
        for (const ExtMove* m = list; m != end; ++m)
            if (pos.legal(*m) && !pos.virtual_drop(*m))
                return 1;
        return 0;
    } catch (...) {
        return -1;
    }
}

// pf.get_fen('atomic', fen, moves): moves separated by single spaces (may be
// empty).  Returns 0, or k > 0 when the k-th move (1-based) is not legal
// (pyffish raises ValueError there), or -1 on an exception.
int av2fsf_get_fen(const char* fen, const char* moves, const char** out, size_t* len) {
    try {
        StateListPtr states(new std::deque<StateInfo>(1));
        Position pos;
        set_position(pos, states->back(), fen);
        std::istringstream ss{std::string(moves)};
        std::string token;
        int k = 0;
        while (ss >> token) {
            ++k;
            Move m = UCI::to_move(pos, token);
            if (m == MOVE_NONE)
                return k;
            states->emplace_back();
            pos.do_move(m, states->back());
        }
        outBuf = pos.fen(false, false, 0);
        *out = hand_out(len);
        return 0;
    } catch (...) {
        return -1;
    }
}

// Every legal move with the FEN after it, as pf.get_fen(fen, [uci]) gives it:
// "uci fen\n" per move, movegen order.  The position is set up once and every
// move is made and taken back on it: the same FENs as a separate pyffish call
// per move (tests/children.rs, examples/children_dump.rs), without parsing the
// parent's FEN again for each.  Returns the number of moves, or -1 on an
// exception.
int av2fsf_children(const char* fen, const char** out, size_t* len) {
    try {
        StateInfo st;
        Position pos;
        set_position(pos, st, fen);
        outBuf.clear();
        int n = 0;
        StateInfo st1;
        for (const auto& m : MoveList<LEGAL>(pos)) {
            outBuf += UCI::move(pos, m);
            outBuf.push_back(' ');
            pos.do_move(m, st1);
            std::string f = pos.fen(false, false, 0);
            pos.undo_move(m);
            outBuf += f;
            fenout_spare() = std::move(f);  // av2_fenio.h: no allocation per child
            outBuf.push_back('\n');
            ++n;
        }
        *out = hand_out(len);
        return n;
    } catch (...) {
        return -1;
    }
}

// pf.is_immediate_game_end('atomic', fen, []): returns 1/0, result in *result;
// -1 on an exception.  When the game does not end, pyffish hands back an
// uninitialised Value (0 on production, measured); here it is always 0.
int av2fsf_is_immediate_game_end(const char* fen, int* result) {
    try {
        StateInfo st;
        Position pos;
        set_position(pos, st, fen);
        Value r = VALUE_ZERO;
        bool end = pos.is_immediate_game_end(r);
        *result = int(r);
        return end ? 1 : 0;
    } catch (...) {
        return -1;
    }
}

// pf.game_result('atomic', fen, []) (side-to-move POV).  Returns 0, or -1 on
// an exception.  Like pyffish, it does not check that the position has no
// legal move (pyffish only asserts it, and is built with NDEBUG).
int av2fsf_game_result(const char* fen, int* result) {
    try {
        StateInfo st;
        Position pos;
        set_position(pos, st, fen);
        Value r = VALUE_NONE;
        bool end = pos.is_immediate_game_end(r);
        if (!end)
            r = pos.checkers() ? pos.checkmate_value() : pos.stalemate_value();
        *result = int(r);
        return 0;
    } catch (...) {
        return -1;
    }
}

// pf.get_san('atomic', fen, move) (chess960 false, the variant's default
// notation): the move in SAN, as v1's pages print it.  Returns 0, 1 when the
// move is not legal here (pyffish would print garbage), or -1 on an exception.
int av2fsf_san(const char* fen, const char* uci, const char** out, size_t* len) {
    try {
        StateInfo st;
        Position pos;
        set_position(pos, st, fen);
        // UCI::to_move takes a non-const std::string&: a temporary does not
        // bind to it (g++ refuses; MSVC accepts it as an extension).
        std::string move(uci);
        Move m = UCI::to_move(pos, move);
        if (m == MOVE_NONE)
            return 1;
        outBuf = SAN::move_to_san(pos, m, default_notation(pos.variant()));
        *out = hand_out(len);
        return 0;
    } catch (...) {
        return -1;
    }
}

// av2fsf_san with the atomic check suffix ('+' or '#', atomic_check_suffix)
// appended: the SAN the pages show.  Same return codes as av2fsf_san.
int av2fsf_san_plus(const char* fen, const char* uci, const char** out, size_t* len) {
    try {
        StateInfo st;
        Position pos;
        set_position(pos, st, fen);
        std::string move(uci);
        Move m = UCI::to_move(pos, move);
        if (m == MOVE_NONE)
            return 1;
        outBuf = SAN::move_to_san(pos, m, default_notation(pos.variant()));
        if (char s = atomic_check_suffix(pos, m))
            outBuf.push_back(s);
        *out = hand_out(len);
        return 0;
    } catch (...) {
        return -1;
    }
}

// The atomic check suffixes of several moves of one position (the position is
// set up once): moves separated by single spaces; one byte per move out, '+',
// '#', '-' (none) or '?' (not legal here).  Returns the number of moves, or -1
// on an exception.
int av2fsf_check_suffixes(const char* fen, const char* moves, const char** out, size_t* len) {
    try {
        StateInfo st;
        Position pos;
        set_position(pos, st, fen);
        outBuf.clear();
        // The legal moves once (UCI::to_move would generate them per move).
        std::vector<std::pair<std::string, Move>> legal;
        for (const auto& m : MoveList<LEGAL>(pos))
            legal.emplace_back(UCI::move(pos, m), m);
        std::istringstream ss{std::string(moves)};
        std::string token;
        while (ss >> token) {
            // UCI::to_move's normalisation (atomic has no pass moves).
            if (token.length() == 5) {
                if (token[4] == '=')
                    token.pop_back();
                else
                    token[4] = char(tolower(token[4]));
            }
            Move m = MOVE_NONE;
            for (const auto& [u, lm] : legal)
                if (u == token) {
                    m = lm;
                    break;
                }
            if (m == MOVE_NONE)
                outBuf.push_back('?');
            else {
                char s = atomic_check_suffix(pos, m);
                outBuf.push_back(s ? s : '-');
            }
        }
        *out = hand_out(len);
        return int(outBuf.size());
    } catch (...) {
        return -1;
    }
}

// The atomic check suffix alone: returns '+' or '#' (as an int), 0 for none,
// 1 when the move is not legal here, or -1 on an exception.
int av2fsf_check_suffix(const char* fen, const char* uci) {
    try {
        StateInfo st;
        Position pos;
        set_position(pos, st, fen);
        std::string move(uci);
        Move m = UCI::to_move(pos, move);
        if (m == MOVE_NONE)
            return 1;
        return int(atomic_check_suffix(pos, m));
    } catch (...) {
        return -1;
    }
}

} // extern "C"