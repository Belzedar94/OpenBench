#!/usr/bin/env python3
"""v1's mate-line answers (MPV-1.1, MPV-2.1/2.2) for stored witness lines,
with v1's timing, for av2-chess's equivalence check and the D1 calibration.

Input: TSV `key, fen, status, won_line` (rows closed MATE_PV).  For each row
and each variant it runs v1's own logic.py with NO deadline (memo cleared
before every call, so the time is a cold-cache cost) and writes one line:

    {"fen", "white", "line", "variant", "verify": bool,
     "verdict", "run", "secs"}

Variants: "hint" (max_plies = len+2, hint = line: what prepare_mate_proofs
asks), "short" (max_plies = len-1, hint = line: a horizon that often fails),
"nohint" (max_plies = len+2, no hint).  Budgets: 200,000 positions for
"hint" (v1's), --budget for the others.

  python golden_mate.py --logic atomicdb/logic.py rows.tsv > mate.jsonl
"""

import argparse
import importlib.util
import json
import time

ap = argparse.ArgumentParser()
ap.add_argument('--logic', required=True)
ap.add_argument('--budget', type=int, default=5000)
ap.add_argument('--max-rows', type=int, default=100000)
ap.add_argument('rows')
args = ap.parse_args()
spec = importlib.util.spec_from_file_location('v1_logic', args.logic)
logic = importlib.util.module_from_spec(spec)
spec.loader.exec_module(logic)

n = 0
for raw in open(args.rows, encoding='utf-8'):
    parts = raw.rstrip('\n').split('\t')
    if len(parts) < 4 or not parts[3].strip():
        continue
    _key, fen, status, won_line = parts[:4]
    white = status == 'WHITE_WIN'
    line = won_line.split()
    logic.clear_caches()
    verified = logic.verify_mate_pv(fen, line, white)
    for variant, plies, hint, budget in (
            ('hint', len(line) + 2, line, 200_000),
            ('short', max(len(line) - 1, 0), line, args.budget),
            ('nohint', len(line) + 2, None, args.budget)):
        logic.clear_caches()
        t = time.perf_counter()
        verdict, run = logic.prove_forced_mate(
            fen, white, plies, budget_positions=budget, hint_pv=hint,
            return_run=True)
        secs = time.perf_counter() - t
        print(json.dumps({'fen': fen, 'white': white, 'line': line,
                          'variant': variant, 'plies': plies,
                          'budget': budget, 'verify': verified,
                          'verdict': verdict, 'run': run, 'secs': secs}))
    n += 1
    if n >= args.max_rows:
        break
