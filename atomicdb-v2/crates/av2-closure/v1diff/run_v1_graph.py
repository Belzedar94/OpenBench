"""Run av2-closure's certificate and revocation graph scenarios through v1's own ingest.py and commands.

    PYTHONHASHSEED=0 python atomicdb-v2/crates/av2-closure/v1diff/run_v1_graph.py SCENARIOS.json OUT.json

Run from the repository root (the Django project).  It creates a throwaway
SQLite test database exactly like ``manage.py test`` does.  Per scenario:
create the positions (key = ``logic.key_of``), edges (in order), tasks and
tombstones; settle with ``ingest.backup_cascade`` over every closed row;
record the closure columns (``before``); run the operation with v1's code:

* ``revoke``: ``ingest.revoke_closure(seed, reason, requeue, mark_disputed)``;
* ``solve``: ``ingest.apply_solve_result`` on a LEASED ``SolveTask``, with the
  certificate's decompression and verification patched to return the
  scenario's report (v1's own tests patch the prover the same way);
* ``verify_mates`` / ``recertify``: ``call_command`` with
  ``logic.prove_forced_mate`` patched to the scenario's verdict per row;

then record the changed closure columns, the events written by the
operation (``NODE_CLOSED`` apart, as a multiset), the analysis tasks and the
tombstones.
"""

import json
import os
import sys
from io import StringIO
from unittest.mock import patch

COLUMNS = ('status', 'closure', 'proof', 'won_line', 'mate_in', 'clock_slack',
           'best_move')
IGNORED_EVENTS = {'PROOF_GUARD', 'SOLVE_GATE_DISAGREE'}


def main(src, dst):
    sys.path.insert(0, os.getcwd())
    os.environ.setdefault('DJANGO_SETTINGS_MODULE', 'OpenSite.settings')
    os.environ.setdefault('OPENBENCH_SECRET_KEY', 'local-differential-test')
    import django
    django.setup()
    from django.db import connections
    from django.test.utils import setup_test_environment

    setup_test_environment()
    names = []
    for alias in connections:
        conn = connections[alias]
        names.append((conn, conn.creation.create_test_db(verbosity=0)))
    try:
        out = [run_one(sc) for sc in json.load(open(src, encoding='utf-8'))]
    finally:
        for conn, name in names:
            conn.creation.destroy_test_db(name, verbosity=0)
    with open(dst, 'w', encoding='utf-8') as handle:
        json.dump(out, handle, separators=(',', ':'))
    print(f'{len(out)} scenarios')


def row(pos):
    return [getattr(pos, c) for c in COLUMNS]


