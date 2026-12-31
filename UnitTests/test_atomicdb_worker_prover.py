"""provari in the worker after a search that ends with a win (Max,
30-Dec-2026): when it runs, what it sends, and that nothing it does can stop
the searches."""

import hashlib
import io
import json
import os
import subprocess
import sys
import tempfile
import threading
from contextlib import redirect_stdout
from pathlib import Path
from types import SimpleNamespace
import unittest
from unittest import mock

import requests
from Client import atomicdb_worker as worker

WHITE = 'rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1'
BLACK = 'rnbqkbnr/pppppppp/8/8/8/P7/1PPPPPPP/RNBQKBNR b KQkq - 0 1'
ASKED = {'seconds': 10, 'memory_mb': 150}

# Stands in for provari: writes the proof and says it found one, as told.
PROGRAM = '''
import json, os, sys, time
how = os.environ['FAKE_PROVARI']
if how == 'slow':
    time.sleep(60)
if how == 'broken':
    sys.exit(3)
if how == 'found':
    open(sys.argv[sys.argv.index('--proofs') + 1], 'wb').write(b'proof')
print(json.dumps({'found': how == 'found', 'args': sys.argv[1:]}))
'''


def _reply(code=200, headers=None, **body):
    return SimpleNamespace(status_code=code, headers=headers or {},
                           text=json.dumps(body), json=lambda: body)


class WhenTests(unittest.TestCase):
    def test_only_a_win_that_the_site_cannot_close(self):
        tables = worker.ENGINE_TB_MIN_CP
        for fen, line, wanted in [
                (WHITE, {'mate': 5, 'eval_cp': None}, False),
                (BLACK, {'mate': 5, 'eval_cp': None}, True),
                (BLACK, {'mate': -5, 'eval_cp': None}, False),
                (WHITE, {'mate': None, 'eval_cp': tables}, True),
                (BLACK, {'mate': None, 'eval_cp': tables}, True),
                # Two queens up and no tables yet: +108 in the engine.
                (WHITE, {'mate': None, 'eval_cp': 10_826}, True),
                (WHITE, {'mate': None, 'eval_cp': 8_999}, False),
                (WHITE, {'mate': None, 'eval_cp': -tables}, False)]:
            with mock.patch.object(worker, 'engine_cp',
                                   lambda best: best['eval_cp']):
                self.assertIs(worker.leaves_a_win(fen, [line]), wanted,
                              (fen, line))


class SharedSenderTests(unittest.TestCase):
    def test_two_slots_may_bring_the_first_job(self):
        sender, ran, made = worker._Sender('shared'), [], []
        thread, both = threading.Thread, threading.Barrier(2, timeout=10)

        def slow(*args, **kwargs):
            # Long enough for the other slot to come in.
            threading.Event().wait(0.2)
            made.append(thread(*args, **kwargs))
            return made[-1]

        def slot(n):
            both.wait()
            sender.put(lambda: ran.append(n))

        slots = [thread(target=slot, args=(n,)) for n in range(2)]
        with mock.patch.object(worker.threading, 'Thread', slow):
            for one in slots:
                one.start()
            for one in slots:
                one.join()
        sender.wait(threading.Event())
        self.assertEqual((sorted(ran), len(made)), ([0, 1], 1))


