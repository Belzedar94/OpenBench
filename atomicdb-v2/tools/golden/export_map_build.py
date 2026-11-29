"""v1's own map build on a synthetic tree (a throw-away Django test).

Run it from the repository root as part of v1's suite, never deploy it:

    copy atomicdb-v2/tools/golden/export_map_build.py atomicdb/test_zz_v2map_export.py
    python manage.py test atomicdb.test_zz_v2map_export
    del atomicdb/test_zz_v2map_export.py

Expands real Atomic positions from the start (every move to ply 2, then the
moves of the first 24 ply-2 positions, then of the first 8 ply-3 ones),
gives each position deterministic values derived from its key (evals,
backed values, proven statuses, tombstoned priorities, float engine times,
open tasks), runs v1's ``bounded_database_rows`` + ``build_snapshot_data``
(``build_snapshot_from_database`` without its Postgres session) at several
budgets with a fixed clock, and writes the input rows and what v1 published
to ``map-build-expected.jsonl.gz`` next to the api-golden fixture, for
``crates/av2-map/tests/build_golden.rs``.
"""

from datetime import datetime, timezone
import gzip
import hashlib
import json
from pathlib import Path

from . import conquest_map, logic
from .models import AnalysisTask, Edge, Position
from .testing import TestCase

GOLDEN = Path(__file__).resolve().parent.parent / 'atomicdb-v2' / 'tests' / 'golden' / 'v1-20261128'
CLOCK = datetime(2026, 11, 28, 12, 0, 0, 123456, tzinfo=timezone.utc)
BUDGETS = (1_000_000, 700, 450, 60, 21, 20, 1)
FULL = (1_000_000, 60)


def _h(key, salt):
    return int.from_bytes(hashlib.sha256(f'{salt}:{key}'.encode()).digest()[:8], 'big')


def _values(key, expanded):
    status, closure, proof = 'UNKNOWN', None, None
    pick = _h(key, 'status') % 40
    if pick == 0:
        status, closure, proof = 'WHITE_WIN', 'MINIMAX', 'ANDOR'
    elif pick == 1:
        status, closure, proof = 'BLACK_WIN', 'MATE_PV', 'ENGINE'
    elif pick == 2:
        status, closure, proof = 'DRAW', 'TERMINAL', None
    elif pick == 3:
        status, closure, proof = 'WHITE_WIN', 'SOLVE', 'TB_LINE'
    elif pick == 4:
        status, closure, proof = 'BLACK_WIN', 'TB', 'DISPUTED'
    evals = _h(key, 'eval')
    eval_cp = None if evals % 9 == 0 else int(evals % 1601) - 800
    backed = None if _h(key, 'backed') % 3 else int(_h(key, 'bv') % 1201) - 600
    nodes = 0 if _h(key, 'n0') % 4 == 0 else int(_h(key, 'nodes') % 3_000_000_000)
    seconds = 0.0 if nodes == 0 else (_h(key, 'secs') % 10_000_000) / 997.0
    priority = -1e9 if _h(key, 'tomb') % 11 == 0 else (_h(key, 'prio') % 100_000) / 7.0 - 5000.0
    return {
        'eval_cp': eval_cp,
        'backed_eval': backed,
        'status': status,
        'closure': closure,
        'proof': proof,
        'best_move': None,
        'depth_invested': int(_h(key, 'depth') % 60),
        'nodes_invested': nodes,
        'time_invested': seconds,
        'visits': int(_h(key, 'visits') % 9),
        'priority': priority,
        'expanded': expanded,
    }