def run_one(sc):
    from django.core.management import call_command

    from atomicdb import ingest, logic
    from atomicdb.models import (AnalysisTask, ClosureProvenance, DBEvent, Edge,
                                 PendingClaim, Position, ProofNode, SolveTask)

    from atomicdb.models import ProofCampaign

    for model in (SolveTask, AnalysisTask, ProofNode, Edge, DBEvent,
                  ClosureProvenance, PendingClaim):
        model.objects.all().delete()
    # Campaign roots stay (the default campaign is rooted at the start
    # position); every other row goes.
    roots = set(ProofCampaign.objects.values_list('root_id', flat=True))
    Position.objects.exclude(key__in=roots).delete()

    keys = []
    for (fen, status, closure, proof, won_line, mate_in, slack, best, expanded,
         visits, dead) in sc['positions']:
        key = logic.key_of(fen)
        keys.append(key)
        Position.objects.update_or_create(key=key, defaults=dict(
            fen=fen, status=status, closure=closure, proof=proof,
            won_line=won_line, mate_in=mate_in, clock_slack=slack,
            best_move=best, expanded=expanded, visits=visits,
            priority=ingest.DEAD if dead else 0.0, eval_cp=None,
            backed_eval=None, backed_move=None, backed_plies=0,
            backed_nodes=0, last_analysis=None, nodes_invested=0))
    for parent, uci, child in sc['edges']:
        Edge.objects.create(parent_id=keys[parent], move_uci=uci,
                            child_id=keys[child])
    for pos, generation, budget, multipv, state in sc['tasks']:
        AnalysisTask.objects.create(position_id=keys[pos], generation=generation,
                                    budget_nodes=budget, multipv=multipv,
                                    state=state, source='FILL')
    closed = [k for k in keys
              if Position.objects.get(key=k).status != 'UNKNOWN']
    if closed:
        ingest.backup_cascade(closed)
    by_key = {p.key: p for p in Position.objects.all()}
    before = [row(by_key[k]) for k in keys]
    index = {k: i for i, k in enumerate(keys)}
    # The settling cascade absorbs the PENDING tasks of what it closes.
    tasks_before = [[index[t.position_id], t.generation, t.budget_nodes,
                     t.multipv, t.state, t.source]
                    for t in AnalysisTask.objects.order_by('id')]
    first_event = (DBEvent.objects.order_by('-id').values_list('id', flat=True)
                   .first() or 0)

    op = sc['op']
    ret = None
    if 'revoke' in op:
        r = op['revoke']
        outcome = ingest.revoke_closure(keys[r['seed']], reason=r['reason'],
                                        requeue=r['requeue'],
                                        mark_disputed=r['mark_disputed'])
        ret = {'revoked': [index[k] for k in outcome['revoked']],
               'requeued': outcome['requeued'] is not None,
               'revived': outcome['revived']}
    elif 'solve' in op:
        s = op['solve']
        task = SolveTask.objects.create(
            position_id=keys[s['pos']], goal=s['goal'], budget_stage=s['stage'],
            budget_nodes=2_000_000, state='LEASED', machine='m1')
        report = s['report']
        blob = b'x' if report is not None else None
        with patch('atomicdb.solve.decompress', return_value='text'), \
                patch('atomicdb.survive.decompress', return_value='text'), \
                patch('atomicdb.solve.verify_certificate',
                      return_value=report), \
                patch('atomicdb.survive.verify_certificate_auto',
                      return_value=report):
            summary = ingest.apply_solve_result(
                task, s['outcome'], certificate_blob=blob,
                elapsed_seconds=s['elapsed'],
                trusted_submitter=s['trusted'])
        ret = summary
    else:
        command = 'verify_mates' if 'verify_mates' in op else 'recertify_mates'
        verdicts = op.get('verify_mates', op.get('recertify'))['verdicts']
        by_fen = {fen: verdicts[str(i)]
                  for i, (fen, *_rest) in enumerate(sc['positions'])}

        def prove(fen, winner, max_plies=None, budget_positions=None,
                  hint_pv=None, **kwargs):
            return by_fen.get(logic.canonical_fen(fen), 'INCONCLUSIVE')

        with patch('atomicdb.logic.prove_forced_mate', side_effect=prove):
            call_command(command, stdout=StringIO(), stderr=StringIO())

    by_key = {p.key: p for p in Position.objects.all()}
    after = []
    for i, k in enumerate(keys):
        now = row(by_key[k])
        if now != before[i]:
            after.append([i, now])
    events, closed_events = [], []
    for e in DBEvent.objects.filter(id__gt=first_event).order_by('id'):
        if e.kind in IGNORED_EVENTS:
            continue
        payload = dict(e.payload)
        payload.pop('seconds', None)
        if e.kind == 'NODE_CLOSED':
            closed_events.append([e.kind, payload])
        else:
            events.append([e.kind, payload])
    tasks = [[index[t.position_id], t.generation, t.budget_nodes, t.multipv,
              t.state, t.source]
             for t in AnalysisTask.objects.filter(arm='').order_by('id')]
    dead = [index[p.key] for p in Position.objects.filter(
        priority__lte=ingest.DEAD / 2) if p.key in index]
    solve_task = ret is not None and 'solve' in op
    for kind, payload in events + closed_events:
        if 'requeued' in payload:
            payload['requeued'] = payload['requeued'] is not None
        # The SolveTask's primary key is a database counter: the Rust side
        # numbers its one task 1.
        if solve_task and 'task' in payload:
            payload['task'] = 1
    return {'name': sc['name'], 'before': before, 'tasks_before': tasks_before,
            'after': after,
            'events': events, 'closed': closed_events, 'tasks': tasks,
            'dead': sorted(dead), 'ret': ret}


if __name__ == '__main__':
    args = [a for a in sys.argv[1:] if not a.startswith('--')]
    main(args[0], args[1])
