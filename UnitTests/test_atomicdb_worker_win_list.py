"""--provari-only (jean_heibig, 31-Dec-2026): a machine that takes the open
positions of the site's list that show a win, and proves and searches nothing
else."""

import io
import json
import threading
from contextlib import redirect_stderr, redirect_stdout
from types import SimpleNamespace
import unittest
from unittest import mock

from Client import atomicdb_worker as worker

WAIT = 20


def _reply(code=200, headers=None, **body):
    return SimpleNamespace(status_code=code, headers=headers or {},
                           text=json.dumps(body), json=lambda: body)


def _win(n):
    return {'key': str(n), 'fen': f'fen {n}', 'attacker': 'white',
            'seconds': 3, 'memory_mb': 300}


class WinListTests(unittest.TestCase):
    def setUp(self):
        self.stop, self.drain = threading.Event(), worker.Drain(WAIT)
        self.list, self.asked, self.sent = [_win(n) for n in range(7)], [], []
        self.lock, self.ended = threading.Lock(), threading.Event()
        self.answer = None
        self.work = worker.WinList(
            'https://server/', {'username': 'u', 'password': 'p'}, 2,
            self.stop, self.drain, 'tables')
        self.work.prover._prove = self._prove
        self.graceful = worker.GracefulStop(
            'https://server/', {}, worker.HeldLeases(), self.stop)
        for patch in (
                mock.patch.object(worker, '_http_session',
                                  lambda: SimpleNamespace(post=self._post)),
                mock.patch.object(worker, 'memory_mb',
                                  lambda: (16_000, 8_000)),
                mock.patch.object(worker, 'WIN_LIST_PAUSE_SECONDS', 0.05),
                mock.patch.object(worker, 'DRAIN_POLL_SECONDS', 0.02),
                mock.patch.object(worker.random, 'uniform',
                                  lambda low, high: 0.001)):
            patch.start()
            self.addCleanup(patch.stop)

    def _post(self, url, data, timeout, files=None):
        with self.lock:
            if url == 'https://server/atomicdb/api/prove-list':
                self.asked.append(data)
                if self.answer is not None:
                    return self.answer
                n = int(data['n'])
                wins, self.list = self.list[:n], self.list[n:]
                if not wins:
                    self.ended.set()
                return _reply(wins=wins)
            self.assertEqual(url, 'https://server/atomicdb/api/proof')
            self.sent.append((data, files['proof'][1]))
        return _reply(status='accepted', outcome='closed')

    def _prove(self, fen, attacker, seconds, memory):
        self.assertEqual((attacker, seconds, memory), ('white', 3, 300))
        # Every second one has no proof.
        return None if int(fen.split()[1]) % 2 else b'proof'

    def _run(self, until=None):
        """Runs it as far as ``until``, then as after a Ctrl+C."""
        out, over = io.StringIO(), []
        with redirect_stdout(out):
            thread = threading.Thread(
                target=lambda: over.append(self.work.run(self.graceful)))
            thread.start()
            if until is not None:
                self.assertTrue(until.wait(WAIT))
                self.drain.begin()
            thread.join(WAIT)
        self.assertEqual(len(over), 1, 'it ended')
        return over[0], out.getvalue()

    def test_every_position_is_tried_and_every_proof_sent(self):
        stopped, said = self._run(self.ended)
        self.assertTrue(stopped)
        self.assertEqual(sorted(data['fen'] for data, _ in self.sent),
                         [f'fen {n}' for n in (0, 2, 4, 6)])
        self.assertEqual(self.sent[0], (
            {'username': 'u', 'password': 'p', 'worker': '1', 'list': '1',
             'fen': self.sent[0][0]['fen']}, b'proof'))
        self.assertEqual(self.asked[0],
                         {'username': 'u', 'password': 'p', 'n': '2'})
        self.assertIn('| 7 positions tried | 4 proved | 4 solved', said)
        self.assertEqual(said.count('nothing to prove now'), 1)

    def test_the_jobs_wait_for_a_server_that_is_slow_to_check(self):
        go, full = threading.Event(), threading.Event()
        self.list = [_win(2 * n) for n in range(20)]
        deliver = self.work.prover.deliver

        def slow(fen, proof, **more):
            full.set()
            self.assertTrue(go.wait(WAIT))
            return deliver(fen, proof, **more)

        self.work.prover.deliver = slow
        timer = threading.Timer(0.5, go.set)

        def begin():
            full.wait(WAIT)
            timer.start()
            # Two on their way, two that wait and two in the hands of the jobs.
            self.assertFalse(go.wait(0.3))
            self.assertLessEqual(self.work.tried, 6)

        checker = threading.Thread(target=begin)
        checker.start()
        self._run(self.ended)
        checker.join(WAIT)
        self.assertEqual((self.work.tried, len(self.sent)), (20, 20))

    def test_an_account_that_may_not_is_told_why(self):
        self.answer = _reply(403, error='only trusted accounts')
        stopped, _ = self._run()
        self.assertEqual((stopped, self.work.problem),
                         (False, 'only trusted accounts'))

    def test_it_asks_again_while_the_server_is_away(self):
        self.answer = _reply(502)
        ask = self.work._ask

        def count():
            if len(self.asked) == 3:
                self.answer = None
            return ask()

        self.work._ask = count
        _, said = self._run(self.ended)
        self.assertEqual(said.count('no list from the server: HTTP 502'), 1)
        self.assertEqual(self.work.tried, 7)

    def test_provari_that_does_not_run_ends_it(self):
        def broken(*args):
            raise RuntimeError('exit code 3')
        self.work.prover._prove = broken
        self.list = [_win(n) for n in range(40)]
        stopped, said = self._run()
        self.assertEqual((stopped, self.work.problem),
                         (False, 'provari does not run on this machine'))
        self.assertIn('provari failed: exit code 3', said)

    def test_it_waits_for_free_memory(self):
        free = [600, 600, 8_000]
        with mock.patch.object(worker, 'memory_mb', lambda: (
                16_000, free.pop(0) if len(free) > 1 else free[0])), \
                mock.patch.object(worker, '_idle_wait',
                                  lambda *a: self.stop.wait(0.01)):
            self._run(self.ended)
        self.assertEqual((self.work.tried, free), (7, [8_000]))

    def test_a_new_worker_starts_between_two_positions(self):
        restarts = []
        with mock.patch.object(worker, 'WORKER_UPDATE_INTERVAL_SECONDS', 0), \
                mock.patch.object(worker, '_install_worker_update',
                                  lambda server: not restarts), \
                mock.patch.object(worker, '_restart_updated_worker',
                                  lambda: restarts.append(1)):
            stopped, _ = self._run(self.ended)
        # It did not start, so the old one went on with the list.
        self.assertEqual((stopped, restarts, self.work.tried), (True, [1], 7))

    def test_a_stop_ends_it_at_once(self):
        begun = threading.Event()

        def long(*args):
            begun.set()
            self.stop.wait(WAIT)

        self.work.prover._prove = long
        timer = threading.Thread(
            target=lambda: begun.wait(WAIT) and self.graceful.run())
        timer.start()
        with mock.patch.object(worker, '_stop_engines', lambda p: None):
            stopped, said = self._run()
        self.assertTrue(stopped)
        self.assertIn('| 0 positions tried |', said)
        self.assertEqual(self.sent, [])