class ExportV1MapBuild(TestCase):

    def test_export(self):
        start = logic.start_fen()
        fens = {logic.key_of(start): start}
        edges = []
        frontier = [start]
        widths = (None, None, 24, 8)
        for width in widths:
            nxt = []
            for fen in (frontier if width is None else frontier[:width]):
                parent = logic.key_of(fen)
                for uci in logic.legal_moves(fen):
                    child_fen = logic.apply_move(fen, uci)
                    child = logic.key_of(child_fen)
                    edges.append((parent, child, uci))
                    if child not in fens:
                        fens[child] = child_fen
                        nxt.append(child_fen)
            frontier = nxt
        parents = {e[0] for e in edges}
        rows = []
        for key in sorted(fens):
            row = {'key': key, 'fen': fens[key], **_values(key, key in parents)}
            if row['eval_cp'] is not None and _h(key, 'best') % 2:
                moves = logic.legal_moves(fens[key])
                if moves:
                    row['best_move'] = moves[_h(key, 'bm') % len(moves)]
            rows.append(row)
        AnalysisTask.objects.all().delete()
        Edge.objects.all().delete()
        Position.objects.bulk_create([Position(**r) for r in rows], batch_size=500, update_conflicts=True, unique_fields=['key'], update_fields=[f for f in rows[0] if f != 'key'])
        Edge.objects.bulk_create([
            Edge(parent_id=p, child_id=c, move_uci=u) for p, c, u in edges
        ], batch_size=500)
        keys = sorted(fens)
        tasks = []
        for index, key in enumerate(keys):
            if index % 37 == 0:
                tasks.append((key, 'LEASED'))
            if index % 53 == 0:
                tasks.append((key, 'PENDING'))
            if index == 106:
                tasks.append((key, 'PENDING'))
        tasks.append((keys[5], 'COMPLETED'))
        generation = {}
        for key, state in tasks:
            generation[key] = generation.get(key, -1) + 1
            AnalysisTask.objects.create(
                position_id=key, budget_nodes=128_000_000, state=state,
                generation=generation[key],
                machine='worker' if state == 'LEASED' else '')

        def build(budget, prior=None):
            p_rows, p_edges, p_tasks, projection = conquest_map.bounded_database_rows(
                max_positions=budget)
            return conquest_map.build_snapshot_data(
                p_rows, p_edges, p_tasks, prior_snapshot=prior,
                generated_at=CLOCK, projection=projection)

        out = []
        full = None
        for budget in BUDGETS:
            snapshot = build(budget)
            out.append({
                'kind': 'build',
                'max_positions': budget,
                'id': snapshot['snapshot']['id'],
                'positions': snapshot['snapshot']['positions'],
                'projection': snapshot['snapshot'].get('projection'),
                'snapshot': (conquest_map._canonical_json(snapshot).decode('utf-8')
                             if budget in FULL else None),
            })
            if budget == 1_000_000:
                full = snapshot
        # A rebuild against a prior whose display parent was flipped, for
        # every node with another minimum-depth parent, to that alternative
        # (with a marker SAN, to show the reuse of the prior's SAN).
        flipped = json.loads(json.dumps(full))
        incoming = {}
        for p, c, u in edges:
            incoming.setdefault(c, []).append((p, u))
        changed = 0
        for key, node in flipped['nodes'].items():
            if node['r'] is None:
                continue
            for parent, move in sorted(incoming.get(key, ())):
                candidate = flipped['nodes'].get(parent)
                if (parent != node['r'] and candidate is not None
                        and candidate['d'] + 1 == node['d']):
                    node['r'] = parent
                    node['u'] = move
                    node['a'] = 'PRIOR-' + move
                    changed += 1
                    break
        rebuilt = build(1_000_000, prior=flipped)
        out.append({
            'kind': 'rebuild',
            'max_positions': 1_000_000,
            'prior_flipped': changed,
            'prior_snapshot': conquest_map._canonical_json(flipped).decode('utf-8'),
            'id': rebuilt['snapshot']['id'],
            'positions': rebuilt['snapshot']['positions'],
            'projection': rebuilt['snapshot'].get('projection'),
            'snapshot': None,
        })
        meta = {
            'kind': 'meta',
            'generated_at': CLOCK.isoformat(timespec='microseconds').replace('+00:00', 'Z'),
            'root_key': logic.key_of(start),
        }
        with gzip.GzipFile(GOLDEN / 'map-build-expected.jsonl.gz', 'wb', compresslevel=9, mtime=0) as stream:
            def put(obj):
                stream.write((json.dumps(obj, ensure_ascii=False) + '\n').encode('utf-8'))
            put(meta)
            for row in rows:
                put({'kind': 'position', 'row': row})
            for p, c, u in edges:
                put({'kind': 'edge', 'parent': p, 'child': c, 'move_uci': u})
            for key, state in tasks:
                put({'kind': 'task', 'position': key, 'state': state})
            for item in out:
                put(item)
        print(len(rows), 'positions', len(edges), 'edges', len(tasks), 'tasks')
        print('\n'.join(
            f"{o['kind']} {o['max_positions']} id={o['id']} positions={o['positions']} {o['projection']}"
            for o in out))
        print('flipped', changed)



