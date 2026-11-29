"""The rollback from AtomicDB v2 (manage.py atomicdb_v2_replay).

What is defended (atomicdb-v2/docs/ops.md, "Rollback"):
  * a payload v2 accepted becomes the SAME IngestJob ``api_submit`` writes
    for the same form (A/B: one task through the view, its twin through the
    command);
  * the task is claimed as ``api_submit`` claims it, a COMPLETED task is a
    duplicate, and a rerun replays nothing twice;
  * a task id v2 handed out becomes a new v1 row of the kind its request
    says, and a position only v2 had is created from its FEN;
  * ``--inline`` applies the job with v1's own code.
"""

import json
import os
import tempfile

from django.core.management import call_command
from django.test import Client

from . import ingest, logic
from .management.commands import atomicdb_v2_replay as replay
from .models import AnalysisTask, Edge, IngestJob, Position
from .testing import TestCase, worker_account


def _header():
    return {'av2_rollback_export': 1, 'after_seq': 10, 'until_seq': None,
            'store': '/var/lib/atomicdb-v2/db', 'exported_unix': 0}


def _lines(position, value=-40):
    return [{'move': e.move_uci, 'eval_cp': value, 'pv': [e.move_uci]}
            for e in Edge.objects.filter(parent=position).order_by('move_uci')[:3]]


