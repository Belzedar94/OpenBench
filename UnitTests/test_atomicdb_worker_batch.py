"""Several small searches in one lease (Max, 29-Dec-2026): the engine goes on
while a result is on its way, and only the last one asks for more work."""

import io
import threading
from contextlib import redirect_stdout
from types import SimpleNamespace
import unittest
from unittest import mock

from Client import atomicdb_worker as worker

FEN = 'rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1'
LINE = {'move': 'e2e4', 'pv': ['e2e4'], 'eval_cp': 10, 'mate': None,
        'raw': 'info depth 9 multipv 1 score cp 10 nodes 1000 pv e2e4'}


def _tasks(*ids):
    return [{'id': i, 'fen': FEN, 'budget_nodes': 8_000_000, 'multipv': 1,
             'lease_token': 'tok'} for i in ids]


class BatchTests(unittest.TestCase):
    def _run(self, leases, submit, analyse=None, drain=None, prover=None):
        stop, held = threading.Event(), worker.HeldLeases()
        self.asked, self.released, self.searched = 0, [], []
        self.looked, self.asked_with = [], None

        class Engine:
            def __init__(engine, path, threads=1, hash_mb=256, syzygy=''):
                engine.ready, engine.last_nodes = True, 1000

            def analyse(engine, fen, nodes, multipv, searchmoves=None,
                        progress=None):
                self.searched.append(len(self.searched) + 1)
                if analyse is not None:
                    analyse(len(self.searched), stop)
                return [dict(LINE)]

            def look_block(engine, fens, nodes):
                self.looked.append((fens, nodes))
                if fens == ['crash']:
                    raise RuntimeError('gone')
                return [None if f == 'late' else 12 for f in fens]

            def reset_stop(engine):
                pass

            def close(engine):
                pass

        def request(server, auth, session):
            self.asked += 1
            self.asked_with = auth
            if not leases:
                stop.set()
                return []
            return leases.pop(0)

        def release(server, auth, entries, **kwargs):
            self.released += [e['task_id'] for e in entries]
            return (len(entries), '')

        a = SimpleNamespace(engine='engine', hash=16, syzygy='',
                            S='https://server', no_auto_update=True, once=False)
        with mock.patch.object(worker, 'Engine', Engine), \
                mock.patch.object(worker, '_request_tasks', request), \
                mock.patch.object(worker, '_submit_until_definitive', submit), \
                mock.patch.object(worker, '_release_leases', release), \
                mock.patch.object(worker, '_heartbeat_loop', lambda *a, **k: None), \
                redirect_stdout(io.StringIO()):
            worker._analysis_slot(0, a, None, {'machine': 'box'},
                                  {'engine_sha': 'abc'}, 1, stop, False, held=held, drain=drain,
                                  prover=prover)
        return held

    def test_the_engine_goes_on_while_a_result_is_sent(self):
        second, sent = threading.Event(), []

        def submit(server, payload, task_id):
            if task_id == 1:
                # Answered only once the second search runs: a worker that
                # waited for the answer would never start it.
                self.assertTrue(second.wait(20))
            sent.append((task_id, payload.get('next')))
            more = {'tasks': []} if payload.get('next') else {}
            return SimpleNamespace(status_code=200, text='', json=lambda: {'ok': True, **more})

        held = self._run([_tasks(1, 2, 3)], submit, lambda n, stop: second.set() if n == 2 else None)
        # In order, each once, and only the last one asks for work: its
        # answer had none, so the worker asks once more itself.
        self.assertEqual(sent, [(1, None), (2, None), (3, '1')])
        self.assertEqual(self.asked, 2)
        self.assertEqual(held.snapshot(), [])
        self.assertEqual(self.released, [])

    def test_the_last_answer_brings_the_next_batch(self):
        sent = []

        def submit(server, payload, task_id):
            sent.append(task_id)
            more = {'tasks': _tasks(3, 4) if task_id == 2 else []} if payload.get('next') else {}
            return SimpleNamespace(status_code=200, text='', json=lambda: {'ok': True, **more})

        self._run([_tasks(1, 2)], submit)
        self.assertEqual(sent, [1, 2, 3, 4])
        self.assertEqual(self.asked, 2)

    def test_a_stop_keeps_what_was_not_answered(self):
        """The searches not begun, the one cut short and the one on its way
        stay on the list that the stop hands back."""
        begun, never = threading.Event(), threading.Event()

        def submit(server, payload, task_id):
            begun.set()
            never.wait(20)
            raise RuntimeError('stopped')

        def analyse(n, stop):
            if n == 2:
                self.assertTrue(begun.wait(20))
                stop.set()

        held = self._run([_tasks(1, 2, 3)], submit, analyse)
        self.assertEqual([e['task_id'] for e in held.snapshot()], [1, 2, 3])
        never.set()

    def test_a_result_that_fails_stops_nobody(self):
        sent = []

        def submit(server, payload, task_id):
            sent.append(task_id)
            if task_id == 1:
                raise RuntimeError('no')
            return SimpleNamespace(status_code=200, text='', json=lambda: {'ok': True})

        self._run([_tasks(1, 2)], submit)
        self.assertEqual(sent, [1, 2])

    def test_a_win_to_prove_comes_with_a_task(self):
        sent, idle, given = {}, [True, False, True], []

        def submit(server, payload, task_id):
            sent[task_id] = payload.get('wins')
            return SimpleNamespace(status_code=200, text='',
                                   json=lambda: {'ok': True})

        prover = SimpleNamespace(
            spare=lambda: {'wins': '1'} if idle.pop(0) else {},
            ask=lambda fen, asked, prefix: given.append((fen, asked)),
            finish=lambda: None)
        task, = _tasks(1)
        win = {'fen': 'a position', 'seconds': 60, 'memory_mb': 300}
        self._run([[{**task, 'win': win}]], submit, prover=prover)
        # Both ways to ask for a task say whether provari has time.
        self.assertEqual((sent, self.asked_with['wins']), ({1: None}, '1'))
        self.assertEqual(given, [('a position', win)])

    def test_a_block_of_looks_goes_back_with_its_search(self):
        sent = {}

        def submit(server, payload, task_id):
            sent[task_id] = payload.get('looks')
            return SimpleNamespace(status_code=200, text='',
                                   json=lambda: {'ok': True})

        leases = []
        for i, fens in enumerate((['a', 'late', 'b'], ['late'], ['crash']), 1):
            task, = _tasks(i)
            task['looks'] = {'block': 70 + i, 'nodes': 10_000, 'fens': fens}
            leases.append([task])
        leases.append(_tasks(4))
        self._run(leases, submit)
        # One that saw nothing, and one that failed, send only the search.
        self.assertEqual(sent, {
            1: '{"block":71,"seen":[12,null,12]}', 2: None, 3: None, 4: None})
        self.assertEqual([n for _, n in self.looked], [10_000] * 3)
        # The server gives them by the engine that asks.
        self.assertEqual(self.asked_with['engine_sha'], 'abc')
