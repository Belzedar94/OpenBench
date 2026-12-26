"""How often is the result of an atomic K+P endgame independent of where the kings stand?

Read-only experiment on the local atomic Syzygy WDL tables (<= 6 men).  For a
random sample of pawn configurations of each pawn-only material class, probe
every valid placement of the two kings, for both sides to move, and measure how
constant the White-POV outcome (win / draw / loss; cursed and blessed = draw,
as AtomicDB reads them) is across king placements.

    python kp_independence.py <out.jsonl> [configs_per_class] [seed]
"""
import ctypes
import json
import math
import random
import sys
import time
from collections import Counter
from multiprocessing import Pool

import chess
import chess.syzygy
import chess.variant

DIRS = [r"D:\atomic-syzygy\3-4-5", r"D:\atomic-syzygy\6-wdl"]
CLASSES = [(1, 0), (1, 1), (2, 0), (2, 1), (3, 0), (2, 2), (3, 1), (4, 0)]  # (white pawns, black pawns)
PAWN_SQUARES = [sq for sq in chess.SQUARES if 1 <= chess.square_rank(sq) <= 6]


def outcome_white(wdl, turn):
    v = 1 if wdl == 2 else -1 if wdl == -2 else 0
    return v if turn == chess.WHITE else -v


def run_class(args):
    (w, b), n_configs, seed = args
    try:
        ctypes.windll.kernel32.SetPriorityClass(ctypes.windll.kernel32.GetCurrentProcess(), 0x4000)
    except Exception:
        pass
    rng = random.Random(seed * 1000 + w * 10 + b)
    tb = chess.syzygy.open_tablebase(DIRS[0], VariantBoard=chess.variant.AtomicBoard)
    tb.add_directory(DIRS[1])
    t0 = time.time()
    rows = []
    errors = 0
    seen = set()
    # A class can have fewer distinct pawn configurations than the sample asked for (KPvK has 48).
    n_configs = min(n_configs, math.comb(48, w) * math.comb(48 - w, b))
    while len(rows) < n_configs:
        squares = rng.sample(PAWN_SQUARES, w + b)
        wp, bp = frozenset(squares[:w]), frozenset(squares[w:])
        if (wp, bp) in seen:
            continue
        seen.add((wp, bp))
        base = {sq: chess.Piece(chess.PAWN, chess.WHITE) for sq in wp}
        base.update({sq: chess.Piece(chess.PAWN, chess.BLACK) for sq in bp})
        free = [sq for sq in chess.SQUARES if sq not in base]
        rec = {"w": sorted(wp), "b": sorted(bp)}
        for turn in (chess.WHITE, chess.BLACK):
            counts = Counter()
            adj = Counter()      # outcomes when the kings touch
            far = Counter()      # outcomes when both kings are >= 3 files/ranks from every pawn
            for wk in free:
                for bk in free:
                    if wk == bk:
                        continue
                    board = chess.variant.AtomicBoard(None)
                    pm = dict(base)
                    pm[wk] = chess.Piece(chess.KING, chess.WHITE)
                    pm[bk] = chess.Piece(chess.KING, chess.BLACK)
                    board.set_piece_map(pm)
                    board.turn = turn
                    if board.status() != chess.STATUS_VALID:
                        continue
                    # python-chess does not flag "the side that is NOT to move is in check" for atomic, but
                    # such a position cannot arise in play (the mover would simply take the king): leave it
                    # out.  (The first run of 1-Dec-2026 counted them; they were about 3% of the placements
                    # per attacking pawn, and Syzygy scores each as an immediate win for the side to move.)
                    if board.was_into_check():
                        continue
                    try:
                        wdl = tb.probe_wdl(board)
                    except Exception:
                        errors += 1
                        continue
                    o = outcome_white(wdl, turn)
                    counts[o] += 1
                    if chess.square_distance(wk, bk) == 1:
                        adj[o] += 1
                    if all(chess.square_distance(k, p) >= 3 for k in (wk, bk) for p in base):
                        far[o] += 1
            key = "wtm" if turn == chess.WHITE else "btm"
            rec[key] = {str(k): v for k, v in counts.items()}
            rec[key + "_adj"] = {str(k): v for k, v in adj.items()}
            rec[key + "_far"] = {str(k): v for k, v in far.items()}
        rows.append(rec)
    return {"class": f"K{'P' * w}vK{'P' * b}", "w": w, "b": b, "secs": round(time.time() - t0, 1),
            "errors": errors, "rows": rows}


def summarise(res):
    out = {"class": res["class"], "configs": len(res["rows"]), "secs": res["secs"], "errors": res["errors"]}
    for key in ("wtm", "btm"):
        const = maj99 = maj95 = 0
        total = minority = 0
        dist = Counter()
        bits = 0.0
        far_const = far_n = 0
        for r in res["rows"]:
            c = {int(k): v for k, v in r[key].items()}
            n = sum(c.values())
            if not n:
                continue
            top = max(c.values())
            total += n
            minority += n - top
            const += top == n
            maj99 += top >= 0.99 * n
            maj95 += top >= 0.95 * n
            for k, v in c.items():
                dist[k] += v
                bits += -v * math.log2(v / n)
            f = {int(k): v for k, v in r[key + "_far"].items()}
            if sum(f.values()):
                far_n += 1
                far_const += max(f.values()) == sum(f.values())
        m = len(res["rows"])
        out[key] = {
            "king_independent": round(const / m, 4), "majority>=99%": round(maj99 / m, 4),
            "majority>=95%": round(maj95 / m, 4), "exception_share_of_positions": round(minority / max(total, 1), 5),
            "order0_bits_per_position": round(bits / max(total, 1), 4),
            "white_win/draw/loss": [round(dist[1] / max(total, 1), 4), round(dist[0] / max(total, 1), 4),
                                    round(dist[-1] / max(total, 1), 4)],
            "independent_when_kings_far(>=3)": round(far_const / max(far_n, 1), 4), "far_configs": far_n,
            "positions": total,
        }
    return out


if __name__ == "__main__":
    out_path = sys.argv[1]
    n = int(sys.argv[2]) if len(sys.argv) > 2 else 200
    seed = int(sys.argv[3]) if len(sys.argv) > 3 else 1
    with Pool(4) as pool, open(out_path, "w", encoding="utf-8") as f:
        for res in pool.imap_unordered(run_class, [(c, n, seed) for c in CLASSES]):
            s = summarise(res)
            f.write(json.dumps({"summary": s}) + "\n")
            f.write(json.dumps({"detail": res}) + "\n")
            f.flush()
            print(json.dumps(s), flush=True)
