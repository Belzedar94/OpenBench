"""King-independence of atomic K+P endgames by pawn STRUCTURE (follow-up asked by jean_heibig, 1-Dec-2026).

Read-only experiment on the local atomic Syzygy WDL tables.  Two material classes with a White majority:

  2v1  KPPvKP   (5 men)
  3v1  KPPPvKP  (6 men, WDL)

Every pawn configuration is classed by how the black pawn stands relative to the white pawns:

  ram        a white pawn stands directly in front of the black pawn on its file (both are blocked)
  opposed    a white pawn stands on the black pawn's file, facing it, with at least one empty square between
  passed-by  white pawns on the black pawn's file exist, but all of them are already past it
  no-shared  no white pawn on the black pawn's file

and by whether the occupied files are contiguous (a "cluster").  For each configuration every valid placement
of the two kings is probed, for both sides to move.  Outcomes are White's: win / draw / loss, with cursed wins
and blessed losses read as draws (as AtomicDB reads them).

    python kp_structures.py <out.json> [procs] [seed]

2v1: ram and opposed are exhaustive; passed-by and no-shared are random samples.  3v1: random samples per class.
"""
import ctypes
import json
import random
import sys
import time
from collections import Counter, defaultdict
from itertools import combinations
from multiprocessing import Pool

import chess
import chess.syzygy
import chess.variant

DIRS = [r"D:\atomic-syzygy\3-4-5", r"D:\atomic-syzygy\6-wdl"]
PAWN_SQUARES = [sq for sq in chess.SQUARES if 1 <= chess.square_rank(sq) <= 6]
SAMPLE_2V1 = {"passed-by": 800, "no-shared": 800}              # ram, opposed: exhaustive
SAMPLE_3V1 = {"ram": 1000, "opposed": 1000, "passed-by": 500, "no-shared": 500}
MIN_COMMIT_GB_START = 3.0      # the tower shares its memory: do not start, or go on, when it is short
MIN_COMMIT_GB_RUN = 1.5
TAGS = ("kings_touch", "bk_in_front_of_wp", "bk_next_to_pawn", "wk_next_to_bp", "other")

_tb = None


def free_commit_gb():
    """Commit charge still available system-wide (Windows); a large number elsewhere."""
    try:
        class Status(ctypes.Structure):
            _fields_ = [("dwLength", ctypes.c_ulong), ("dwMemoryLoad", ctypes.c_ulong),
                        ("ullTotalPhys", ctypes.c_ulonglong), ("ullAvailPhys", ctypes.c_ulonglong),
                        ("ullTotalPageFile", ctypes.c_ulonglong), ("ullAvailPageFile", ctypes.c_ulonglong),
                        ("ullTotalVirtual", ctypes.c_ulonglong), ("ullAvailVirtual", ctypes.c_ulonglong),
                        ("ullAvailExtendedVirtual", ctypes.c_ulonglong)]
        s = Status()
        s.dwLength = ctypes.sizeof(Status)
        ctypes.windll.kernel32.GlobalMemoryStatusEx(ctypes.byref(s))
        return s.ullAvailPageFile / 2 ** 30
    except Exception:
        return 1e9


def structure(wp, bp):
    """(class, contiguous) of a configuration with exactly one black pawn."""
    (b,) = bp
    fb, rb = chess.square_file(b), chess.square_rank(b)
    same = [chess.square_rank(w) for w in wp if chess.square_file(w) == fb]
    if not same:
        cls = "no-shared"
    elif rb - 1 in same:
        cls = "ram"
    elif any(r < rb for r in same):
        cls = "opposed"
    else:
        cls = "passed-by"
    files = sorted({chess.square_file(s) for s in list(wp) + [b]})
    contiguous = files[-1] - files[0] == len(files) - 1
    return cls, contiguous


def init_worker():
    global _tb
    try:
        ctypes.windll.kernel32.SetPriorityClass(ctypes.windll.kernel32.GetCurrentProcess(), 0x4000)
    except Exception:
        pass
    _tb = chess.syzygy.open_tablebase(DIRS[0], VariantBoard=chess.variant.AtomicBoard)
    _tb.add_directory(DIRS[1])