class ReplayTests(TestCase):

    def setUp(self):
        worker_account('w', 'p')
        self.client = Client()
        self.root = ingest.get_or_create_position(logic.start_fen())
        ingest.expand(self.root)
        children = list(Edge.objects.filter(parent=self.root)
                        .order_by('move_uci')[:2])
        self.a, self.b = children[0].child, children[1].child
        ingest.expand(self.a)
        ingest.expand(self.b)
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)

    def _form(self, position, task_id, **extra):
        form = {'task_id': str(task_id),
                'lines': json.dumps(_lines(position)),
                'nodes': '3000000', 'elapsed': '2.5', 'machine': 'm1',
                'engine_sha': 'AB' * 32, 'tb_wdl': '', 'searchmoves': ''}
        form.update(extra)
        return form

    def _entry(self, seq, task_id, position, form, **extra):
        entry = {'v2_seq': seq, 'v2_index': 0, 'task': task_id,
                 'position': position.key, 'fen': position.fen,
                 'account': 'w', 'machine': 'm1', 'engine_sha': '',
                 'net_sha': '', 'budget_nodes': 1_000_000, 'multipv': 5,
                 'nodes': 0, 'time_s': 0.0,
                 'received_unix_ms': 1_795_867_200_000,
                 'payload': form, 'request': None}
        entry.update(extra)
        return entry

    def _run(self, entries, *args):
        path = os.path.join(self.tmp.name, 'export.jsonl')
        with open(path, 'w', encoding='utf-8') as handle:
            handle.write(json.dumps(_header()) + '\n')
            for entry in entries:
                handle.write(json.dumps(entry) + '\n')
        out = []

        class Sink:
            def write(self, text, *a, **k):
                out.append(text)

            def flush(self):
                pass

        try:
            call_command('atomicdb_v2_replay', path, *args, stdout=Sink())
        except SystemExit as stop:
            out.append(json.dumps({'exit': stop.code}))
        return [json.loads(line) for chunk in out
                for line in chunk.splitlines() if line.strip()]

    def _lease_and_submit(self, task, form_extra=None):
        lease = self.client.post('/atomicdb/api/lease', {
            'username': 'w', 'password': 'p', 'machine': 'm1',
            'worker_build': '2026072203', 'lease_session': 's1'}).json()
        leased = lease['tasks'][0]
        self.assertEqual(leased['id'], task.id)
        form = self._form(task.position, task.id, **(form_extra or {}))
        posted = dict(form, username='w', password='p',
                      lease_token=leased['lease_token'])
        response = self.client.post('/atomicdb/api/submit', posted)
        self.assertEqual(response.status_code, 200, response.content)
        return form

    def test_the_job_is_the_one_api_submit_writes(self):
        # Through the view.
        via_view = AnalysisTask.objects.create(
            position=self.a, generation=0, budget_nodes=1_000_000)
        form = self._lease_and_submit(via_view, {'tb_dtz': '2000',
                                                 'searchmoves': 'e2e4'})
        view_job = IngestJob.objects.get(task=via_view)
        # Through the replay, with the same form, on a twin task.
        twin = AnalysisTask.objects.create(
            position=self.b, generation=0, budget_nodes=1_000_000,
            state='LEASED', machine='m1')
        form = dict(form, task_id=str(twin.id),
                    lines=json.dumps(_lines(self.b)))
        rows = self._run([self._entry(11, twin.id, self.b, form)],
                         '--v1-max-task-id', str(twin.id))
        self.assertEqual(rows[0]['result'], 'replayed')
        replay_job = IngestJob.objects.get(task=twin)
        expected = dict(view_job.payload, lines=json.loads(form['lines']))
        self.assertEqual(replay_job.payload, expected)
        # The clamp: 3,000,000 searched on a 1,000,000 budget -> 2,000,000.
        self.assertEqual(replay_job.payload['nodes'], 2_000_000)
        self.assertIsNone(replay_job.payload['tb_dtz'])
        self.assertTrue(replay_job.payload['restricted'])
        twin.refresh_from_db()
        via_view.refresh_from_db()
        for field in ('state', 'machine', 'delivered_by', 'nodes_searched',
                      'elapsed_seconds', 'engine_sha', 'net_sha'):
            self.assertEqual(getattr(twin, field), getattr(via_view, field),
                             field)

    def test_parse_matches_the_view_on_odd_values(self):
        payload, searched, elapsed = replay.job_payload(
            {'lines': '[]', 'nodes': 'x', 'elapsed': 'nan', 'tb_wdl': '1',
             'tb_dtz': 'zz'}, 10, 'w', 'm')
        self.assertEqual((searched, elapsed), (0, 0.0))
        self.assertEqual(payload['tb_wdl'], 1)
        self.assertIsNone(payload['tb_dtz'])
        self.assertFalse(payload['restricted'])
        with self.assertRaises(replay.Malformed):
            replay.job_payload({'lines': 'not json'}, 10, 'w', 'm')
        with self.assertRaises(replay.Malformed):
            replay.job_payload({'lines': '[]', 'tb_wdl': 'x'}, 10, 'w', 'm')

    def test_a_rerun_and_a_completed_task_replay_nothing_twice(self):
        task = AnalysisTask.objects.create(
            position=self.a, generation=0, budget_nodes=1_000_000,
            state='LEASED', machine='m1')
        entry = self._entry(12, task.id, self.a, self._form(self.a, task.id))
        first = self._run([entry], '--v1-max-task-id', str(task.id))
        self.assertEqual(first[0]['result'], 'replayed')
        again = self._run([entry], '--v1-max-task-id', str(task.id))
        self.assertEqual(again[-1]['counts'], {'already-done': 1})
        os.remove(os.path.join(self.tmp.name, 'export.jsonl.state.jsonl'))
        third = self._run([entry], '--v1-max-task-id', str(task.id))
        self.assertEqual(third[0]['result'], 'duplicate')
        self.assertEqual(IngestJob.objects.filter(task=task).count(), 1)

    def test_a_v2_task_becomes_a_new_row_of_its_kind(self):
        v1_max = AnalysisTask.objects.create(
            position=self.root, generation=0, budget_nodes=1).id
        entry = self._entry(
            13, v1_max + 7, self.a, self._form(self.a, v1_max + 7),
            request={'task': v1_max + 7, 'position': self.a.key,
                     'budget_nodes': 8_000_000, 'multipv': 3,
                     'source': 'USER', 'account': 'w', 'route': 'e2e4',
                     'arm': '', 'background': False, 'then_verify': False},
            budget_nodes=8_000_000)
        rows = self._run([entry], '--v1-max-task-id', str(v1_max))
        self.assertEqual(rows[0]['result'], 'replayed')
        self.assertTrue(rows[0]['new_task'])
        task = AnalysisTask.objects.get(id=rows[0]['v1_task'])
        self.assertEqual((task.source, task.requested_by, task.multipv,
                          task.budget_nodes, task.state, task.route),
                         ('USER', 'w', 3, 8_000_000, 'COMPLETED', 'e2e4'))
        self.assertEqual(task.nodes_searched, 3_000_000)
        # The same entry again, without its state file: found by its row.
        os.remove(os.path.join(self.tmp.name, 'export.jsonl.state.jsonl'))
        again = self._run([entry], '--v1-max-task-id', str(v1_max))
        self.assertEqual(again[0]['result'], 'duplicate')

    def test_a_position_only_v2_had_is_created_from_its_fen(self):
        fen = logic.canonical_fen(
            'rnbqkbnr/pppp1ppp/8/4p3/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2')
        key = logic.key_of(fen)
        Position.objects.filter(key=key).delete()
        entry = self._entry(14, 10**9, self.a, self._form(self.a, 10**9))
        entry.update(position=key, fen=fen)
        rows = self._run([entry], '--v1-max-task-id', '1000',
                         '--wait-seconds', '0')
        self.assertEqual(rows[0]['result'], 'replayed')
        self.assertTrue(rows[0]['position_created'])
        self.assertTrue(Position.objects.filter(key=key).exists())

    def test_inline_applies_with_v1s_code(self):
        task = AnalysisTask.objects.create(
            position=self.a, generation=0, budget_nodes=1_000_000,
            state='LEASED', machine='m1')
        entry = self._entry(15, task.id, self.a, self._form(self.a, task.id))
        rows = self._run([entry], '--v1-max-task-id', str(task.id),
                         '--inline')
        self.assertTrue(rows[0]['applied'], rows)
        self.assertEqual(IngestJob.objects.get(task=task).state, 'DONE')
        self.a.refresh_from_db()
        self.assertEqual(self.a.visits, 1)

    def test_a_search_on_an_already_closed_position_is_replayed(self):
        # v2 logs it (EXP-2.7: nothing written to the graph); v1 enqueues and
        # applies it as api_submit would: task COMPLETED, job DONE, credit.
        Position.objects.filter(key=self.a.key).update(
            status='WHITE_WIN', closure='MINIMAX')
        task = AnalysisTask.objects.create(
            position=self.a, generation=0, budget_nodes=1_000_000,
            state='LEASED', machine='m1')
        entry = self._entry(16, task.id, self.a, self._form(self.a, task.id))
        rows = self._run([entry], '--v1-max-task-id', str(task.id),
                         '--inline')
        self.assertEqual(rows[0]['result'], 'replayed', rows)
        self.assertTrue(rows[0]['applied'], rows)
        self.assertEqual(IngestJob.objects.get(task=task).state, 'DONE')
        task.refresh_from_db()
        self.assertEqual((task.state, task.delivered_by), ('COMPLETED', 'w'))
        self.a.refresh_from_db()
        self.assertEqual(self.a.status, 'WHITE_WIN')

    def test_a_payload_in_v1_job_form_is_kept_as_it_is(self):
        # What the v1 follower logs: IngestJob.payload itself.
        task = AnalysisTask.objects.create(
            position=self.a, generation=0, budget_nodes=1_000_000,
            state='LEASED', machine='m1')
        v1_payload = {'lines': _lines(self.a), 'nodes': 1_500_000,
                      'elapsed': 3.0, 'machine': 'm1', 'username': 'w',
                      'tb_wdl': None, 'tb_dtz': None, 'restricted': False}
        entry = self._entry(17, task.id, self.a, v1_payload)
        rows = self._run([entry], '--v1-max-task-id', str(task.id))
        self.assertEqual(rows[0]['result'], 'replayed', rows)
        job = IngestJob.objects.get(task=task)
        # Kept as written (api_submit clamped it then): 1.5M on a 1M budget.
        self.assertEqual(job.payload, v1_payload)
        task.refresh_from_db()
        self.assertEqual(task.nodes_searched, 1_500_000)
    def test_a_missing_max_task_id_is_refused(self):
        from django.core.management.base import CommandError
        path = os.path.join(self.tmp.name, 'x.jsonl')
        with open(path, 'w', encoding='utf-8') as handle:
            handle.write(json.dumps(_header()) + '\n')
        with self.assertRaises(CommandError):
            call_command('atomicdb_v2_replay', path)
