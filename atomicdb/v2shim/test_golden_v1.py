"""The v1 oracle for golden cases: replay a recorded climb on v1 itself, in
isolation, from exactly the rows v2 started from.

    av2-golden --explain CASE_ID PATH   (with AV2_GOLDEN_EXPORT=DIR)   -> DIR/<id>.json
    ATOMICDB_GOLDEN_ORACLE=DIR python manage.py test atomicdb.v2shim.test_golden_v1

For every exported case it loads the positions and edges into the test
database, the case's seed rows into ``PropagationSeed`` and its
``ATOMICDB_*`` settings, runs v1's ``propagation_queue.drain_batch`` with the
queue arms that follow the climb switched off (v2's adapter does not run
them either), and compares the columns a climb writes three ways:

* v1 isolated vs v2: equal means v2 ports v1's rules on these inputs; a
  difference is a port difference (a candidate bug for the rules port);
* v1 isolated vs v1 recorded: a difference means production's v1 saw more
  than the case holds (another transaction's commit, the recheck after the
  commit) - a capture gap, not a rule difference.

Positions the case read without a FEN get a placeholder with White to move,
as the v2 loader does (the side to move then matches on both sides).

Python's set order (the cascade frontier, owner decision D3) changes with
``PYTHONHASHSEED``: run it under a few seeds; a difference with v2 under
some seeds and not under others is v1's own nondeterminism.  Results go to
``DIR/oracle-<PYTHONHASHSEED>.json``.

Skipped unless ``ATOMICDB_GOLDEN_ORACLE`` names a directory.
"""

import glob
import json
import os
from contextlib import ExitStack
from unittest import mock, skipUnless

from django.test import override_settings
from django.utils import timezone

from ..models import Edge, Position, ProofCampaign, PropagationSeed
from ..testing import TestCase

ORACLE_DIR = os.environ.get('ATOMICDB_GOLDEN_ORACLE', '')
PLACEHOLDER_FEN = '8/8/8/8/8/8/8/8 w - - 0 1'
CLIMB_WRITES = ('status', 'closure', 'proof', 'best_move', 'mate_in', 'clock_slack',
                'backed_eval', 'backed_move', 'backed_plies', 'backed_nodes')
# The arms after the climb (queue model) and the closure side effects that
# need the task model: v2's climb adapter does not run them.
ARMS = ('atomicdb.ingest._uncertainty_expand', 'atomicdb.ingest._witness_refuted_revisit',
        'atomicdb.ingest._queue_value_cascade', 'atomicdb.idle_repair.queue_from_landing',
        'atomicdb.autosolve.queue_from_landing')
FIELDS = None


def _fields():
    global FIELDS
    if FIELDS is None:
        FIELDS = {f.attname for f in Position._meta.concrete_fields}
    return FIELDS


def _load(case):
    rows = []
    for r in case['positions']:
        row = {k: v for k, v in r.items() if k in _fields() and k != 'campaign_id'}
        row['fen'] = row.get('fen') or PLACEHOLDER_FEN
        if row.get('analysis_passes') is None:
            row['analysis_passes'] = []
        rows.append(Position(**row))
    Position.objects.bulk_create(rows, batch_size=500)
    Edge.objects.bulk_create([Edge(parent_id=e['parent'], move_uci=e['move'], child_id=e['child'])
                              for e in case['edges']], batch_size=500)
    for s in case.get('seed_rows') or []:
        payload = s.get('payload')
        if isinstance(payload, str):
            payload = json.loads(payload)
        PropagationSeed.objects.create(position_id=s['position_id'], source=s.get('source') or '',
                                       payload=payload or {},
                                       next_attempt_at=timezone.now())


def _settings(case):
    out = {}
    for name, value in (case.get('settings') or {}).items():
        if name.startswith('ATOMICDB_') and name not in ('ATOMICDB_DATABASE_ALIAS',) and not isinstance(value, dict):
            out[name] = value
    return out


def _norm(col, value):
    if col in ('closure', 'proof', 'best_move', 'backed_move') and value == '':
        return None
    return value


@skipUnless(ORACLE_DIR, 'set ATOMICDB_GOLDEN_ORACLE to a directory of exported cases')
class GoldenOracle(TestCase):

    def test_cases(self):
        from .. import propagation_queue
        report = {}
        for path in sorted(glob.glob(os.path.join(ORACLE_DIR, '*.json'))):
            if os.path.basename(path).startswith('oracle'):
                continue
            with open(path, encoding='utf-8-sig') as handle:
                case = json.load(handle)
            with self.subTest(case=case['id']):
                sid = self._replay(case, propagation_queue)
                report[case['id']] = sid
        name = f"oracle-{os.environ.get('PYTHONHASHSEED', 'random')}.json"
        with open(os.path.join(ORACLE_DIR, name), 'w', encoding='utf-8') as handle:
            json.dump(report, handle, indent=1, sort_keys=True)
        for cid, r in report.items():
            print(f"{cid}: v1-isolated vs v2 {r['v1iso_vs_v2']} differ, "
                  f"v1-isolated vs v1-recorded {r['v1iso_vs_v1rec']} differ, drain={r['drain']}")

    def _replay(self, case, propagation_queue):
        sid = {}
        with self.captureOnCommitCallbacks(execute=False):
            Edge.objects.all().delete()
            ProofCampaign.objects.all().delete()
            Position.objects.all().delete()
            _load(case)
            with ExitStack() as stack:
                stack.enter_context(override_settings(**_settings(case)))
                for target in ARMS:
                    stack.enter_context(mock.patch(target, return_value=0))
                limit = (case.get('inputs') or {}).get('limit') or 128
                sid['drain'] = propagation_queue.drain_batch(limit=limit)
        keys = set(case['v1_updated']) | set(case['v2_updated'])
        after = {r['key']: r for r in Position.objects.filter(key__in=keys).values('key', *CLIMB_WRITES)}
        before = {r['key']: r for r in case['positions']}
        v1iso_v2, v1iso_v1rec = [], []
        for key in sorted(keys):
            iso = after.get(key, {})
            for col in CLIMB_WRITES:
                base = before.get(key, {}).get(col)
                v1i = _norm(col, iso.get(col))
                v2 = _norm(col, case['v2_updated'].get(key, {}).get(col, base))
                rec = _norm(col, case['v1_updated'].get(key, {}).get(col, base))
                if v1i != v2:
                    v1iso_v2.append([key, col, v1i, v2])
                if v1i != rec:
                    v1iso_v1rec.append([key, col, v1i, rec])
        sid['v1iso_vs_v2'] = len(v1iso_v2)
        sid['v1iso_vs_v1rec'] = len(v1iso_v1rec)
        sid['diffs_v2'] = v1iso_v2[:40]
        sid['diffs_v1rec'] = v1iso_v1rec[:40]
        return sid