def tag(wk, bk, wp, bp):
    """Why might the kings matter here?  First matching tag wins."""
    if chess.square_distance(wk, bk) == 1:
        return "kings_touch"
    for w in wp:
        if chess.square_file(bk) == chess.square_file(w) and chess.square_rank(bk) > chess.square_rank(w):
            return "bk_in_front_of_wp"
    if any(chess.square_distance(bk, p) == 1 for p in list(wp) + list(bp)):
        return "bk_next_to_pawn"
    if any(chess.square_distance(wk, p) == 1 for p in bp):
        return "wk_next_to_bp"
    return "other"


def run_config(job):
    material, wp, bp = job
    cls, contiguous = structure(wp, bp)
    base = {sq: chess.Piece(chess.PAWN, chess.WHITE) for sq in wp}
    base.update({sq: chess.Piece(chess.PAWN, chess.BLACK) for sq in bp})
    free = [sq for sq in chess.SQUARES if sq not in base]
    rec = {"material": material, "class": cls, "contiguous": contiguous, "errors": 0}
    for turn, key in ((chess.WHITE, "wtm"), (chess.BLACK, "btm")):
        results = []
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
                # python-chess does not flag "the side that is NOT to move is in check" for atomic, but such a
                # position cannot arise in play (the mover would simply take the king): leave it out.
                if board.was_into_check():
                    continue
                try:
                    wdl = _tb.probe_wdl(board)
                except Exception:
                    rec["errors"] += 1
                    continue
                v = 1 if wdl == 2 else -1 if wdl == -2 else 0
                results.append((wk, bk, v if turn == chess.WHITE else -v))
        counts = Counter(o for _, _, o in results)
        n = len(results)
        major = max(counts, key=lambda k: (counts[k], k)) if n else 0
        tags = Counter(tag(wk, bk, wp, bp) for wk, bk, o in results if o != major)
        not_win_tags = Counter(tag(wk, bk, wp, bp) for wk, bk, o in results if o != 1)
        rec[key] = {"n": n, "w": counts[1], "d": counts[0], "l": counts[-1], "major": major,
                    "minority_tags": dict(tags), "not_win_tags": dict(not_win_tags)}
    return rec


def jobs(seed):
    rng = random.Random(seed)
    out = []
    # 2v1: enumerate everything, keep ram and opposed whole, sample the rest.
    pools = defaultdict(list)
    for wp in combinations(PAWN_SQUARES, 2):
        for b in PAWN_SQUARES:
            if b in wp:
                continue
            pools[structure(wp, (b,))[0]].append(("2v1", wp, (b,)))
    population = {"2v1": {k: len(v) for k, v in pools.items()}}
    for cls, items in pools.items():
        if cls in SAMPLE_2V1 and len(items) > SAMPLE_2V1[cls]:
            items = rng.sample(items, SAMPLE_2V1[cls])
        out.extend(items)
    # 3v1: rejection sampling from uniform configurations until every class has its quota.
    need = dict(SAMPLE_3V1)
    seen = set()
    drawn = Counter()
    while any(v > 0 for v in need.values()):
        sq = rng.sample(PAWN_SQUARES, 4)
        wp, b = tuple(sorted(sq[:3])), sq[3]
        if (wp, b) in seen:
            continue
        seen.add((wp, b))
        cls = structure(wp, (b,))[0]
        drawn[cls] += 1
        if need[cls] > 0:
            need[cls] -= 1
            out.append(("3v1", wp, (b,)))
    total = sum(drawn.values())
    population["3v1_share_of_uniform_draws"] = {k: round(v / total, 4) for k, v in drawn.items()}
    return out, population