class CommandLineTests(unittest.TestCase):
    def _main(self, *more):
        asked = []
        argv = ['worker', '-U', 'u', '-P', 'p', '--no-auto-update',
                '--no-fetch-syzygy', *more]
        with mock.patch.object(worker.sys, 'argv', argv), \
                mock.patch.object(worker, '_prove_only', asked.append), \
                mock.patch.object(worker, '_provision_engine',
                                  side_effect=AssertionError('an engine')), \
                redirect_stdout(io.StringIO()), \
                redirect_stderr(io.StringIO()):
            worker.main()
        return asked

    def test_it_downloads_no_engine(self):
        [a] = self._main('--provari-only', '-T', '16')
        self.assertEqual((a.U, a.T, a.jobs), ('u', 16, None))

    def test_what_does_not_go_together(self):
        for other in (['--solve'], ['--once'], ['--no-provari'],
                      ['--engine', 'x']):
            with self.assertRaises(SystemExit) as refused:
                self._main('--provari-only', *other)
            self.assertEqual(refused.exception.code, 2, other)

    def test_as_many_jobs_as_the_memory_holds(self):
        for free, wanted in ((100_000, 16), (6_000, 8), (0, 1)):
            made = []

            class Work:
                problem = 'over'

                def __init__(self, server, auth, jobs, *rest):
                    made.append(jobs)
                    self.prover = SimpleNamespace(_fetch=lambda: None)

                def run(self, graceful):
                    return False

            args = SimpleNamespace(S='https://server', U='u', P='p', T=16,
                                   jobs=None, syzygy='', drain_timeout=None,
                                   no_auto_update=True, verbose=False)
            with mock.patch.object(worker, 'WinList', Work), \
                    mock.patch.object(worker, 'memory_mb',
                                      lambda: (32_000, free)), \
                    redirect_stdout(io.StringIO()), \
                    self.assertRaises(SystemExit):
                worker._prove_only(args)
            self.assertEqual(made, [wanted], free)


if __name__ == '__main__':
    unittest.main()