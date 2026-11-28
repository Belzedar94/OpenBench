"""Run av2-prepare's certificate verifier scenarios through v1's own solve.py / survive.py.

    python atomicdb-v2/crates/av2-prepare/v1diff/run_v1_verifiers.py SCENARIOS.json OUT.json [--jobs N]

Run from the repository root.  v1's modules are imported untouched
(`atomicdb.solve`, `atomicdb.survive`; they need pyffish, not Django).  Each
scenario's answer is the report, or the rejection's message and code; any
other exception is recorded as `"<Type>: <message>"`, which is what
`apply_solve_result` stores as the reject reason.
"""

import json
import os
import sys
from multiprocessing import Pool


def _answer(sc):
    from atomicdb import solve, survive
    limits = sc.get('limits') or {}
    try:
        if sc['kind'] == 'solve':
            report = solve.verify_certificate(
                sc['text'], root_fen=sc.get('root_fen'), goal=sc.get('goal'),
                **limits)
        else:
            report = survive.verify_certificate(
                sc['text'], root_fen=sc.get('root_fen'), **limits)
        return {'ok': dict(report)}
    except solve.CertificateError as error:
        return {'err': str(error), 'code': getattr(error, 'code', None)}
    except Exception as error:  # what apply_solve_result records
        return {'err': f'{type(error).__name__}: {error}', 'code': None}


def _init():
    sys.path.insert(0, os.getcwd())


def main(src, dst, jobs):
    scenarios = json.load(open(src, encoding='utf-8'))
    with Pool(jobs, initializer=_init) as pool:
        answers = pool.map(_answer, scenarios, chunksize=4)
    out = [{'name': sc['name'], 'answer': a} for sc, a in zip(scenarios, answers)]
    with open(dst, 'w', encoding='utf-8') as handle:
        json.dump(out, handle, separators=(',', ':'), ensure_ascii=False)
    accepted = sum(1 for a in answers if 'ok' in a)
    print(f'{len(out)} scenarios, {accepted} accepted, {len(out) - accepted} rejected')


if __name__ == '__main__':
    args = [a for a in sys.argv[1:] if not a.startswith('--')]
    jobs = 8
    if '--jobs' in sys.argv:
        jobs = int(sys.argv[sys.argv.index('--jobs') + 1])
        args = [a for a in args if a != str(jobs)]
    _init()
    main(args[0], args[1], jobs)