def aggregate(recs):
    """Per (material, class, contiguity, side to move): all structures, and the White-winning ones."""
    groups = defaultdict(list)
    for r in recs:
        for cont in ("all", "contiguous" if r["contiguous"] else "split"):
            groups[(r["material"], r["class"], cont)].append(r)
        groups[(r["material"], "ANY", "all")].append(r)
    table = []
    for (material, cls, cont), rows in sorted(groups.items()):
        for key in ("wtm", "btm"):
            row = {"material": material, "class": cls, "files": cont, "stm": key, "configs": len(rows)}
            tot = minority = const = 0
            ww_n = ww_const = ww_tot = ww_notwin = ww99 = 0
            tags = Counter()
            wtags = Counter()
            wdl = Counter()
            for r in rows:
                s = r[key]
                n = s["n"]
                if not n:
                    continue
                top = max(s["w"], s["d"], s["l"])
                tot += n
                minority += n - top
                const += top == n
                wdl.update({"w": s["w"], "d": s["d"], "l": s["l"]})
                tags.update(s["minority_tags"])
                if s["major"] == 1:
                    ww_n += 1
                    ww_const += s["w"] == n
                    ww99 += s["w"] >= 0.99 * n
                    ww_tot += n
                    ww_notwin += n - s["w"]
                    wtags.update(s["not_win_tags"])
            row["king_independent_pct"] = round(100 * const / len(rows), 1)
            row["placements_disagreeing_pct"] = round(100 * minority / max(tot, 1), 2)
            row["white_wdl_pct"] = [round(100 * wdl[k] / max(tot, 1), 1) for k in ("w", "d", "l")]
            row["minority_tags_pct"] = {t: round(100 * tags[t] / max(minority, 1), 1) for t in TAGS}
            row["white_winning"] = {
                "configs": ww_n, "share_of_class_pct": round(100 * ww_n / len(rows), 1),
                "king_independent_pct": round(100 * ww_const / max(ww_n, 1), 1),
                "at_least_99pct_wins_pct": round(100 * ww99 / max(ww_n, 1), 1),
                "placements_not_won_pct": round(100 * ww_notwin / max(ww_tot, 1), 2),
                "not_won_tags_pct": {t: round(100 * wtags[t] / max(ww_notwin, 1), 1) for t in TAGS},
            }
            table.append(row)
    return table


if __name__ == "__main__":
    out_path = sys.argv[1]
    procs = int(sys.argv[2]) if len(sys.argv) > 2 else 8
    seed = int(sys.argv[3]) if len(sys.argv) > 3 else 20261201
    work, population = jobs(seed)
    if len(sys.argv) > 4:      # smoke test: a random subset of the job list
        work = random.Random(seed).sample(work, int(sys.argv[4]))
    print("configurations:", len(work), "population:", json.dumps(population), flush=True)
    if free_commit_gb() < MIN_COMMIT_GB_START:
        sys.exit(f"not starting: only {free_commit_gb():.1f} GB of commit charge free")
    t0 = time.time()
    recs = []
    with Pool(procs, initializer=init_worker) as pool:
        for i, rec in enumerate(pool.imap_unordered(run_config, work, chunksize=8), 1):
            recs.append(rec)
            if i % 100 == 0 and free_commit_gb() < MIN_COMMIT_GB_RUN:
                pool.terminate()
                sys.exit(f"stopped at {i}/{len(work)}: only {free_commit_gb():.1f} GB of commit charge free")
            if i % 500 == 0:
                print(f"{i}/{len(work)} {time.time() - t0:.0f}s commit free {free_commit_gb():.1f} GB", flush=True)
    table = aggregate(recs)
    result = {"seed": seed, "configs": len(recs), "errors": sum(r["errors"] for r in recs),
              "secs": round(time.time() - t0), "population": population, "table": table}
    with open(out_path, "w", encoding="utf-8") as f:
        json.dump(result, f, indent=1)
    for row in table:
        if row["files"] == "all":
            w = row["white_winning"]
            print(f'{row["material"]} {row["class"]:10s} {row["stm"]} n={row["configs"]:5d} '
                  f'indep {row["king_independent_pct"]:5.1f}% disagree {row["placements_disagreeing_pct"]:6.2f}% | '
                  f'W-winning {w["configs"]:5d} ({w["share_of_class_pct"]:5.1f}%) indep {w["king_independent_pct"]:5.1f}% '
                  f'not-won {w["placements_not_won_pct"]:6.2f}%', flush=True)