class ProverTests(unittest.TestCase):
    def setUp(self):
        self.sent, self.replies, self.command = [], [], None
        self.stop, self.drain = threading.Event(), threading.Event()
        self.prover = worker.Prover(
            'https://server/', {'username': 'u', 'password': 'p', 'x': 1},
            self.stop, self.drain, 'tables')
        self.prover._files = ('provari', 'net', 'model')
        popen = subprocess.Popen

        def start(command, **kwargs):
            self.command = command
            return popen([sys.executable, '-c', PROGRAM, *command[1:]],
                         **kwargs)

        def post(url, **kwargs):
            self.sent.append((url, kwargs['data'],
                              kwargs['files']['proof'][1]))
            reply = self.replies.pop(0)
            if isinstance(reply, Exception):
                raise reply
            return reply

        for patch in (
                mock.patch.object(worker.subprocess, 'Popen', start),
                mock.patch.object(worker, '_http_session',
                                  lambda: SimpleNamespace(post=post)),
                mock.patch.object(worker, 'memory_mb',
                                  lambda: (16_000, 8_000)),
                mock.patch.object(worker.random, 'uniform',
                                  lambda low, high: 0.001)):
            patch.start()
            self.addCleanup(patch.stop)

    def _ask(self, how, fen=BLACK, asked=ASKED):
        out = io.StringIO()
        with mock.patch.dict(os.environ, FAKE_PROVARI=how), \
                redirect_stdout(out):
            self.prover.ask(fen, asked)
            self.prover.finish()
        return out.getvalue()

    def test_a_proof_is_sent_with_the_account(self):
        self.replies = [_reply(status='accepted', outcome='closed')]
        said = self._ask('found')
        self.assertIn('position solved', said)
        self.assertEqual(self.sent, [(
            'https://server/atomicdb/api/proof',
            {'username': 'u', 'password': 'p', 'fen': BLACK, 'worker': '1'},
            b'proof')])
        given = dict(zip(self.command[3::2], self.command[4::2]))
        self.assertEqual((given['--attacker'], given['--seconds'],
                          given['--threads'], given['--memory']),
                         ('white', '10', '1', '150'))
        self.assertEqual(self.command[-3:],
                         ['--tablebases', 'tables', '--tablebase-wins'])

    def test_the_server_says_when_black_wins(self):
        self._ask('none', asked={**ASKED, 'attacker': 'black'})
        self.assertEqual(self.command[3:5], ['--attacker', 'black'])

    def test_nothing_is_sent_without_a_proof(self):
        self.assertEqual(self._ask('none'), '')
        self.assertEqual(self.sent, [])

    def test_a_busy_server_is_asked_again(self):
        self.replies = [_reply(503, {'Retry-After': '30'}), _reply(429),
                        requests.ConnectionError('gone'),
                        _reply(status='accepted', outcome='unchanged')]
        self.assertIn('proved the win', self._ask('found'))
        self.assertEqual(len(self.sent), 4)

    def test_a_refused_proof_is_not_sent_again(self):
        self.replies = [_reply(status='rejected', reason='not this position')]
        self.assertIn('not accepted: not this position', self._ask('found'))
        self.assertEqual(len(self.sent), 1)

    def test_it_ends_after_three_failures(self):
        for _ in range(worker.PROVER_FAILURES):
            said = self._ask('broken')
        self.assertIn('will not run again', said)
        self.command = None
        self._ask('found')
        self.assertIsNone(self.command)

    def test_a_stop_ends_it_at_once(self):
        timer = threading.Timer(0.5, self.stop.set)
        timer.start()
        self.addCleanup(timer.cancel)
        started = worker.time.monotonic()
        self.assertEqual(self._ask('slow'), '')
        self.prover._searches.wait(threading.Event())
        self.assertLess(worker.time.monotonic() - started, 20)
        self.assertEqual(self.sent, [])

    def test_the_jobs_do_not_wait_and_a_drain_sends_what_it_has(self):
        begun, go, fens = threading.Event(), threading.Event(), []

        def prove(fen, attacker, seconds, memory):
            fens.append(fen)
            begun.set()
            self.assertTrue(go.wait(20))
            return b'proof'

        self.prover._prove = prove
        self.replies = [_reply(status='accepted', outcome='closed')]
        with redirect_stdout(io.StringIO()):
            self.prover.ask(WHITE, ASKED)
            self.assertTrue(begun.wait(20))
            for _ in range(2 * worker.PROVER_KEEP):
                self.prover.ask(BLACK, ASKED)
            self.assertEqual(self.prover._searches.waiting(),
                             worker.PROVER_KEEP)
            self.drain.set()
            go.set()
            self.prover.finish()
        self.assertEqual(fens, [WHITE])
        self.assertEqual([data['fen'] for _, data, _ in self.sent], [WHITE])

    def test_it_takes_a_win_only_when_it_has_nothing_to_do(self):
        begun, go = threading.Event(), threading.Event()
        self.prover._prove = lambda *a: begun.set() or go.wait(20) and None
        self.assertEqual(self.prover.spare(), {'wins': '1'})
        self.prover.ask(WHITE, ASKED)
        self.assertTrue(begun.wait(20))
        self.assertEqual(self.prover.spare(), {})
        go.set()
        self.prover.finish()
        self.assertEqual(self.prover.spare(), {'wins': '1'})
        self.prover._failures = worker.PROVER_FAILURES
        self.assertEqual(self.prover.spare(), {})

    def test_a_drain_does_not_wait_for_a_busy_server(self):
        self.replies = [_reply(503, {'Retry-After': '30'})]
        self.prover._prove = lambda *a: self.drain.set() or b'proof'
        self.assertIn('not sent', self._ask('found'))
        self.assertEqual(len(self.sent), 1)

    def test_it_leaves_the_machine_its_memory(self):
        with mock.patch.object(worker, 'memory_mb', lambda: (8_000, 600)):
            self._ask('found')
        self.assertIsNone(self.command)

    def _fetch(self, folder, manifest):
        self.prover._files, fetched = None, []
        self.prover._directory = Path(folder)

        def download(server, entry, path):
            fetched.append(entry['file'])
            Path(path).write_bytes(b'x')

        with mock.patch.object(worker, '_download_verified', download), \
                mock.patch.object(worker, '_engine_platform_key',
                                  lambda: 'linux-x86_64'), \
                mock.patch.object(worker, '_http_session', lambda: (
                    SimpleNamespace(get=lambda url, timeout: _reply(
                        **manifest)))), \
                mock.patch.object(worker.subprocess, 'run') as run:
            said = self._ask('none')
        return fetched, run, said

    def test_the_program_and_its_files_are_checked(self):
        def entry(name):
            return {'file': name, 'url': f'/atomicdb/engines/{name}',
                    'sha256': hashlib.sha256(name.encode()).hexdigest()}
        manifest = {'binaries': {'linux-x86_64': entry('provari-l')},
                    'network': entry('n.nnue'), 'model': entry('m.json')}
        with tempfile.TemporaryDirectory() as folder:
            fetched, run, said = self._fetch(folder, manifest)
            self.assertEqual(fetched, ['provari-l', 'n.nnue', 'm.json'])
            self.assertEqual(run.call_args.args[0],
                             [self.prover._files[0], 'version'])
            self.assertEqual(self.command[0], self.prover._files[0])
            self.assertEqual(said, '')
            # A platform without one goes on without it, and says so once.
            fetched, _, said = self._fetch(folder, {'binaries': {}})
            self.assertIn('there is none for linux-x86_64; it will not run',
                          said)
            self.assertEqual(self._ask('found'), '')
