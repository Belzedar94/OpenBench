"""The v1 side of the local cut-over/rollback rehearsal (rehearse.ps1).

Run inside Django:  manage.py shell -c "exec(open('v1_side.py').read())"
with AV2_REHEARSAL_STEP set to ``setup``, ``marks`` or ``check`` and
AV2_REHEARSAL_OUT naming the JSON file to write.  Works on the local SQLite
database of a development checkout only: it refuses to run against
Postgres.
"""

import json
import os

from django.conf import settings
from django.db import connections

from atomicdb import ingest, logic
from atomicdb.models import AnalysisTask, Edge, IngestJob, Position
from atomicdb.testing import worker_account

alias = getattr(settings, 'ATOMICDB_DATABASE_ALIAS', 'default')
if connections[alias].vendor != 'sqlite':
    raise SystemExit('the rehearsal runs on a local SQLite database only')

step = os.environ['AV2_REHEARSAL_STEP']
out = os.environ['AV2_REHEARSAL_OUT']


def lines_for(fen, n=3, value=25):
    moves = logic.legal_moves(fen)[:n]
    return [{'move': m, 'eval_cp': value - 5 * i, 'pv': [m]}
            for i, m in enumerate(moves)]


if step == 'setup':
    worker_account('rehearsal', 'rehearsal-pw')
    root = ingest.get_or_create_position(logic.start_fen())
    ingest.expand(root)
    children = list(Edge.objects.filter(parent=root).order_by('move_uci'))
    a, b = children[0].child, children[1].child
    ta = AnalysisTask.objects.create(position=a, generation=0,
                                     budget_nodes=1_000_000, source='AUTO')
    tb = AnalysisTask.objects.create(position=b, generation=0,
                                     budget_nodes=1_000_000, source='AUTO')
    # A1: a child of A that v1 creates only when it applies A's search.
    a1_move = logic.legal_moves(a.fen)[0]
    a1_fen = logic.canonical_fen(logic.apply_move(a.fen, a1_move))
    # X: a position nobody reaches from the tree.
    x_fen = logic.canonical_fen('4k3/8/8/8/8/8/4P3/4K3 w - - 0 1')
    json.dump({
        'root': {'key': root.key, 'fen': root.fen},
        'a': {'key': a.key, 'fen': a.fen, 'lines': lines_for(a.fen)},
        'b': {'key': b.key, 'fen': b.fen, 'lines': lines_for(b.fen)},
        'a1': {'key': logic.key_of(a1_fen), 'fen': a1_fen,
               'lines': lines_for(a1_fen)},
        'x': {'key': logic.key_of(x_fen), 'fen': x_fen,
              'lines': lines_for(x_fen)},
        'ta': ta.id, 'tb': tb.id,
    }, open(out, 'w'), indent=2)

elif step == 'marks':
    from django.db.models import Max
    json.dump({
        'analysistask': AnalysisTask.objects.aggregate(m=Max('id'))['m'] or 0,
        'ingestjob': IngestJob.objects.aggregate(m=Max('id'))['m'] or 0,
        'edge': Edge.objects.aggregate(m=Max('id'))['m'] or 0,
        'open_jobs': IngestJob.objects.filter(
            state__in=['PENDING', 'PROCESSING']).count(),
        'tasks': {t.id: t.state for t in AnalysisTask.objects.all()},
    }, open(out, 'w'), indent=2)

elif step == 'check':
    setup = json.load(open(os.environ['AV2_REHEARSAL_SETUP']))
    report = {}
    for name in ('a', 'b', 'a1', 'x'):
        p = Position.objects.filter(key=setup[name]['key']).first()
        report[name] = None if p is None else {
            'visits': p.visits, 'eval_cp': p.eval_cp,
            'best_move': p.best_move, 'expanded': Edge.objects.filter(
                parent=p).exists(), 'nodes_invested': p.nodes_invested}
    report['tasks'] = {t.id: {'state': t.state, 'position': t.position_id,
                              'delivered_by': t.delivered_by,
                              'nodes_searched': t.nodes_searched,
                              'source': t.source}
                       for t in AnalysisTask.objects.order_by('id')}
    report['jobs'] = {j.id: {'state': j.state, 'task': j.task_id,
                             'attempts': j.attempts,
                             'error': j.last_error[:200]}
                      for j in IngestJob.objects.order_by('id')}
    json.dump(report, open(out, 'w'), indent=2)

else:
    raise SystemExit(f'unknown step {step}')
