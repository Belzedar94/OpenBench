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
from unittest import mock

import requests
from django.test import SimpleTestCase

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


class WhenTests(SimpleTestCase):
    def test_only_a_win_that_the_site_cannot_close(self):
        tables = worker.ENGINE_TB_MIN_CP
        for fen, line, wanted in [
                (WHITE, {'mate': 5, 'eval_cp': None}, False),
                (BLACK, {'mate': 5, 'eval_cp': None}, True),
                (BLACK, {'mate': -5, 'eval_cp': None}, False),
                (WHITE, {'mate': None, 'eval_cp': tables}, True),
                (BLACK, {'mate': None, 'eval_cp': tables}, True),
                (WHITE, {'mate': None, 'eval_cp': 900}, False),
                (WHITE, {'mate': None, 'eval_cp': -tables}, False)]:
            with mock.patch.object(worker, 'engine_cp',
                                   lambda best: best['eval_cp']):
                self.assertIs(worker.leaves_a_win(fen, [line]), wanted,
                              (fen, line))


class ProverTests(SimpleTestCase):
    def setUp(self):
        self.sent, self.replies = [], []
        self.prover = worker.Prover(
            'https://server/', {'username': 'u', 'password': 'p', 'x': 1},
            'tables')
        self.prover._files = ('provari', 'net', 'model')
        self.prover._fetching = threading.current_thread()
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
                mock.patch.object(worker.time, 'sleep', lambda s: None)):
            patch.start()
            self.addCleanup(patch.stop)

    def _run(self, how, threads=1, stop=None, wait=True):
        out = io.StringIO()
        with mock.patch.dict(os.environ, FAKE_PROVARI=how), \
                redirect_stdout(out):
            self.prover.run(BLACK, ASKED, threads, stop or threading.Event())
            if wait:
                self.prover._sender.wait(threading.Event())
        return out.getvalue()

    def test_a_proof_is_sent_with_the_account(self):
        self.replies = [_reply(status='accepted', outcome='closed')]
        said = self._run('found', threads=4)
        self.assertIn('position solved', said)
        self.assertEqual(self.sent, [(
            'https://server/atomicdb/api/proof',
            {'username': 'u', 'password': 'p', 'fen': BLACK, 'worker': '1'},
            b'proof')])
        # The same work whatever the threads.
        given = dict(zip(self.command[3::2], self.command[4::2]))
        self.assertEqual((given['--attacker'], given['--seconds'],
                          given['--threads'], given['--memory']),
                         ('white', '2.5', '4', '150'))
        self.assertEqual(self.command[-3:],
                         ['--tablebases', 'tables', '--tablebase-wins'])

    def test_nothing_is_sent_without_a_proof(self):
        self.assertEqual(self._run('none'), '')
        self.assertEqual(self.sent, [])

    def test_a_busy_server_is_asked_again(self):
        self.replies = [_reply(503, {'Retry-After': '30'}), _reply(429),
                        requests.ConnectionError('gone'),
                        _reply(status='accepted', outcome='unchanged')]
        self.assertIn('proved the win', self._run('found'))
        self.assertEqual(len(self.sent), 4)
        self.assertEqual(self.prover._waiting, 0)

    def test_a_refused_proof_is_not_sent_again(self):
        self.replies = [_reply(status='rejected', reason='not this position')]
        self.assertIn('not accepted: not this position', self._run('found'))
        self.assertEqual(len(self.sent), 1)

    def test_it_stops_after_three_failures(self):
        for _ in range(worker.PROVER_FAILURES):
            said = self._run('broken')
        self.assertIn('will not run again', said)
        self.command = None
        self._run('found')
        self.assertIsNone(self.command)

    def test_a_stop_ends_it_at_once(self):
        stop = threading.Event()
        timer = threading.Timer(0.3, stop.set)
        timer.start()
        self.addCleanup(timer.cancel)
        started = worker.time.monotonic()
        self.assertEqual(self._run('slow', stop=stop), '')
        self.assertLess(worker.time.monotonic() - started, 20)
        self.assertEqual(self.sent, [])

    def test_a_busy_one_takes_the_next_position_too(self):
        begun, go, fens = threading.Event(), threading.Event(), []

        def prove(fen, seconds, memory, threads, stop):
            fens.append(fen)
            begun.set()
            self.assertTrue(go.wait(20))
            return None

        self.prover._prove = prove
        stop = threading.Event()
        first = threading.Thread(target=self.prover.run,
                                 args=(WHITE, ASKED, 1, stop))
        first.start()
        self.assertTrue(begun.wait(20))
        # The second job goes back to its searches at once.
        self.prover.run(BLACK, ASKED, 1, stop)
        self.assertEqual(fens, [WHITE])
        go.set()
        first.join(20)
        self.assertEqual(fens, [WHITE, BLACK])
        # A worker that is about to stop begins no other.
        drain = threading.Event()
        drain.set()
        self.prover.run(WHITE, ASKED, 1, stop, drain=drain)
        self.assertEqual(len(fens), 2)

    def test_it_leaves_the_machine_its_memory(self):
        self.command = None
        with mock.patch.object(worker, 'memory_mb', lambda: (8_000, 600)):
            self._run('found')
        self.assertIsNone(self.command)

    def test_too_many_waiting_proofs_are_dropped(self):
        self.prover._waiting = worker.PROVER_KEEP
        self._run('found')
        self.assertEqual(self.sent, [])
        self.assertEqual(self.prover._waiting, worker.PROVER_KEEP)


class DownloadTests(SimpleTestCase):
    def _fetch(self, folder, manifest, fetched):
        prover = worker.Prover('https://server', {}, directory=folder)

        def download(server, entry, path):
            fetched.append(entry['file'])
            Path(path).write_bytes(b'x')

        out = io.StringIO()
        with mock.patch.object(worker, '_download_verified', download), \
                mock.patch.object(worker, '_engine_platform_key',
                                  lambda: 'linux-x86_64'), \
                mock.patch.object(worker, '_http_session', lambda: (
                    SimpleNamespace(get=lambda url, timeout: _reply(
                        **manifest)))), \
                mock.patch.object(worker.subprocess, 'run') as run, \
                redirect_stdout(out):
            prover._fetch()
        return prover, run, out.getvalue()

    def test_the_program_and_its_files_are_checked(self):
        def entry(name):
            return {'file': name, 'url': f'/atomicdb/engines/{name}',
                    'sha256': hashlib.sha256(name.encode()).hexdigest()}
        manifest = {'binaries': {'linux-x86_64': entry('provari-l')},
                    'network': entry('n.nnue'), 'model': entry('m.json')}
        with tempfile.TemporaryDirectory() as folder:
            fetched = []
            prover, run, _ = self._fetch(folder, manifest, fetched)
            self.assertEqual(fetched, ['provari-l', 'n.nnue', 'm.json'])
            self.assertEqual(run.call_args.args[0],
                             [prover._files[0], 'version'])
            self.assertEqual(len(prover._files), 3)
            # A platform without one goes on without it, and says so once.
            prover, _, said = self._fetch(folder, {'binaries': {}}, [])
            self.assertIsNone(prover._files)
            self.assertEqual(prover._failures, worker.PROVER_FAILURES)
            self.assertIn('does not run here', said)