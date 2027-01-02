#!/usr/bin/env python3
"""Worker de AtomicDB: pide lotes de analisis, corre Atomic-Stockfish y
devuelve MultiPV. Independiente del client.py de OpenBench (deliberado:
cero riesgo sobre SPRT/DATAGEN). Uso minimo (el motor se descarga solo):

  python atomicdb_worker.py -U user -P pass -S https://servidor -T 8

-U/-P are optional when a .env file (KEY=VALUE lines) in the current
directory, else next to this script, has ATOMICDB_USER / ATOMICDB_PASSWORD;
-U/-P on the command line still win over it.  --dotenv PATH reads one
specific file instead (and then -U/-P are refused).  -S defaults to
https://belzedar.duckdns.org.

  python atomicdb_worker.py -T 4

By default every thread of -T runs its own engine (-T 8 = 8 analyses of one
thread each), each with a hash sized to the free memory; --jobs K runs K
analyses instead, splitting -T between them, and --hash fixes the hash.

--max-budget N (128M, 512M, 2B or a plain number of nodes) takes only tasks
of at most N nodes; larger ones are left for other workers.  For a slow
machine, so that it does not hold a long search for a long time.

--engine ruta/binario permite usar una build propia en su lugar.

El motor descargado se renueva sin parar el worker: cada 15 min se relee el
manifest y, si hay un binario nuevo, se descarga junto al actual, se comprueba
y cada analisis lo toma entre tareas (--no-engine-update lo desactiva).

The first Ctrl+C lets the running searches finish: no job takes another task,
each one sends its result and says it has finished, and the worker exits once
all of them have, or hands what is left back to the server when
--drain-timeout (by default 10 minutes, or as long as the longest running
search is expected to need plus a quarter, at most 2 hours; 0 turns this off)
runs out.  A second
Ctrl+C, SIGTERM, Ctrl+Break or closing the console window ends the engines and
hands the tasks it holds back to the server at once.

Each search prints one line when it starts and one when it ends, plus a
short status every few minutes; -v/--verbose adds the server's raw replies.
"""

import argparse
import ast
import functools
import getpass
import gzip
import hashlib
import json
import os
import queue
import random
import re
import secrets
import signal
import stat
import subprocess
import sys
import tempfile
import threading
import time
import weakref
from contextlib import contextmanager
from pathlib import Path
from urllib.parse import urlparse

import requests
from requests.adapters import HTTPAdapter
from urllib3.util.retry import Retry

# Bump this integer for every published change to this worker.  It is the
# downgrade/replay guard used by the self-updater; do not reuse a build number.
#
# Protocol 2 changes how a self-update restarts on Windows (see
# ``_restart_updated_worker``).  A protocol-1 worker restarts with os.execv,
# which on Windows passes the command line unquoted: with a space in its
# Python, script or arguments the old process exits and the new one cannot
# start.  Such a worker refuses any file that does not speak its protocol,
# so it never installs this build and never takes that path because of it.
ATOMICDB_WORKER_UPDATE_PROTOCOL = 2
ATOMICDB_WORKER_BUILD = 2027010202
WORKER_UPDATE_INTERVAL_SECONDS = 30 * 60
# Windows restart: how long the new worker must stay up before this one
# hands over and exits.  Failures of the restart itself (a mangled command
# line, an import error) show up well within it.
WORKER_RESTART_GRACE_SECONDS = 5
# The engine list for workers that ask for the tree's eval scale (build
# 2026122701 and later).  Older workers read manifest.json, which stays on an
# engine that needs no such option: with a newer one their evals would be on
# another scale.
ENGINE_MANIFEST_PATH = '/atomicdb/engines/manifest-2.json'
# Engine hot swap: how often a running worker re-reads the engine manifest
# (jittered by +-20 % so a fleet does not download a new binary in the same
# second), and how long a job whose switch failed waits before retrying.
ENGINE_UPDATE_INTERVAL_SECONDS = 15 * 60
ENGINE_UPDATE_MIN_SECONDS = 60
ENGINE_UPDATE_JITTER = 0.2
# A published binary that failed here is retried at the next check, then
# after 4, 16... intervals, never less often than once a day: a file the
# server serves wrong, or that an antivirus keeps removing, must not be
# downloaded again every quarter of an hour by the whole fleet.
ENGINE_UPDATE_MAX_BACKOFF_SECONDS = 24 * 3600
ENGINE_SWITCH_RETRY_SECONDS = 15 * 60
# A job whose hot-swapped engine fails this many searches in a row takes it
# back: every job returns to the engine that ran before, and that sha is not
# offered again until another binary is published.
ENGINE_FAILURE_LIMIT = 3
ENGINE_DOWNLOAD_READ_TIMEOUT_SECONDS = 600
ENGINE_PROBE_TIMEOUT_SECONDS = 120
ENGINE_PROBE_NODES = 20000
HTTP_CONNECT_TIMEOUT_SECONDS = 3
HTTP_CONNECT_RETRIES = 2
WORKER_UPDATE_CONNECT_TIMEOUT_SECONDS = HTTP_CONNECT_TIMEOUT_SECONDS
WORKER_UPDATE_READ_TIMEOUT_SECONDS = 30
WORKER_UPDATE_TOTAL_TIMEOUT_SECONDS = 60
WORKER_UPDATE_MAX_BYTES = 1024 * 1024
SUBMIT_CONNECT_TIMEOUT_SECONDS = HTTP_CONNECT_TIMEOUT_SECONDS
SUBMIT_READ_TIMEOUT_SECONDS = 600
SUBMIT_RETRY_INITIAL_SECONDS = 15
SUBMIT_RETRY_MAX_SECONDS = 300
LEASE_CONNECT_TIMEOUT_SECONDS = HTTP_CONNECT_TIMEOUT_SECONDS
LEASE_READ_TIMEOUT_SECONDS = 60
LEASE_RETRY_INITIAL_SECONDS = 5
LEASE_RETRY_MAX_SECONDS = 60
# How many small searches one lease may bring; the server decides how many it
# gives, and one that does not know the word gives one.
LEASE_BATCH = 8
HEARTBEAT_INTERVAL_SECONDS = 60
# provari after a search that ends with a win the site cannot check by itself
# (§ Prover): the program and its files, the proofs that may wait to be sent,
# how often a busy server is asked again, the failures in a row after which
# it is not run any more, the memory left free besides its own, and how long
# a job that leaves waits for the proof on its way.
PROVER_MANIFEST_PATH = '/atomicdb/engines/provari.json'
PROVER_KEEP = 100
PROVER_TRIES = 8
PROVER_FAILURES = 3
PROVER_FREE_MB = 512
PROVER_LEAVE_SECONDS = 60
# --provari-only (§ WinList): the list of open positions that show a win, the
# threads that send proofs (the server checks two at a time for one account),
# the most positions one answer brings, what one provari takes of the memory
# with its network, and how long to wait when the list is empty.
WIN_LIST_PATH = '/atomicdb/api/prove-list'
WIN_LIST_SENDERS = 2
WIN_LIST_MOST = 64
WIN_LIST_JOB_MB = 450
WIN_LIST_PAUSE_SECONDS = 60
# The least time a search may go without a new UCI ``nodes`` counter before
# the heartbeat stops renewing its lease.  The engine prints that counter only
# at the end of an iteration (or per line with MultiPV), and each iteration of
# iterative deepening costs about as much as all the ones before it together:
# late in a 2B search on a slow slot one iteration takes longer than this.  So
# the grace grows with the search (``CurrentTaskState.grace``): twice the age
# the search had at its last counter, never less than this floor.
#
# Since build 2026112501 that rule applies only to a search whose budget or
# speed is not known yet.  Otherwise the lease is renewed while the engine
# process runs and the search is younger than FACTOR x its expected length
# (budget / nodes per second) + MARGIN (``CurrentTaskState.renewal_limit``):
# the grown grace still let deep iterations of 2G-node tasks go quiet past
# it, and task 5275448 was leased 217 times without a result.
HEARTBEAT_PROGRESS_GRACE_SECONDS = 5 * 60
HEARTBEAT_PROGRESS_GRACE_FACTOR = 2
HEARTBEAT_EXPECTED_FACTOR = 2
HEARTBEAT_EXPECTED_MARGIN_SECONDS = 10 * 60
# The heartbeat answers this way when the lease is no longer this slot's: the
# task went back to the queue (and maybe to another worker), so the search
# could never be submitted.
HEARTBEAT_LOST_LEASE_ERRORS = frozenset({'stale-lease', 'not-your-lease'})
MAX_REPORTED_NPS = 10 ** 12
# Fallos de motor SEGUIDOS tras los que el hilo SOLVE se apaga solo.  Se
# reintenta un par de veces por si el fallo era transitorio (memoria, fichero
# bloqueado, disco lleno) y se abandona: un binario sin el comando ``solve``
# no aprende a resolverlo esperando, y seguir pidiendo tareas solo las pasea
# por un arriendo de veinte minutos para devolverlas intactas.
SOLVER_ENGINE_FAILURE_LIMIT = 3
# Stopping (Ctrl+C, SIGTERM, Ctrl+Break, the console window closed): the
# engines get ENGINE_QUIT_SECONDS to obey ``quit`` before they are killed, a
# result already on its way to the server gets STOP_JOIN_SECONDS, and then
# every lease still held goes back in one ``api/release`` call that is given
# up after RELEASE_TIMEOUT_SECONDS.  Windows ends a process about five
# seconds after its console window is closed, and the three together stay
# under that.
ENGINE_QUIT_SECONDS = 1.0
STOP_JOIN_SECONDS = 0.5
RELEASE_TIMEOUT_SECONDS = 3
# After a failed search the job waits before it asks for more work, doubling
# up to the cap: a position that crashes the engine is handed back at once
# (``_hand_back``), and without a pause the same job would take it straight
# back and crash on it in a loop.
ENGINE_FAILURE_BACKOFF_SECONDS = 10
ENGINE_FAILURE_BACKOFF_MAX_SECONDS = 300
CONSOLE_CLOSE_WAIT_SECONDS = 4.5
# Draining (the first Ctrl+C, § Drain): how long the running searches get
# before the worker stops as a second Ctrl+C would, how often the console is
# told how long is left, and how often a waiting job looks at the drain.
DRAIN_TIMEOUT_DEFAULT_SECONDS = 10 * 60
# Without an explicit --drain-timeout the hard stop waits for the longest
# running search too: its estimated time left times this margin, at most this
# long after the first Ctrl+C (§ Drain).
DRAIN_ADAPTIVE_MARGIN = 1.25
DRAIN_ADAPTIVE_MAX_SECONDS = 2 * 60 * 60
DRAIN_STATUS_SECONDS = 60
DRAIN_POLL_SECONDS = 0.25
# CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT and CTRL_SHUTDOWN_EVENT: Windows ends
# the process as soon as its console handlers return.
_CONSOLE_CLOSE_EVENTS = (2, 5, 6)

# Each HTTP-calling thread keeps its own Session.  This reuses a healthy TLS
# connection without sharing requests.Session concurrently between threads.
_HTTP_THREAD_LOCAL = threading.local()


def _http_session():
    session = getattr(_HTTP_THREAD_LOCAL, 'session', None)
    if session is None:
        session = requests.Session()
        # A POST is safe to retry only while connecting: no request has reached
        # the server yet.  Read/status retries remain with the protocol loops,
        # which preserve lease nonces and immutable submit payloads.
        retry = Retry(
            total=HTTP_CONNECT_RETRIES,
            connect=HTTP_CONNECT_RETRIES,
            read=0,
            redirect=0,
            status=0,
            other=0,
            allowed_methods=None,
            backoff_factor=0.25,
        )
        adapter = HTTPAdapter(max_retries=retry, pool_connections=1,
                              pool_maxsize=1)
        session.mount('http://', adapter)
        session.mount('https://', adapter)
        _HTTP_THREAD_LOCAL.session = session
    return session


class WorkerUpdateError(Exception):
    pass


class EngineUpdateError(Exception):
    """A published engine could not be installed; the running one stays."""


class EngineExited(Exception):
    """The engine process ended in the middle of a search."""

    def __init__(self, message, code=None):
        super().__init__(message)
        self.code = code


# How an engine ends when a console or terminal stops everything attached to
# it: Ctrl+C, Ctrl+Break and a closed window on Windows (STATUS_CONTROL_C_EXIT),
# SIGINT, SIGTERM and SIGHUP elsewhere.  It reaches the engines at the same
# moment as this worker, whose stop may not have begun yet.
_CONSOLE_EXIT_CODES = frozenset({
    0xC000013A, -int(signal.SIGINT), -int(signal.SIGTERM),
    -int(getattr(signal, 'SIGHUP', 1))})
# How long a job whose engine ended that way waits for the stop before it
# starts another engine, as it does after any other engine failure.
STOP_GRACE_SECONDS = 2


class LeaseRequestError(Exception):
    """Lease outcome whose commit status is known or indeterminate."""

    def __init__(self, message, ambiguous=True):
        super().__init__(message)
        self.ambiguous = ambiguous


class CurrentTaskState:
    """Thread-safe snapshot of the assignment currently making progress.

    A live Python process is not sufficient evidence that Stockfish is alive.
    Heartbeats name the assignment only while its search is believed alive;
    once they stop, the server lets the lease expire and fences a
    replacement assignment with a new lease token.

    Since build 2026112501 a search is believed alive while its engine
    process runs (``alive``, given to ``start``) and the search is younger
    than ``HEARTBEAT_EXPECTED_FACTOR`` times its expected length (budget /
    nodes per second) plus ``HEARTBEAT_EXPECTED_MARGIN_SECONDS``
    (``renewal_limit``).  Before, it had to have printed a node counter
    within ``grace``, and an engine prints one only at the end of an
    iteration: a deep iteration of a 2G-node task outlasted that, its lease
    lapsed and the task was searched again from zero elsewhere (task
    5275448: 217 attempts, no result).  An engine that hangs while its
    process lives is still caught, at the expected-length bound; one whose
    process died at once.  The old rule remains for a search whose budget
    or speed is not known yet.

    When the server says the lease is gone (``mark_lost``), the task is
    flagged so that its search is never submitted, and the heartbeat stops
    naming it.  The flag belongs to that one assignment: ``start`` and
    ``clear`` reset it, and every slot has its own state.
    """

    def __init__(self, clock=time.monotonic):
        self._clock = clock
        self._lock = threading.Lock()
        self._task_id = None
        self._lease_token = ''
        self._nps = 0
        self._last_nodes = -1
        self._started_at = 0.0
        self._progress_at = 0.0
        self._lost = False
        self._budget = 0
        self._alive = None
        # The speed this slot's engine last reported, kept across tasks: the
        # estimate for a search that has not reported its own yet.
        self._known_nps = 0

    def start(self, task_id, lease_token='', budget_nodes=0, alive=None):
        """``alive``: a callable that says whether the engine process still
        runs (``_engine_alive``); None when nobody can tell."""
        with self._lock:
            self._task_id = task_id
            self._lease_token = lease_token or ''
            self._alive = alive
            try:
                self._budget = max(0, int(budget_nodes or 0))
            except (TypeError, ValueError, OverflowError):
                self._budget = 0
            self._nps = 0
            self._last_nodes = -1
            self._lost = False
            # Give a newly started engine one grace window to report its first
            # UCI node counter.
            self._started_at = self._progress_at = self._clock()

    def progress(self, nodes, elapsed):
        try:
            nodes = int(nodes)
            elapsed = float(elapsed)
        except (TypeError, ValueError, OverflowError):
            return
        if nodes < 0 or elapsed <= 0:
            return
        with self._lock:
            if self._task_id is None or nodes <= self._last_nodes:
                return
            self._last_nodes = nodes
            self._nps = min(MAX_REPORTED_NPS,
                            max(0, round(nodes / elapsed)))
            if self._nps > 0:
                self._known_nps = self._nps
            self._progress_at = self._clock()

    def clear(self):
        with self._lock:
            self._task_id = None
            self._lease_token = ''
            self._nps = 0
            self._last_nodes = -1
            self._started_at = 0.0
            self._progress_at = 0.0
            self._lost = False
            self._budget = 0
            self._alive = None

    def seconds_left(self):
        """How long the search in progress still needs at its speed so far:
        (budget - nodes searched) / nodes per second, less the time since
        it last reported.  None when no search is running or it has not
        reported its speed yet (§ Drain)."""
        with self._lock:
            if (self._task_id is None or self._budget <= 0
                    or self._nps <= 0 or self._last_nodes < 0):
                return None
            left = max(0, self._budget - self._last_nodes) / self._nps
            return max(0.0, left - (self._clock() - self._progress_at))

    def _grace(self):
        # Twice the age the search had when it last reported progress, not
        # its age now: a grace that grew with the clock would grow as fast as
        # the silence it measures, and a frozen engine would never be caught.
        # The next iteration of iterative deepening costs about as much as all
        # the earlier ones together, so it reports within one more such age;
        # the factor 2 leaves room for one that costs twice that.
        age = max(0.0, self._progress_at - self._started_at)
        return max(HEARTBEAT_PROGRESS_GRACE_SECONDS,
                   HEARTBEAT_PROGRESS_GRACE_FACTOR * age)

    def grace(self):
        """Seconds of silence the current search may have before the
        heartbeat stops renewing its lease, for a search whose budget or
        speed is not known (``renewal_limit`` is None)."""
        with self._lock:
            return self._grace()

    def _renewal_limit(self):
        nps = self._nps or self._known_nps
        if self._budget <= 0 or nps <= 0:
            return None
        return (HEARTBEAT_EXPECTED_FACTOR * self._budget / nps
                + HEARTBEAT_EXPECTED_MARGIN_SECONDS)

    def renewal_limit(self):
        """The age past which the heartbeat stops renewing the lease of the
        current search: twice its expected length plus a margin.  None
        when its budget or the engine's speed is not known."""
        with self._lock:
            return self._renewal_limit()

    def _renewable(self):
        """Whether the search in progress is believed alive (see the class
        docstring).  Called under the lock."""
        if self._alive is not None:
            try:
                if not self._alive():
                    return False        # the engine process has ended
            except Exception:                        # noqa: BLE001
                return False
        now = self._clock()
        limit = self._renewal_limit()
        if limit is not None:
            return now - self._started_at <= limit
        return now - self._progress_at <= self._grace()

    def mark_lost(self, task_id, lease_token, on_lost=None):
        """The server no longer holds ``task_id`` for this slot.

        True only when that is still the assignment in progress, with the
        same lease token, and it was not flagged already; ``on_lost`` (which
        stops the engine's search) then runs under the state's lock, so the
        slot cannot start the next task's search in between and have that one
        stopped instead.  A beat answered after the slot moved on changes
        nothing.
        """
        with self._lock:
            if (self._task_id is None or self._task_id != task_id
                    or self._lease_token != (lease_token or '')
                    or self._lost):
                return False
            self._lost = True
            if on_lost is not None:
                try:
                    on_lost()
                except Exception as exc:             # noqa: BLE001
                    print(f'task {task_id}: could not stop the search: '
                          f'{ascii_text(exc)}', flush=True)
            return True

    def lost(self, task_id):
        """True when the lease of ``task_id`` (the current task) is gone."""
        with self._lock:
            return self._lost and self._task_id == task_id

    def snapshot(self):
        with self._lock:
            if (self._task_id is None or self._lost
                    or not self._renewable()):
                return None
            return {
                'id': self._task_id,
                'lease_token': self._lease_token,
                'nps': self._nps,
            }


def _worker_build(source):
    """Validate worker structure and read its build without executing it."""
    try:
        text = source.decode('utf-8', errors='strict')
        tree = ast.parse(text)
    except (UnicodeError, SyntaxError) as exc:
        raise WorkerUpdateError(f'invalid worker source: {exc}') from exc

    names = ('ATOMICDB_WORKER_UPDATE_PROTOCOL', 'ATOMICDB_WORKER_BUILD')
    values = {}
    for node in tree.body:
        if not isinstance(node, ast.Assign):
            continue
        assigned = [target.id for target in node.targets
                    if isinstance(target, ast.Name) and target.id in names]
        if not assigned:
            continue
        if len(node.targets) != 1 or len(assigned) != 1:
            raise WorkerUpdateError(
                'worker version assignments must be simple')
        name = assigned[0]
        if name in values:
            raise WorkerUpdateError(f'duplicate worker assignment: {name}')
        if (not isinstance(node.value, ast.Constant)
                or not isinstance(node.value.value, int)
                or isinstance(node.value.value, bool)):
            raise WorkerUpdateError(
                f'worker assignment is not an integer: {name}')
        values[name] = node.value.value

    protocol = values.get('ATOMICDB_WORKER_UPDATE_PROTOCOL')
    build = values.get('ATOMICDB_WORKER_BUILD')
    if protocol != ATOMICDB_WORKER_UPDATE_PROTOCOL:
        raise WorkerUpdateError('unsupported or missing update protocol')
    if build is None:
        raise WorkerUpdateError('missing worker build')

    functions = {node.name for node in tree.body
                 if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef))}
    classes = {node.name for node in tree.body if isinstance(node, ast.ClassDef)}
    required_functions = {
        'main', '_install_worker_update', '_submit_until_definitive'}
    if not required_functions.issubset(functions) or 'Engine' not in classes:
        raise WorkerUpdateError('worker source is missing required structure')

    has_main_guard = any(
        isinstance(node, ast.If)
        and isinstance(node.test, ast.Compare)
        and isinstance(node.test.left, ast.Name)
        and node.test.left.id == '__name__'
        and len(node.test.ops) == 1
        and isinstance(node.test.ops[0], ast.Eq)
        and len(node.test.comparators) == 1
        and isinstance(node.test.comparators[0], ast.Constant)
        and node.test.comparators[0].value == '__main__'
        and any(isinstance(child, ast.Expr)
                and isinstance(child.value, ast.Call)
                and isinstance(child.value.func, ast.Name)
                and child.value.func.id == 'main'
                for child in node.body)
        for node in tree.body)
    if not has_main_guard:
        raise WorkerUpdateError('worker source is missing its main guard')
    return build


def _download_worker(server):
    """Fetch the worker only from a fixed path on the exact HTTPS origin."""
    origin = urlparse(server)
    if (origin.scheme != 'https' or not origin.hostname
            or origin.username or origin.password):
        raise WorkerUpdateError(
            'auto-update requires a credential-free HTTPS -S URL')
    url = server.rstrip('/') + '/atomicdb/engines/atomicdb_worker.py'
    # The query prevents an intermediary from replaying an old cached worker.
    url += f'?current_build={ATOMICDB_WORKER_BUILD}&_={int(time.time())}'
    response = None
    try:
        response = _http_session().get(
            url,
            timeout=(WORKER_UPDATE_CONNECT_TIMEOUT_SECONDS,
                     WORKER_UPDATE_READ_TIMEOUT_SECONDS),
            stream=True,
            allow_redirects=False,
            headers={
                'Cache-Control': 'no-cache',
                'Accept-Encoding': 'identity',
            },
        )
        if 300 <= response.status_code < 400:
            raise WorkerUpdateError('worker download redirected')
        response.raise_for_status()
        final = urlparse(response.url)
        if ((final.scheme, final.hostname, final.port)
                != (origin.scheme, origin.hostname, origin.port)):
            raise WorkerUpdateError('worker download changed origin')
        encoding = response.headers.get('Content-Encoding', 'identity').lower()
        if encoding != 'identity':
            raise WorkerUpdateError('worker download used unexpected encoding')
        declared = response.headers.get('Content-Length')
        if declared is not None:
            try:
                declared = int(declared)
            except ValueError as exc:
                raise WorkerUpdateError('invalid worker Content-Length') from exc
            if declared < 1 or declared > WORKER_UPDATE_MAX_BYTES:
                raise WorkerUpdateError('worker download has an invalid size')
        chunks = []
        received = 0
        deadline = time.monotonic() + WORKER_UPDATE_TOTAL_TIMEOUT_SECONDS
        for chunk in response.iter_content(chunk_size=64 * 1024):
            if time.monotonic() > deadline:
                raise WorkerUpdateError('worker download exceeded its deadline')
            if not chunk:
                continue
            received += len(chunk)
            if received > WORKER_UPDATE_MAX_BYTES:
                raise WorkerUpdateError('worker download exceeds the size limit')
            chunks.append(chunk)
        if declared is not None and received != declared:
            raise WorkerUpdateError('worker download length mismatch')
        if received == 0:
            raise WorkerUpdateError('worker download is empty')
        return b''.join(chunks)
    except requests.RequestException as exc:
        raise WorkerUpdateError(f'worker download failed: {exc}') from exc
    finally:
        if response is not None:
            response.close()


@contextmanager
def _worker_update_lock(script):
    """Best-effort cross-platform lock for workers sharing one script."""
    lock_path = script.with_name(script.name + '.update.lock')
    handle = open(lock_path, 'a+b')
    locked = False
    try:
        try:
            if os.name == 'nt':
                import msvcrt
                handle.seek(0, os.SEEK_END)
                if handle.tell() == 0:
                    handle.write(b'0')
                    handle.flush()
                handle.seek(0)
                msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
            else:
                import fcntl
                fcntl.flock(handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            yield False
            return
        locked = True
        yield True
    finally:
        if locked:
            try:
                if os.name == 'nt':
                    import msvcrt
                    handle.seek(0)
                    msvcrt.locking(handle.fileno(), msvcrt.LK_UNLCK, 1)
                else:
                    import fcntl
                    fcntl.flock(handle.fileno(), fcntl.LOCK_UN)
            except OSError:
                pass
        handle.close()


def _atomic_write(path, content, mode):
    """Write and fsync a sibling temp, then atomically replace path."""
    fd, temp_name = tempfile.mkstemp(prefix=path.name + '.', suffix='.tmp',
                                     dir=str(path.parent))
    temp = Path(temp_name)
    try:
        with os.fdopen(fd, 'wb') as stream:
            stream.write(content)
            stream.flush()
            os.fsync(stream.fileno())
        os.chmod(temp, mode)
        if (hashlib.sha256(temp.read_bytes()).digest()
                != hashlib.sha256(content).digest()):
            raise WorkerUpdateError('staged worker hash mismatch')
        os.replace(temp, path)
    finally:
        try:
            temp.unlink()
        except FileNotFoundError:
            pass


def _install_worker_update(server, script_path=None):
    """Install a newer official worker. Return True when restart is needed.

    All errors are fail-open: the currently running, known-good worker remains
    in memory and callers may continue processing tasks.
    """
    script = Path(script_path or __file__).resolve()
    try:
        candidate = _download_worker(server)
        remote_build = _worker_build(candidate)
        candidate.decode('utf-8', errors='strict')
        compile(candidate, str(script), 'exec')
        if remote_build < ATOMICDB_WORKER_BUILD:
            raise WorkerUpdateError(
                f'refusing worker downgrade {ATOMICDB_WORKER_BUILD}->{remote_build}')
        if remote_build == ATOMICDB_WORKER_BUILD:
            return False
        if script.is_symlink() or not script.is_file():
            raise WorkerUpdateError('worker script is not a regular file')
        with _worker_update_lock(script) as acquired:
            if not acquired:
                return False
            current = script.read_bytes()
            disk_build = _worker_build(current)
            if current == candidate:
                # Another worker installed it while this process kept running.
                return True
            if disk_build > remote_build:
                raise WorkerUpdateError(
                    f'refusing worker downgrade {disk_build}->{remote_build}')
            if disk_build == remote_build:
                raise WorkerUpdateError(
                    f'worker build {remote_build} was reused with different bytes')
            mode = stat.S_IMODE(script.stat().st_mode)
            backup = script.with_name(script.name + '.previous')
            _atomic_write(backup, current, mode)
            _atomic_write(script, candidate, mode)
            if script.read_bytes() != candidate:
                raise WorkerUpdateError('installed worker verification failed')
        print(f'AtomicDB worker update: build {ATOMICDB_WORKER_BUILD} -> '
              f'{remote_build}; restarting between batches', flush=True)
        return True
    # Updating is optional infrastructure: a bug, permission problem or odd
    # HTTP response here must never stop a known-good analysis worker.
    except Exception as exc:
        print(f'AtomicDB worker auto-update skipped: {exc}', flush=True)
        return False


def _restart_updated_worker(script_path=None, once=False):
    """Exec the installed worker; keep running old code if exec itself fails.

    POSIX replaces the process image with ``os.execv``.  Windows has no exec:
    its C runtime emulates one by starting a new process and exiting, and it
    joins the arguments WITHOUT quoting them, so a Python, a script or an
    argument with a space reached the new process in pieces -- the old
    worker was already gone and the new one could not even open its script.
    There ``_spawn_replacement`` starts the new worker itself and this one
    exits only once the new one is running.  ``once`` is ``--once``: the run
    is a single pass that the new worker then does in full.

    The validated new file stays on disk and ``.previous`` remains available
    for manual recovery. Automatic rollback here would race with another
    process that already restarted successfully from the shared script.
    """
    script = Path(script_path or __file__).resolve()
    argv = [sys.executable, str(script), *sys.argv[1:]]
    # A password typed at the start is in no file and on no command line, and
    # nobody may be there to type it again.
    if _asked_password:
        os.environ[RESTART_PASSWORD_ENV] = _asked_password
    try:
        if os.name == 'nt':
            return _spawn_replacement(argv, once=once)
        os.execv(sys.executable, argv)
    except OSError as exc:
        print(f'AtomicDB worker restart failed: {exc}; the validated update '
              'is installed and will load on the next start', flush=True)
        return False
    finally:
        os.environ.pop(RESTART_PASSWORD_ENV, None)
    return True


def _inheritable_stdio(stream):
    """What a replacement process should get for ``stream``.

    Its own descriptor, so a console or a redirected log keeps receiving the
    output.  Without one (pythonw.exe, some services) the child gets DEVNULL:
    left to its defaults it would be handed a dead pipe and die on its first
    print.
    """
    try:
        if stream is not None:
            stream.flush()
            return stream.fileno()
    except (AttributeError, OSError, ValueError):
        pass
    return subprocess.DEVNULL


def _spawn_replacement(argv, grace=WORKER_RESTART_GRACE_SECONDS,
                       exit_process=os._exit, once=False):
    """Windows restart: start ``argv`` as a new worker, then leave.

    The list form of ``subprocess`` quotes every argument, spaces included.
    This process exits (``os._exit``: every job ends at once, exactly as an
    exec would end them) only after the new one has stayed up for ``grace``
    seconds; a new worker that ends sooner -- a bad command line, a missing
    module, job threads that all crashed (which still exits 0) -- leaves this
    one running the old build, as a failed exec does.  With ``once`` the run
    is a single pass: this process waits for the new worker's pass and ends
    with its exit code, and a pass already finished cleanly within the grace
    counts as done.
    """
    try:
        child = subprocess.Popen(
            argv, stdin=subprocess.DEVNULL,
            stdout=_inheritable_stdio(sys.stdout),
            stderr=_inheritable_stdio(sys.stderr))
    except OSError as exc:
        print(f'AtomicDB worker restart failed: {exc}; the validated update '
              'is installed and will load on the next start', flush=True)
        return False
    try:
        code = child.wait(timeout=grace)
        handed_over = once and code == 0
    except subprocess.TimeoutExpired:
        print(f'AtomicDB worker restarted as process {child.pid}', flush=True)
        code = child.wait() if once else 0
        handed_over = True
    if handed_over:
        for stream in (sys.stdout, sys.stderr):
            try:
                stream.flush()
            except (AttributeError, OSError, ValueError):
                pass
        # A Windows status (0xC000013A after Ctrl+C) does not fit the C int
        # of os._exit; its two's complement exits with the same status.
        exit_process(code - 2 ** 32 if code >= 2 ** 31 else code)
        return True     # reached only when a test replaces exit_process
    print(f'AtomicDB worker restart failed: the new process exited with code '
          f'{code}; this one keeps running the previous build. The validated '
          'update is installed and will load on the next start', flush=True)
    return False


def _submit_until_definitive(server, payload, task_id):
    """Keep one immutable result until the server answers definitively."""
    failures = 0
    transient_statuses = {408, 425, 429}
    while True:
        try:
            response = _http_session().post(
                server + '/atomicdb/api/submit', data=payload,
                timeout=(SUBMIT_CONNECT_TIMEOUT_SECONDS,
                         SUBMIT_READ_TIMEOUT_SECONDS))
            if (response.status_code >= 500
                    or response.status_code in transient_statuses):
                raise requests.RequestException(
                    f'transient HTTP {response.status_code}')
            if 200 <= response.status_code < 300:
                try:
                    body = response.json()
                except Exception as exc:
                    raise requests.RequestException(
                        'non-JSON success response') from exc
                if not isinstance(body, dict) or not body.get('ok'):
                    raise requests.RequestException(
                        'success response did not acknowledge the submit')
            elif not 400 <= response.status_code < 500:
                raise requests.RequestException(
                    f'indeterminate HTTP {response.status_code}')
            return response
        except requests.RequestException as exc:
            failures += 1
            delay = min(
                SUBMIT_RETRY_INITIAL_SECONDS
                * (2 ** min(failures - 1, 5)),
                SUBMIT_RETRY_MAX_SECONDS)
            print(f'task {task_id} submit transport error: {exc}; '
                  f'retrying the same result in {delay}s', flush=True)
            time.sleep(delay)


def _lost_lease_error(response):
    """The heartbeat's ``error`` when it says the lease is gone, else None."""
    if getattr(response, 'status_code', None) != 409:
        return None
    try:
        body = response.json()
    except Exception:                                # noqa: BLE001
        return None
    error = body.get('error') if isinstance(body, dict) else None
    return error if error in HEARTBEAT_LOST_LEASE_ERRORS else None


_STARTED = time.monotonic()


def _age_seconds():
    """How long this process has run: a stop asked for on the website before
    it started was meant for the process before it."""
    return int(time.monotonic() - _STARTED)


def _asks_to_stop(response):
    """The heartbeat's ``stop``: "Stop after this search" on the workers
    page (Max, 28-Dec-2026)."""
    try:
        body = response.json()
    except (ValueError, TypeError):
        return False
    return isinstance(body, dict) and body.get('stop') is True


def _heartbeat_loop(server, auth, current_task, stop, on_lease_lost=None,
                    leave=None):
    """Keep capacity visible during long blocking engine searches.

    A 409 that says the lease of the task it named is gone flags that task
    (``CurrentTaskState.mark_lost``) and calls ``on_lease_lost`` to stop its
    search: whatever it found could only be refused at submit.  Each slot runs
    its own loop with its own state and engine, so only that slot stops.
    """
    while not stop.wait(HEARTBEAT_INTERVAL_SECONDS):
        try:
            current = current_task.snapshot()
            payload = dict(auth, worker_build=ATOMICDB_WORKER_BUILD,
                           nps=current['nps'] if current else 0,
                           age=_age_seconds())
            if current:
                payload.update(task_id=current['id'],
                               lease_token=current['lease_token'])
            response = _http_session().post(
                server + '/atomicdb/api/heartbeat', data=payload,
                timeout=(SUBMIT_CONNECT_TIMEOUT_SECONDS, 30))
            error = _lost_lease_error(response) if current else None
            if error is not None:
                if current_task.mark_lost(current['id'],
                                          current['lease_token'],
                                          on_lease_lost):
                    print(f"task {current['id']}: the server answered "
                          f'{error}; stopping its search, which can no '
                          'longer be submitted', flush=True)
            else:
                response.raise_for_status()
                if leave is not None:
                    leave.asked(_asks_to_stop(response))
        except requests.RequestException as exc:
            print(f'heartbeat skipped: {exc}', flush=True)
        if SESSION.due():
            _say(SESSION.status_line())


def _refusal(response, server):
    """Why the server gives no lease.  "upgrade-required": the engine has an
    old net (from 2-Jan-2027 on), or this program is too old."""
    try:
        payload = response.json()
    except (ValueError, TypeError):
        payload = None
    reason = payload.get('error') if isinstance(payload, dict) else None
    if reason != 'upgrade-required':
        return f'HTTP {response.status_code}'
    guide = f'{server}/atomicdb/docs/contributing/'
    return ('this engine has an old net and gets no work; download the worker '
            f'again and start it without --engine: {guide}')


def _request_tasks(server, auth, lease_session):
    """Request one lease while preserving replay semantics.

    Transport failures, 5xx responses and malformed 2xx bodies may all occur
    after the assignment committed, so their nonce must be retried unchanged.
    A valid 2xx payload or a definitive 4xx response ends the logical request.
    """
    try:
        response = _http_session().post(
            server + '/atomicdb/api/lease',
            data=dict(auth, lease_session=lease_session,
                      age=_age_seconds()),
            timeout=(LEASE_CONNECT_TIMEOUT_SECONDS,
                     LEASE_READ_TIMEOUT_SECONDS))
    except requests.RequestException as exc:
        raise LeaseRequestError(str(exc), ambiguous=True) from exc
    status = response.status_code
    if 400 <= status < 500:
        raise LeaseRequestError(_refusal(response, server), ambiguous=False)
    if not 200 <= status < 300:
        raise LeaseRequestError(f'HTTP {status}', ambiguous=True)
    try:
        payload = response.json()
    except (ValueError, TypeError) as exc:
        raise LeaseRequestError(f'invalid JSON: {exc}', ambiguous=True) from exc
    if not isinstance(payload, dict) or not isinstance(payload.get('tasks'), list):
        raise LeaseRequestError('invalid lease response schema', ambiguous=True)
    return payload['tasks']


# ---------------------------------------------------------------------------
# Stopping
# ---------------------------------------------------------------------------
#
# Before this, a stopped worker left its tasks LEASED on the server until
# their heartbeat had been silent for the whole lease window, and only then
# did anybody else get them.  Now a stop ends the engines, hands every lease
# still held back with one ``api/release`` call, and exits.  A server that
# does not know the endpoint answers 404, and the worker exits as it always
# has: its leases then expire as they always did.


@contextmanager
def _held_lock(lock, timeout=1.0):
    """``with lock`` for the paths a stop takes: it gives up after
    ``timeout`` seconds (and yields False) instead of waiting on a lock that
    an interrupted thread may never release."""
    acquired = lock.acquire(timeout=timeout)
    try:
        yield acquired
    finally:
        if acquired:
            lock.release()


class _EngineProcesses:
    """The engine processes this worker runs, so that a stop can end them.

    Weakly held: a process its owner dropped without closing (an engine
    that failed its handshake) is not kept alive by being listed here.
    """

    def __init__(self):
        self._lock = threading.Lock()
        self._processes = weakref.WeakSet()

    def add(self, process):
        with self._lock:
            self._processes.add(process)

    def discard(self, process):
        with self._lock:
            self._processes.discard(process)

    def snapshot(self):
        with _held_lock(self._lock) as acquired:
            return list(self._processes) if acquired else []


_ENGINE_PROCESSES = _EngineProcesses()


def _engine_process_options():
    """``subprocess.Popen`` options that keep a console's Ctrl+C away from
    an engine.

    A Ctrl+C typed in a console or terminal goes to every process attached
    to it, the engines included, and an engine ended by it cannot finish the
    search that the first Ctrl+C (§ Drain) wants finished.  So each engine
    starts in a process group of its own: on Windows a new process group,
    which ignores Ctrl+C (Ctrl+Break and a closing window still reach it, and
    both stop the worker at once anyway); elsewhere a new session, which
    neither the terminal's SIGINT nor its SIGHUP reaches.

    The engines still end with the worker: every stop ends them itself
    (``_stop_engines``), and a worker that dies without stopping closes their
    standard input, on which a UCI engine quits.
    """
    if os.name == 'nt':
        return {'creationflags': getattr(subprocess,
                                         'CREATE_NEW_PROCESS_GROUP', 0x200)}
    return {'start_new_session': True}


def _close_pipe(stream):
    """Close one end of an engine's pipe; never raises.

    A text pipe to an engine that has exited still holds whatever was last
    written into it (a ``quit``, say) when the write failed.  Left to the
    garbage collector it tries to send that again and Python prints
    "Exception ignored while finalizing file ... BrokenPipeError".  Closed
    here, the failed flush is swallowed and the file is closed all the same.
    """
    if stream is None:
        return
    try:
        stream.close()
    except (OSError, ValueError):
        pass


def _stop_engines(processes=None, timeout=ENGINE_QUIT_SECONDS):
    """End every engine process this worker runs.  Returns how many were
    killed; never raises.

    ``quit`` first, the UCI way, so an engine leaves its search and exits by
    itself.  One still running ``timeout`` seconds later is killed.  An
    engine that the console's own Ctrl+C or its closing window already ended
    is only reaped.
    """
    if processes is None:
        processes = _ENGINE_PROCESSES.snapshot()
    processes = list(processes)
    for process in processes:
        try:
            if process.poll() is None:
                process.stdin.write('quit\n')
                process.stdin.flush()
        except (AttributeError, OSError, ValueError):
            # It exited between ``poll`` and the write: nothing will ever
            # read this pipe again.
            _close_pipe(getattr(process, 'stdin', None))
    deadline = time.monotonic() + timeout
    killed = []
    for process in processes:
        try:
            process.wait(timeout=max(0.0, deadline - time.monotonic()))
        except subprocess.TimeoutExpired:
            try:
                process.kill()
                killed.append(process)
            except OSError:
                pass
        except Exception:
            pass
    # A killed process is gone at once; this only reaps it, and all of them
    # together get a quarter of a second.
    deadline = time.monotonic() + 0.25
    for process in killed:
        try:
            process.wait(timeout=max(0.0, deadline - time.monotonic()))
        except Exception:
            pass
    return len(killed)


class HeldLeases:
    """The leases this worker holds, for a stop to hand them back.

    One list per (kind, machine): the server gives a machine one live
    assignment of each kind at a time, so a new lease replaces what that job
    -- or the solver -- held before.  A lease leaves the list once the
    server has answered its submit.  One whose search the engine abandoned
    stays: it is this worker's until it expires, and a stop hands it back.
    """

    def __init__(self):
        self._lock = threading.Lock()
        self._leases = {}
        # Set while an update hands everything back to restart the worker
        # (``_hand_over_for_restart``): no job asks for a new lease then.
        self.handing_over = threading.Event()

    def hold(self, kind, machine, tasks):
        entries = [(task['id'], task.get('lease_token') or '')
                   for task in tasks]
        with self._lock:
            self._leases[(kind, machine)] = entries

    def drop(self, kind, machine, task_id):
        with self._lock:
            entries = [entry for entry in self._leases.get((kind, machine), ())
                       if entry[0] != task_id]
            if entries:
                self._leases[(kind, machine)] = entries
            else:
                self._leases.pop((kind, machine), None)

    def snapshot(self):
        """What ``api/release`` is given.  A lease without a token is left
        out: only a token proves to the server whose lease it is."""
        with _held_lock(self._lock) as acquired:
            if not acquired:
                return []
            return [{'kind': kind, 'machine': machine, 'task_id': task_id,
                     'lease_token': token}
                    for (kind, machine), entries in sorted(
                        self._leases.items())
                    for task_id, token in entries if token]


def _release_leases(server, auth, leases, timeout=RELEASE_TIMEOUT_SECONDS,
                    post=None):
    """Hand ``leases`` back in one ``api/release`` call.

    Returns ``(released, problem)``: how many the server took back, or None
    with the reason it did not say -- a server without the endpoint (404),
    any other refusal, a network error, or no answer in ``timeout`` seconds.
    The request runs on a thread of its own and is abandoned at that
    deadline: the HTTP timeouts bound the connection and each read, not the
    whole exchange, and not a name lookup at all.
    """
    post = post or requests.post
    outcome = {}

    def call():
        try:
            response = post(
                server.rstrip('/') + '/atomicdb/api/release',
                data=dict(auth, leases=json.dumps(leases)),
                timeout=(timeout, timeout), allow_redirects=False)
            if response.status_code != 200:
                outcome['problem'] = f'HTTP {response.status_code}'
                return
            outcome['released'] = int(response.json()['released'])
        except Exception as exc:
            outcome['problem'] = str(exc) or type(exc).__name__

    thread = threading.Thread(target=call, name='atomicdb-release',
                              daemon=True)
    thread.start()
    thread.join(timeout)
    if 'released' in outcome:
        return outcome['released'], ''
    return None, outcome.get('problem', f'no answer within {timeout:g}s')


def _describe_release(released, named):
    """What a stop says once ``api/release`` answered for ``named`` leases.

    The server takes back only a lease that is still this worker's under
    the same token.  One it does not take back had already gone back to the
    queue: its heartbeat had stopped naming it (``CurrentTaskState
    .snapshot``: an engine that died, or a search past twice its expected
    length; before build 2026112501 also any deep iteration that outlasted
    the progress grace) and the recycler requeued it ``LEASE_MINUTES``
    later, as for any silent lease.
    Nothing is lost either way.
    """
    if released >= named:
        return f'the server took back {released}'
    gone = named - released
    return (f'the server took back {released}; '
            f'{_count(gone, "task")} {"was" if gone == 1 else "were"} '
            'already back in the queue (the lease had lapsed)')


def _say(message):
    """Print for a stop: a console that is closing must not stop the stop."""
    try:
        print(message, flush=True)
    except Exception:
        pass


class GracefulStop:
    """What the worker does once it is told to stop, done once.

    1. ``stop`` is set: no job takes another task, and nothing searched from
       then on is submitted.
    2. Every engine is told to quit, and killed if it does not
       (``_stop_engines``).
    3. A result already on its way to the server gets a moment to arrive
       (``STOP_JOIN_SECONDS``), and every lease still held goes back in one
       ``api/release`` call (``_release_leases``).  Nothing held, no call.
    4. The status line is printed once more: what this worker did since it
       started (requested by rhaxier, 25-Dec-2026).

    The caller exits afterwards.  ``run`` may be called from more than one
    thread -- the main thread on a signal, the console handler on Windows
    when the window closes -- and the first does the work while the others
    wait for it, at most ``wait`` seconds.
    """

    def __init__(self, server, auth, held, stop, threads=(), processes=None):
        self.server, self.auth, self.held, self.stop = server, auth, held, stop
        self.threads = list(threads)
        self.processes = processes
        # The last line; None: what the searches did.
        self.status = None
        self.requested = threading.Event()
        self.done = threading.Event()
        self._lock = threading.Lock()
        self._started = False

    def run(self, wait=None):
        self.requested.set()
        with self._lock:
            first, self._started = not self._started, True
        if not first:
            self.done.wait(wait)
            return
        try:
            self.stop.set()
            processes = (self.processes.snapshot() if self.processes
                         is not None else None)
            _stop_engines(processes)
            deadline = time.monotonic() + STOP_JOIN_SECONDS
            for thread in self.threads:
                if thread.ident is None or thread is threading.current_thread():
                    continue
                thread.join(max(0.0, deadline - time.monotonic()))
            leases = self.held.snapshot()
            if leases:
                _say(f'stopping: handing {len(leases)} task(s) back to the '
                     'server')
                released, problem = _release_leases(self.server, self.auth,
                                                    leases)
                if released is None:
                    _say(f'the server did not take them back ({problem}); '
                         'they return to the queue when their leases expire')
                else:
                    _say(_describe_release(released, len(leases)))
        except Exception as exc:  # a stop must always end in an exit
            _say(f'stop: {exc}')
        finally:
            try:
                _say((self.status or SESSION.status_line)())
            finally:
                self.done.set()


def parse_duration(text):
    """'600' or '600s' -> 600.0, '10m' -> 600.0, '1.5h' -> 5400.0, '0' -> 0.

    The argparse ``type`` of --drain-timeout: a plain number is seconds.
    """
    match = re.fullmatch(r'(\d+(?:\.\d+)?)\s*([smh]?)',
                         str(text).strip().lower())
    if not match:
        raise argparse.ArgumentTypeError(
            f'{text!r} is not a duration (examples: 0, 90s, 10m, 1h)')
    return float(match.group(1)) * {'': 1, 's': 1, 'm': 60,
                                    'h': 3600}[match.group(2)]


class Drain:
    """The first Ctrl+C: the running searches finish, nothing new starts.

    Requested by Eclipsia (24-Nov-2026).  Once ``begin`` has been called:

    1. No job asks for another task.  A job that is searching finishes its
       search, sends the result as usual and then says so
       (``finished``: "[N] has finished working") and ends.  A task leased
       just as the drain began is handed back unsearched.
    2. The worker exits once every job has ended (``_supervise``), after
       handing back anything still held.
    3. ``timeout`` seconds after ``begin`` the worker stops as a second
       Ctrl+C would: engines ended, every lease still held handed back in one
       ``api/release`` call (``GracefulStop``).

    A second Ctrl+C, SIGTERM, SIGHUP, Ctrl+Break or a closing console window
    always stops at once.  SIGTERM is not drained on purpose: it is what a
    service manager (systemd, Docker) sends before a SIGKILL that comes after
    a much shorter wait than a search, and a SIGKILL hands nothing back.
    ``timeout`` 0 turns draining off: the first Ctrl+C stops at once, as
    before build 2026112401.

    ``adaptive`` (no --drain-timeout given; build 2026112501): ``timeout`` is
    only the least the hard stop waits.  A 2G-node task of Torom's was still
    searching when the ten minutes ran out.  So the deadline also covers the
    running search that needs longest -- its estimated time left
    (``CurrentTaskState.seconds_left``, the jobs ``watch``-ed here) times
    ``DRAIN_ADAPTIVE_MARGIN`` -- and never comes later than
    ``DRAIN_ADAPTIVE_MAX_SECONDS`` after ``begin``.  It is worked out again
    whenever it is read and only ever moves later: a burst of speed does not
    cut a search short, and a search that has not reported its speed yet
    counts once it has.  The heartbeats keep every lease alive meanwhile:
    they run until the stop, draining or not.
    """

    def __init__(self, timeout, clock=time.monotonic, adaptive=False):
        self.timeout = max(0.0, float(timeout or 0))
        self.adaptive = bool(adaptive)
        self._clock = clock
        self._event = threading.Event()
        self._lock = threading.Lock()
        self._finished = set()
        self._searches = []
        self.began = None
        self.deadline = None
        self._next_status = None

    def watch(self, search):
        """A job's ``CurrentTaskState``, for the adaptive deadline."""
        with self._lock:
            self._searches.append(search)

    def _extend(self):
        """Move an adaptive deadline later if the longest search needs it."""
        if not self.adaptive or self.deadline is None:
            return
        with self._lock:
            searches = list(self._searches)
        left = [seconds for seconds in
                (search.seconds_left() for search in searches)
                if seconds is not None]
        if not left:
            return
        now = self._clock()
        wanted = min(now + max(left) * DRAIN_ADAPTIVE_MARGIN,
                     self.began + max(self.timeout,
                                      DRAIN_ADAPTIVE_MAX_SECONDS))
        with self._lock:
            if wanted > self.deadline:
                self.deadline = wanted

    @property
    def enabled(self):
        return self.timeout > 0

    def is_set(self):
        return self._event.is_set()

    def begin(self, working=None):
        """Start draining; False when it is off or already under way (the
        caller then stops at once).  ``working``: how many jobs are busy."""
        with self._lock:
            if not self.enabled or self._event.is_set():
                return False
            now = self._clock()
            self.began = now
            self.deadline = now + self.timeout
            self._next_status = now + DRAIN_STATUS_SECONDS
            self._event.set()
        busy = (f'{_count(working, "running job")}'
                if working is not None else 'the running jobs')
        _say(f'Termination signal received: no new tasks; waiting for '
             f'{busy} to finish, hard stop in '
             f'{human_duration(self.remaining())} '
             '(Ctrl+C again to stop now)')
        return True

    def remaining(self):
        if self.deadline is None:
            return self.timeout
        self._extend()
        return max(0.0, self.deadline - self._clock())

    def expired(self):
        if self.deadline is None:
            return False
        self._extend()
        return self._clock() >= self.deadline

    def report(self, working):
        """Every ``DRAIN_STATUS_SECONDS`` while draining: how many jobs are
        still at work and how long until the hard stop."""
        with self._lock:
            if self._next_status is None or self._clock() < self._next_status:
                return False
            self._next_status = self._clock() + DRAIN_STATUS_SECONDS
        _say(f'Draining: {_count(working, "job")} still working, hard stop '
             f'in {human_duration(self.remaining())} (Ctrl+C again to stop '
             'now)')
        return True

    def finished(self, name):
        """A job (``name``: its slot, or 'solve') leaves for the drain."""
        with self._lock:
            if name in self._finished:
                return
            self._finished.add(name)
        _say(f'[{name}] has finished working')


class SlotLeave:
    """One job's way out: the worker's own drain, or "Stop after this search"
    pressed for this job on the workers page.

    The job finishes and sends its search and then ends; the worker exits
    with its last job.  Until the job has ended, "Keep running" on the page
    takes the stop back (``asked(False)``).
    """

    def __init__(self, drain, name):
        self._drain = drain
        self._name = name
        self._event = threading.Event()
        self._lock = threading.Lock()
        self._over = False

    def is_set(self):
        return self._event.is_set() or self._drain.is_set()

    def asked(self, stop):
        with self._lock:
            if self._over or stop == self._event.is_set():
                return
            (self._event.set if stop else self._event.clear)()
        _say(f'[{self._name}] stop asked for on the website: finishing this '
             'search first' if stop else
             f'[{self._name}] keeps running (asked for on the website)')

    def leaves(self):
        """True when the job ends here, which can no longer be undone."""
        with self._lock:
            self._over = self._over or self.is_set()
            return self._over

    def finished(self, name):
        self._drain.finished(name)


def _idle_wait(stop, drain, seconds):
    """``stop.wait(seconds)`` for a job that is not searching, which also
    ends at once when a drain begins.  True when the job should leave its
    pause (stopped or draining), as ``stop.wait`` is."""
    if drain is None:
        return stop.wait(seconds)
    deadline = time.monotonic() + seconds
    while True:
        if drain.is_set() or stop.is_set():
            return True
        left = deadline - time.monotonic()
        if left <= 0:
            return False
        if stop.wait(min(DRAIN_POLL_SECONDS, left)):
            return True


class _HardStop(KeyboardInterrupt):
    """A signal that stops the worker at once, even with draining on."""


def _interrupt(signum, frame):
    """SIGTERM, SIGHUP and Ctrl+Break stop the worker as a second Ctrl+C
    does: at once, never through a drain (§ Drain)."""
    raise _HardStop


def _on_console_event(graceful, event):
    """The decision of the Windows console handler, kept apart from ctypes.

    Closing the window, logging off and shutting down send no signal: the
    process is ended when its handlers return, and at the latest about five
    seconds after they are called.  So the stop runs right here, and the
    handler returns only when it is done.  Ctrl+C and Ctrl+Break go on to the
    signal handlers.
    """
    if event not in _CONSOLE_CLOSE_EVENTS:
        return False
    graceful.run(wait=CONSOLE_CLOSE_WAIT_SECONDS)
    return True


class _ConsoleCloseHandler:
    """``SetConsoleCtrlHandler`` through ctypes: Windows only, no package."""

    def __init__(self, graceful):
        import ctypes
        from ctypes import wintypes

        self._kernel32 = ctypes.WinDLL('kernel32', use_last_error=True)
        prototype = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.DWORD)
        # Held here: a callback collected while registered would crash the
        # process the next time Windows calls it.
        self._callback = prototype(
            lambda event: _on_console_event(graceful, event))
        if not self._kernel32.SetConsoleCtrlHandler(self._callback, True):
            raise OSError(ctypes.get_last_error(),
                          'SetConsoleCtrlHandler failed')

    def remove(self):
        self._kernel32.SetConsoleCtrlHandler(self._callback, False)


@contextmanager
def _stop_signals(graceful):
    """Route every way of stopping the worker to ``graceful``.

    Ctrl+C raises KeyboardInterrupt in the main thread already (the first
    one drains, § Drain); SIGTERM, SIGHUP (the terminal went away) and
    Ctrl+Break are made to raise ``_HardStop``, a KeyboardInterrupt that
    never drains.
    A signal that was not left at its default -- ignored under ``nohup``,
    say -- is left as it was.  On Windows a console handler covers the
    window being closed.  Everything is put back on the way out.
    """
    restore = []
    if threading.current_thread() is threading.main_thread():
        for name in ('SIGTERM', 'SIGHUP', 'SIGBREAK'):
            number = getattr(signal, name, None)
            if number is None:
                continue
            try:
                if signal.getsignal(number) is signal.SIG_DFL:
                    restore.append((number, signal.signal(number, _interrupt)))
            except (OSError, RuntimeError, ValueError):
                pass
    console = None
    if os.name == 'nt':
        try:
            console = _ConsoleCloseHandler(graceful)
        except Exception as exc:
            _say(f'note: closing this window will not hand tasks back ({exc})')
    try:
        yield
    finally:
        if console is not None:
            console.remove()
        for number, previous in reversed(restore):
            try:
                signal.signal(number, previous)
            except (OSError, RuntimeError, ValueError):
                pass


def _supervise(threads, graceful, poll=0.5, drain=None, helpers=()):
    """Start the job threads and wait for them to end, or for a stop.

    True when the worker was stopped: its leases are handed back by then
    and the caller exits.  The wait polls instead of sitting in ``join``,
    which on Windows holds Ctrl+C back until the thread ends -- and a job
    thread does not end by itself.  When every job ends on its own, what
    they still hold (a search an engine abandoned) is handed back too.

    With ``drain`` (§ Drain) the first Ctrl+C begins it instead of stopping:
    the wait goes on until every job, and every one of ``helpers`` (the
    solver), has ended -- then the worker stops, with nothing left to hand
    back but what a failed submit kept -- or until the drain's timeout, when
    it stops as at once.  A second Ctrl+C, or any ``_HardStop`` signal, stops
    at once.  ``helpers`` start with the jobs and are waited for only while
    draining: outside a drain the worker ends when its jobs do, as before.
    """
    outcome = None              # 'ended', 'drained' or 'stop'
    started = False
    while outcome is None:
        try:
            if not started:
                for thread in (*helpers, *threads):
                    thread.start()
                started = True
            while True:
                if graceful.requested.is_set():
                    outcome = 'stop'
                    break
                draining = drain is not None and drain.is_set()
                watched = (*threads, *helpers) if draining else threads
                working = sum(thread.is_alive() for thread in watched)
                if not working:
                    outcome = 'drained' if draining else 'ended'
                    break
                if draining:
                    if drain.expired():
                        _say('Timeout expired, returning remaining tasks '
                             'back to server')
                        outcome = 'stop'
                        break
                    drain.report(working)
                graceful.requested.wait(poll)
        except KeyboardInterrupt as interrupt:
            try:
                if (not isinstance(interrupt, _HardStop) and started
                        and drain is not None
                        and drain.begin(sum(
                            thread.is_alive()
                            for thread in (*threads, *helpers)))):
                    continue
                if drain is not None and drain.is_set():
                    _say('Second interrupt: stopping now')
            except KeyboardInterrupt:
                pass        # yet another one while answering this one
            outcome = 'stop'
    if outcome == 'ended':
        if graceful.held.snapshot():
            graceful.run()
        return False
    if outcome == 'drained':
        _say('All jobs have finished working; exiting')
    try:
        graceful.run()
    except KeyboardInterrupt:
        pass            # a second Ctrl+C: stop waiting for the first one
    return True


def _exit_now(code, exit_process=os._exit):
    """Leave without waiting for a job thread inside a network call or a
    retry pause: a stop is complete once its leases are handed back."""
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.flush()
        except (AttributeError, OSError, ValueError):
            pass
    exit_process(code)


# ``go nodes N mate MATE_STOP_MOVES``: the search ends at the first completed
# iteration whose best line is a mate, for either side.  250 moves is beyond any
# mate a search can report, so in practice it means "stop at any mate": past
# the mate there is nothing left to learn, and before this build every closure
# went on to burn the rest of its budget (a median of ~2,400 nodes to the mate
# against 128M spent, audit of 11-Nov-2026, section 2.7).
MATE_STOP_MOVES = 250

# After the quick look, more nodes for Black's replies that look lost (Max,
# 29-Dec-2026): so many nodes when the look before it gave White at least so
# many centipawns, or a mate without all its moves.  On 226 searches of that day
# this closed 1.25 replies more a search, for 3.8M nodes a search.
SECOND_LOOKS = ((100_000, 400), (1_000_000, 500))

# The longest a block of quick looks may take (Max and jean_heibig,
# 29-Dec-2026): 256 positions of 10,000 nodes are 2 to 5 seconds on one modern
# thread.  A slow machine sends what it has by then, and an engine that does
# not even answer ``stop`` this much later is ended: the search that is over
# must not wait for them.
LOOK_BLOCK_SECONDS = 30
LOOK_BLOCK_GRACE = 10


def improve_search(task):
    """The extra ``analyse`` arguments of a leased task.

    An "improve distance" task (``improve: true``, server of 5-Dec-2026)
    wants a SHORTER mate than the one already known: stopping at the first
    mate it sees would hand back the same distance every time, so it searches
    its whole budget.  Every other task keeps the first-mate stop."""
    return {'mate': 0} if task.get('improve') is True else {}

# One ``info`` line of a MultiPV search.  The group between the score and the
# PV holds whatever the engine put there: ``lowerbound``/``upperbound``,
# ``nodes``, ``wdl``...
_INFO_PV = re.compile(
    r'info depth (\d+) seldepth \d+ multipv (\d+) score (cp|mate) (-?\d+)'
    r'(.*?) pv (.+)')
_INFO_BOUND = re.compile(r'\b(?:lower|upper)bound\b')
_INFO_NODES = re.compile(r' nodes (\d+)')
_INFO_HASHFULL = re.compile(r' hashfull \d+')

# The trail of a search: the eval and the best move it had at 8M nodes and at
# every doubling below its budget, sent with the result (``trail``).  It says
# how much a longer search changes (Max, 28-Dec-2026).
TRAIL_FIRST_NODES = 8_000_000


def last_complete_iteration(snapshots):
    """The exact lines of the last usable group in ``snapshots``.

    The engine prints its MultiPV lines in groups that each start again at
    ``multipv 1``.  In a group, the lines already re-searched at the new depth
    D come first; the lines below them are not stale guesses but the exact
    scores of the previous iteration, printed at depth D-1 until their turn
    comes (Torom, 12-Nov-2026).  What is not exact is a line marked
    ``lowerbound``/``upperbound``: the fail-high or fail-low of the line being
    searched when the group was printed.

    So the result is the last WHOLE group with no bound line in it, whatever
    the depths of its lines (Torom, 14-Nov-2026).  A search cut by the node
    limit keeps its deeper lines (a 128M task stored its depth-34 lines
    while depth 35 was half done).  Until 14-Nov the rule kept the last
    group only down to its first bound line, and a node limit that hit
    while line 2 was failing high or low left a single line: about one
    multi-line search in five came back short, on every engine.  The group
    before the bound is one consistent ranking with all its lines, so it is
    the better buy even though its line 1 may be one ply shallower.

    Two exceptions keep the old prefix of the last group.  A mate in line 1
    is never thrown away for a mate-blind group before it (the mate stop
    ends the search right there).  And when no group is free of bounds,
    the prefix is still better than nothing.  A group shorter than the
    longest one printed (fewer lines than asked, before the engine filled
    them) only counts when no full-length clean group exists.  [] when no
    group qualifies.

    The lines kept are always a prefix 1..k of one ranking: the search of
    line i covers every move not in lines 1..i-1, so the worst line kept
    still bounds every move left out (the server's showcase bound).  Line 1
    is always at the deepest depth of its group, which is the depth the
    server records for the position.
    """
    ordered = [group for group in snapshots
               if [entry['_multipv'] for entry in group]
               == list(range(1, len(group) + 1))]

    prefix = []
    for group in reversed(ordered):
        for entry in group:
            if entry['_bound']:
                break
            prefix.append(entry)
        if prefix:
            break
    if prefix and prefix[0]['mate'] is not None:
        return _public_lines(prefix)

    clean = [group for group in ordered
             if not any(entry['_bound'] for entry in group)]
    if clean:
        full = max(len(group) for group in ordered)
        whole = [group for group in clean if len(group) == full]
        return _public_lines((whole or clean)[-1])
    return _public_lines(prefix)


def _public_lines(group):
    return [{key: value for key, value in entry.items()
             if not key.startswith('_')} for entry in group]


def engine_identity_problem(output):
    """Why the ``uci`` answer in ``output`` is not an engine for AtomicDB.

    None when it is.  AtomicDB stores atomic-chess analysis, and a chess or
    multi-variant engine answers the same protocol with confident numbers
    about another game -- so the worker refuses to start on one rather than
    fill the tree with them.  The name must say Atomic, and an engine with a
    ``UCI_Variant`` option (Fairy-Stockfish and friends) must default to
    atomic, because this worker never sets it.
    """
    name = ''
    variant_default = None
    for line in output.splitlines():
        line = line.strip()
        if line.startswith('id name '):
            name = line[len('id name '):].strip()
        elif line.startswith('option name UCI_Variant '):
            found = re.search(r'\bdefault (\S+)', line)
            variant_default = found.group(1) if found else ''
    if not name:
        return 'it did not answer "uci" with an "id name"'
    if 'atomic' not in name.lower():
        return f'it calls itself "{name}", not an Atomic-Stockfish build'
    if variant_default is not None and variant_default.lower() != 'atomic':
        return (f'"{name}" plays "{variant_default or "?"}" by default and '
                'this worker does not choose a variant')
    return None


def check_engine_identity(path, timeout=60):
    """``uci`` once, then quit: None if ``path`` is an engine for AtomicDB,
    otherwise the reason it is not (see ``engine_identity_problem``)."""
    try:
        process = subprocess.Popen(
            [path], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, text=True,
            **_engine_process_options())
    except OSError as exc:
        return f'it cannot be started: {exc}'
    try:
        output, _ = process.communicate('uci\nquit\n', timeout=timeout)
    except subprocess.TimeoutExpired:
        process.kill()
        try:
            process.communicate(timeout=10)
        except Exception:
            pass
        return f'it did not answer "uci" within {timeout:g}s'
    except (OSError, ValueError) as exc:
        return f'it stopped answering: {exc}'
    return engine_identity_problem(output)


def sister_positions(a, b):
    """True for two replies of one position: the same side to move, and boards
    that differ in at most four squares, all of them with pieces of one side,
    as two moves of that side without a capture leave them.  False for the same
    position twice, and for a position two plies further down the same line:
    there the old table saves nothing (29-Dec-2026, 171 steps of sweeps)."""
    def squares(board):
        return ''.join('.' * int(c) if c.isdigit() else c
                       for c in board if c != '/')
    a, b = a.split(), b.split()
    if a[1:2] != b[1:2]:
        return False
    x, y = squares(a[0]), squares(b[0])
    if len(x) != len(y):
        return False
    changed = [p + q for p, q in zip(x, y) if p != q]
    pieces = ''.join(changed).replace('.', '')
    return (0 < len(changed) <= 4
            and (pieces.isupper() or pieces.islower()))


def _engine_alive(engine):
    """False once ``engine``'s process has exited; True while it runs, and
    for an engine without a process to ask (a stand-in)."""
    process = getattr(engine, 'p', None)
    if process is None:
        return True
    try:
        return process.poll() is None
    except Exception:                                # noqa: BLE001
        return False


class Engine:
    """Driver UCI minimo, embebido para que este archivo sea autocontenido."""

    # Defaults for an object built without __init__ (tests do); __init__
    # gives every engine its own lock.
    _io_lock = threading.RLock()
    _stop_requested = False
    _searching = False
    _budget = 0
    _last_fen = None
    trail = ()
    hash_mb = 0

    def __init__(self, path, threads=1, hash_mb=256, syzygy=''):
        # Every write to the engine goes through this lock: the heartbeat
        # thread may send ``stop`` (``stop_search``) while the slot's thread
        # is setting up a search.
        self._io_lock = threading.RLock()
        self._stop_requested = False
        self._searching = False
        self.hash_mb = hash_mb
        self.p = subprocess.Popen([path], stdin=subprocess.PIPE,
                                  stdout=subprocess.PIPE, text=True, bufsize=1,
                                  **_engine_process_options())
        _ENGINE_PROCESSES.add(self.p)
        # The most nodes the last search reported, whatever its lines said.
        self.last_nodes = 0
        self._send('uci')
        self._wait('uciok')
        self._send(f'setoption name Threads value {threads}')
        self._send(f'setoption name Hash value {hash_mb}')
        if syzygy:
            self._send(f'setoption name SyzygyPath value {syzygy}')
        # One scale for every search in the tree, whatever net the engine has
        # (Atomic-Stockfish; an engine without the option ignores the line).
        self._send('setoption name AtomicDB Eval Scale value true')
        self._send('isready')
        # False when the engine closed its output before answering: it died.
        self.ready = self._wait('readyok')

    def _send(self, line):
        with self._io_lock:
            self.p.stdin.write(line + '\n')
            self.p.stdin.flush()

    def _wait(self, token):
        """Read up to a line starting with ``token``: True, or False at EOF."""
        while True:
            line = self.p.stdout.readline()
            if not line:
                return False
            if line.startswith(token):
                return True

    def _died(self, when):
        """The EngineExited for a process whose output ended ``when``."""
        try:
            code = self.p.wait(timeout=5)
        except subprocess.TimeoutExpired:
            code = 'unknown'
        return EngineExited(f'the engine stopped {when} (exit code {code})',
                            code)

    def analyse(self, fen, nodes, multipv, searchmoves=None, progress=None,
                mate=MATE_STOP_MOVES):
        """Devuelve lines=[{'move','eval_cp','mate','pv','raw'}] White-POV.

        A task starts from a cleared engine (``ucinewgame``, then ``isready``
        so the clearing is over before the search starts): a hash table still
        warm from another position changes scores and move order.  The one
        exception is a reply of the same position as the task before
        (``sister_positions``): it keeps the table, which saves about 12% of
        the time and lost no mate in the tests (jean_heibig, 28-Dec-2026).

        The search stops at the first mate (``mate``; 0 or None searches the
        whole budget) and only the exact lines of the last group the engine
        printed are returned (``last_complete_iteration``).  The nodes the
        search really ran are left in ``self.last_nodes``.

        searchmoves restringe la raiz a las jugadas vivas (no pegajoso:
        aplica solo a este go, verificado empiricamente).  It goes last on
        the ``go`` line because every word after it is read as a move."""
        self.last_nodes = 0
        self.trail = []
        self._budget = nodes
        if self._last_fen is None or not sister_positions(self._last_fen, fen):
            self._send('ucinewgame')
        self._last_fen = fen
        self._send(f'setoption name MultiPV value {multipv}')
        self._send('isready')
        if not self._wait('readyok'):
            raise self._died('before a search')
        self._send(f'position fen {fen}')
        go = f'go nodes {nodes}'
        if mate:
            go += f' mate {int(mate)}'
        if searchmoves:
            go += ' searchmoves ' + ' '.join(searchmoves)
        return self._go(go, fen.split()[1] == 'w', progress)

    def _go(self, go, stm_white, progress=None):
        with self._io_lock:
            if self._stop_requested:
                # The task's lease went while the search was being set up.
                return []
            self._send(go)
            self._searching = True
        try:
            return self._read_search(stm_white, progress)
        finally:
            with self._io_lock:
                self._searching = False

    def legal_moves(self, fen):
        """The legal moves of ``fen``, as the engine lists them."""
        self._send(f'position fen {fen}')
        self._send('go perft 1')
        moves = []
        while True:
            line = self.p.stdout.readline()
            if not line:
                raise self._died('while listing moves')
            m = re.match(r'([a-h][1-8][a-h][1-8][qrbnk]?): \d+\s*$', line)
            if m:
                moves.append(m.group(1))
            elif line.startswith('Nodes searched'):
                return moves

    def look(self, fen, nodes, skip=(), moves=None):
        """A quick look at the replies the search did not list: ``nodes``
        each, after a search of ``fen``.  Returns ``(looked, lines)``, one
        line for each reply that is a mate and whose moves run to the end of
        the game, so that the server can check it.  The table stays warm: a
        line that does not check is worth nothing, so nothing depends on it.
        Black's replies that look lost get more nodes (``SECOND_LOOKS``).

        What ``analyse`` left (``last_nodes``, ``trail``) stays as it is.
        ``look_evals`` keeps ``[move, 'cp' or 'mate', value]`` of every reply
        looked at with ``nodes``, from White's side: for measurements, never
        a result."""
        kept = self.last_nodes, self.trail, self._budget
        looked, found = 0, []
        self.look_evals = []
        try:
            self._budget = 0            # no trail of a look
            self._send('setoption name MultiPV value 1')
            for move in moves or self.legal_moves(fen):
                if move in skip:
                    continue
                white = fen.split()[1] == 'w'
                line, whole = None, False
                for budget, least in ((nodes, None), *SECOND_LOOKS):
                    if least is not None and (
                            whole or white or line is None
                            or line['eval_cp'] < least):
                        break
                    self._send(f'position fen {fen} moves {move}')
                    lines = self._go(
                        f'go nodes {budget} mate {MATE_STOP_MOVES}', not white)
                    if self._stop_requested:
                        break
                    line = lines[0] if lines else None
                    if line is not None and least is None:
                        self.look_evals.append(
                            [move, 'mate', line['mate']] if line['mate']
                            else [move, 'cp', line['eval_cp']])
                    # Moves to the mate of the side that wins, counted from
                    # ``fen``; the last ply is the winner's.
                    whole = bool(line and line['mate']) and (
                        1 + len(line['pv']) == 2 * abs(line['mate'])
                        + ((line['mate'] > 0) == white))
                if self._stop_requested:
                    break
                looked += 1
                if not whole:
                    continue
                pv = [move] + line['pv']
                mate = (len(pv) + 1) // 2
                sign = 1 if line['mate'] > 0 else -1
                found.append({'move': move, 'pv': pv, 'mate': sign * mate,
                              'eval_cp': sign * (10_000 - mate),
                              'raw': '', 'look': True})
        finally:
            self.last_nodes, self.trail, self._budget = kept
        return looked, found

    def look_block(self, fens, nodes, seconds=LOOK_BLOCK_SECONDS):
        """A quick look at each of ``fens``, positions that nobody searched:
        ``nodes`` each.  Returns one entry a position, in the same order: the
        eval in centipawns from White's side, the moves of a mate that run to
        the end of the game (a string), or None for one it did not reach.
        What ``analyse`` left stays as it is."""
        kept = self.last_nodes, self.trail, self._budget
        seen, late = [], threading.Event()

        def out_of_time(end):
            late.set()
            with self._io_lock:
                if self._searching:
                    try:
                        end()
                    except (OSError, ValueError):
                        pass            # it is gone already

        timers = [threading.Timer(after, out_of_time, (end,))
                  for after, end in (
                      (seconds, lambda: self._send('stop')),
                      (seconds + LOOK_BLOCK_GRACE, lambda: self.p.kill()))]
        for timer in timers:
            timer.daemon = True
            timer.start()
        try:
            self._budget = 0            # no trail of a look
            self._send('setoption name MultiPV value 1')
            for fen in fens:
                if self._stop_requested or late.is_set():
                    break
                white = fen.split()[1] == 'w'
                self._send(f'position fen {fen}')
                lines = self._go(f'go nodes {nodes} mate {MATE_STOP_MOVES}',
                                 white)
                if self._stop_requested or late.is_set():
                    break
                line = lines[0] if lines else None
                if line is None:
                    seen.append(None)
                elif line['mate'] and (
                        len(line['pv']) == 2 * abs(line['mate'])
                        - ((line['mate'] > 0) == white)):
                    seen.append(' '.join(line['pv']))
                else:
                    seen.append(line['eval_cp'])
        finally:
            for timer in timers:
                timer.cancel()
            self.last_nodes, self.trail, self._budget = kept
        return seen + [None] * (len(fens) - len(seen))

    def _raw(self, line):
        """The engine's line as the site keeps it: behind how full the hash
        table is stands its size (Eclipsia, 30-Dec-2026)."""
        if not self.hash_mb:
            return line
        return _INFO_HASHFULL.sub(rf'\g<0> hash {self.hash_mb}MB', line, count=1)

    def _read_search(self, stm_white, progress):
        """Read one ``go`` up to its ``bestmove`` (see ``analyse``)."""
        snapshots = []
        started = time.monotonic()
        best, point = None, TRAIL_FIRST_NODES
        while True:
            line = self.p.stdout.readline()
            if not line:
                # Output ended without ``bestmove``: the process died (a
                # crash, a kill, Ctrl+C on the shared console).  What came
                # before is a truncated search, never a result to submit.
                raise self._died('in the middle of a search')
            if line.startswith('bestmove'):
                break
            found_nodes = _INFO_NODES.search(line)
            if found_nodes:
                searched = int(found_nodes.group(1))
                self.last_nodes = max(self.last_nodes, searched)
                # ``best`` is the last exact line 1 printed before this point.
                while searched >= point and point < self._budget:
                    if best is not None:
                        self.trail.append([point // 1_000_000, *best])
                    point *= 2
                if progress:
                    progress(searched, max(time.monotonic() - started, 1e-6))
            m = _INFO_PV.match(line)
            if m:
                depth, idx = int(m.group(1)), int(m.group(2))
                kind, val = m.group(3), int(m.group(4))
                pv = m.group(6).split()
                entry = {'move': pv[0], 'pv': pv,
                         'eval_cp': None, 'mate': None,
                         'raw': self._raw(line.strip()),
                         '_depth': depth, '_multipv': idx,
                         '_bound': bool(_INFO_BOUND.search(m.group(5)))}
                if kind == 'cp':
                    # scores TB fuera de escala de mate: clamp para priorizar
                    # (banda >=9000) sin fingir distancia de mate
                    val = max(-9_500, min(9_500, val))
                    entry['eval_cp'] = val if stm_white else -val
                else:
                    entry['mate'] = val if stm_white else -val
                    entry['eval_cp'] = (10_000 - abs(val)) * (
                        1 if entry['mate'] > 0 else -1)
                if idx == 1 and not entry['_bound']:
                    best = (('cp', entry['eval_cp'])
                            if entry['mate'] is None
                            else ('mate', entry['mate'])) + (pv[0],)
                # A group starts again at multipv 1 (or at any index that
                # does not follow the line before it).
                if not snapshots or idx <= snapshots[-1][-1]['_multipv']:
                    snapshots.append([])
                snapshots[-1].append(entry)
        return last_complete_iteration(snapshots)

    def reset_stop(self):
        """Forget a ``stop_search`` meant for an earlier task.  The slot
        calls it before it starts the next task, so a stop that lands after
        that can only be for the new one."""
        with self._io_lock:
            self._stop_requested = False

    def stop_search(self):
        """End the current task's search from another thread (the
        heartbeat's).  A running ``go`` gets ``stop`` and ``analyse`` returns
        what it has; a search not started yet is never started (``analyse``
        returns no lines).  Safe against the slot's own writes: both go
        through ``_io_lock``."""
        with self._io_lock:
            self._stop_requested = True
            if self._searching:
                try:
                    self._send('stop')
                except (OSError, ValueError):
                    # The engine is gone (a stop ended it): the search
                    # reads the end of its output and says so itself.
                    pass

    def close(self):
        """Quit the engine and close its pipes; never raises.

        A stop may have ended the process already (``_stop_engines``): a
        ``quit`` written into its dead pipe is skipped, and both pipes are
        closed here rather than by the garbage collector (``_close_pipe``).
        """
        try:
            if self.p.poll() is None:
                self._send('quit')
            self.p.wait(timeout=5)
        except Exception:
            try:
                self.p.kill()
            except OSError:
                pass
        finally:
            _close_pipe(self.p.stdin)
            _close_pipe(self.p.stdout)
            _ENGINE_PROCESSES.discard(self.p)


# ---------------------------------------------------------------------------
# Tablebases for every worker, not just the closures
# ---------------------------------------------------------------------------
#
# Analysis that cannot see a tablebase re-searches endgames that were solved
# decades ago, and it does it on every visit.  The 3-4-5 atomic set is 1.3 GB,
# which is worth asking a contributor to store once and never worth asking
# them to fetch by hand -- so the worker fetches it itself, verifies it, and
# gets out of the way if the mirror is down.
#
# Three rules shape everything below:
#
#   * an explicit --syzygy is never touched.  Our own T2 box points at a full
#     six-man set; auto-fetching over that would be a downgrade.
#   * the fetch is idempotent and resumable, because it runs on EVERY start,
#     including the restart after a self-update.  A worker that re-downloads
#     1.3 GB whenever it updates is a worker nobody keeps running.
#   * a dead mirror never stops the fleet.  Failure means starting without
#     tablebases and saying so, not exiting.
SYZYGY_SET = 'atomic-syzygy-345'
SYZYGY_BASE_PATH = '/atomicdb/engines/syzygy-345/'
SYZYGY_DIR_NAME = 'syzygy-345'
SYZYGY_FETCH_ATTEMPTS = 3
SYZYGY_MANIFEST_TIMEOUT_SECONDS = 60
SYZYGY_FILE_CONNECT_TIMEOUT_SECONDS = 15
SYZYGY_FILE_READ_TIMEOUT_SECONDS = 600
# Anti-bomb ceilings on a remote description of what to write to disk.
SYZYGY_MAX_FILES = 4096
SYZYGY_MAX_FILE_BYTES = 512 * 1024 * 1024
_SYZYGY_HASH_CHUNK = 1 << 20


class SyzygyManifestError(Exception):
    """A manifest that is malformed, oversized, or not the set we asked for."""


def parse_syzygy_manifest(payload):
    """Validate the published vocabulary and return the file list.

    The format is fixed by the distribution point:

        {"set": "atomic-syzygy-345",
         "files": [{"name": ..., "bytes": ..., "sha256": ...}, ...]}

    Everything here is a remote instruction to write files on a contributor's
    disk, so it is checked rather than trusted -- most of all ``name``, which
    becomes a path.  A manifest that says ``../../.ssh/authorized_keys`` is
    the reason this function exists.
    """
    if not isinstance(payload, dict):
        raise SyzygyManifestError('manifest is not an object')
    if payload.get('set') != SYZYGY_SET:
        raise SyzygyManifestError(
            f'manifest declares set {payload.get("set")!r}, not {SYZYGY_SET!r}')
    files = payload.get('files')
    if not isinstance(files, list) or not files:
        raise SyzygyManifestError('manifest has no files')
    if len(files) > SYZYGY_MAX_FILES:
        raise SyzygyManifestError('manifest exceeds the file-count limit')

    seen = set()
    entries = []
    for index, raw in enumerate(files):
        if not isinstance(raw, dict):
            raise SyzygyManifestError(f'file {index} is not an object')
        name = raw.get('name')
        if not isinstance(name, str) or not name:
            raise SyzygyManifestError(f'file {index} has no name')
        # A name is a leaf, always. No directories, no traversal, no drives.
        if (name in ('.', '..') or '/' in name or '\\' in name
                or name.startswith('.') or ':' in name
                or Path(name).name != name):
            raise SyzygyManifestError(f'unsafe file name {name!r}')
        if name in seen:
            raise SyzygyManifestError(f'duplicate file name {name!r}')
        seen.add(name)
        size = raw.get('bytes')
        if not isinstance(size, int) or isinstance(size, bool) or size < 0:
            raise SyzygyManifestError(f'{name}: bad byte count')
        if size > SYZYGY_MAX_FILE_BYTES:
            raise SyzygyManifestError(f'{name}: exceeds the per-file limit')
        digest = raw.get('sha256')
        if (not isinstance(digest, str) or len(digest) != 64
                or any(c not in '0123456789abcdefABCDEF' for c in digest)):
            raise SyzygyManifestError(f'{name}: bad sha256')
        entries.append({'name': name, 'bytes': size,
                        'sha256': digest.lower()})
    return entries


def _sha256_of_file(path):
    digest = hashlib.sha256()
    with open(path, 'rb') as stream:
        for block in iter(lambda: stream.read(_SYZYGY_HASH_CHUNK), b''):
            digest.update(block)
    return digest.hexdigest()


def syzygy_file_state(directory, entry):
    """``ok`` / ``missing`` / ``wrong-size`` / ``wrong-hash``.

    Size is checked before the hash on purpose: it is a stat instead of a read,
    and it catches the overwhelmingly common failure (a truncated download)
    without paying to hash a gigabyte to find out.
    """
    path = Path(directory) / entry['name']
    try:
        actual = path.stat().st_size
    except OSError:
        return 'missing'
    if actual != entry['bytes']:
        return 'wrong-size'
    if _sha256_of_file(path) != entry['sha256']:
        return 'wrong-hash'
    return 'ok'


def syzygy_dir(script_path=None):
    """Beside the SCRIPT, never the working directory.

    A worker is started from wherever the contributor happens to be, and a
    1.3 GB set that lands in a different place each time is a set downloaded
    many times.
    """
    base = Path(script_path or __file__).resolve().parent
    return base / SYZYGY_DIR_NAME


def _download_syzygy_file(server, entry, directory, get):
    """One file, staged and verified before it is allowed to exist."""
    url = server.rstrip('/') + SYZYGY_BASE_PATH + entry['name']
    response = get(url, stream=True,
                   timeout=(SYZYGY_FILE_CONNECT_TIMEOUT_SECONDS,
                            SYZYGY_FILE_READ_TIMEOUT_SECONDS))
    close = getattr(response, 'close', None)
    try:
        response.raise_for_status()
        _stream_syzygy_file(response, entry, directory)
    finally:
        # 292 files is 292 held connections if this is forgotten.
        if close is not None:
            close()


def _stream_syzygy_file(response, entry, directory):
    directory = Path(directory)
    directory.mkdir(parents=True, exist_ok=True)
    fd, temp_name = tempfile.mkstemp(prefix=entry['name'] + '.', suffix='.part',
                                     dir=str(directory))
    temp = Path(temp_name)
    try:
        digest = hashlib.sha256()
        written = 0
        with os.fdopen(fd, 'wb') as stream:
            for block in response.iter_content(chunk_size=_SYZYGY_HASH_CHUNK):
                if not block:
                    continue
                written += len(block)
                if written > entry['bytes']:
                    raise SyzygyManifestError(
                        f"{entry['name']}: server sent more than the manifest "
                        'declared')
                digest.update(block)
                stream.write(block)
            stream.flush()
            os.fsync(stream.fileno())
        if written != entry['bytes']:
            raise SyzygyManifestError(
                f"{entry['name']}: got {written} bytes, expected "
                f"{entry['bytes']}")
        if digest.hexdigest() != entry['sha256']:
            raise SyzygyManifestError(f"{entry['name']}: sha256 mismatch")
        # Only now does it get its real name: a half-written tablebase must
        # never be mistaken for a good one by the next start.
        os.replace(temp, directory / entry['name'])
    finally:
        try:
            temp.unlink()
        except FileNotFoundError:
            pass


def fetch_syzygy_set(server, directory=None, attempts=SYZYGY_FETCH_ATTEMPTS,
                     log=print, get=None):
    """Bring the set on disk up to the manifest. Returns the dir, or None.

    Idempotent and resumable: every pass re-checks what is on disk and fetches
    only what is missing or wrong, so a cold start, a restart after a
    self-update, and a resumed half-download all take the same path. Never
    raises -- a mirror having a bad day is not a reason to stop analysing.
    """
    get = get or _http_session().get
    directory = Path(directory) if directory is not None else syzygy_dir()

    for attempt in range(1, max(1, attempts) + 1):
        try:
            response = get(
                server.rstrip('/') + SYZYGY_BASE_PATH + 'manifest.json',
                timeout=(HTTP_CONNECT_TIMEOUT_SECONDS,
                         SYZYGY_MANIFEST_TIMEOUT_SECONDS))
            response.raise_for_status()
            entries = parse_syzygy_manifest(response.json())
        except Exception as error:
            log(f'syzygy: manifest unavailable ({error}); intento '
                f'{attempt}/{attempts}', flush=True)
            continue

        pending = [e for e in entries
                   if syzygy_file_state(directory, e) != 'ok']
        if not pending:
            log(f'syzygy: {len(entries)} files verified in {directory}',
                flush=True)
            return directory

        missing_bytes = sum(e['bytes'] for e in pending)
        log(f'syzygy: {len(pending)}/{len(entries)} files missing '
            f'({missing_bytes / (1 << 20):.0f} MB); downloading to {directory}',
            flush=True)
        failed = 0
        for entry in pending:
            try:
                _download_syzygy_file(server, entry, directory, get)
            except Exception as error:
                failed += 1
                log(f"syzygy: {entry['name']} failed ({error})", flush=True)
        if not failed:
            log(f'syzygy: full set in {directory}', flush=True)
            return directory
        log(f'syzygy: {failed} files still missing after attempt '
            f'{attempt}/{attempts}', flush=True)

    log('syzygy: could not complete the set; the worker starts WITHOUT '
        'tablebases (analysis stays correct, only slower in endgames)',
        flush=True)
    return None


def split_syzygy_dirs(value, pathsep=None):
    """The directories of a --syzygy value, in order.

    The guide says ';', and that is what Windows users type.  The engine
    wants its platform's separator: ':' on Linux and macOS, where a ';' list
    reached it as one directory that does not exist.  So both are accepted;
    ':' is only a separator where the platform uses it, because on Windows
    it is part of every drive letter.
    """
    pathsep = os.pathsep if pathsep is None else pathsep
    parts = value.split(';')
    if pathsep != ';':
        parts = [piece for part in parts for piece in part.split(pathsep)]
    return [part for part in (p.strip() for p in parts) if part]


def resolve_syzygy(args, server, log=print, script_path=None, get=None):
    """The SyzygyPath the engines should use, or '' for none.

    An explicit --syzygy wins outright and is returned untouched, including
    its multi-directory ';' form -- the contributor who typed it knows more
    about their disk than this function does.
    """
    if args.syzygy:
        return args.syzygy
    if getattr(args, 'no_fetch_syzygy', False):
        log('syzygy: download disabled (--no-fetch-syzygy)', flush=True)
        return ''
    fetched = fetch_syzygy_set(server, syzygy_dir(script_path), log=log,
                               get=get)
    return str(fetched) if fetched else ''


def _engine_platform_key():
    """Key of this machine's prebuilt engine in the manifest."""
    import platform

    key = f'{platform.system().lower()}-{platform.machine().lower()}'
    return {'windows-amd64': 'windows-x86_64',
            'linux-amd64': 'linux-x86_64'}.get(key, key)


def _engine_entry(entry, what):
    """A manifest file entry, checked before any of it reaches the disk.

    ``file`` becomes a path, so it must be a bare name in the target
    directory; ``sha256`` is what the download is held to.
    """
    if not isinstance(entry, dict):
        raise EngineUpdateError(f'{what}: manifest entry is not an object')
    name = entry.get('file')
    if (not isinstance(name, str) or not name or name.startswith('.')
            or '/' in name or '\\' in name or ':' in name
            or Path(name).name != name):
        raise EngineUpdateError(f'{what}: unsafe file name {name!r}')
    digest = entry.get('sha256')
    if (not isinstance(digest, str) or len(digest) != 64
            or any(c not in '0123456789abcdefABCDEF' for c in digest)):
        raise EngineUpdateError(f'{what}: bad sha256 in the manifest')
    return dict(entry, sha256=digest.lower())


def _manifest_engine(man, key):
    """(binary entry, net entry or None) for platform ``key``."""
    binaries = man.get('binaries') if isinstance(man, dict) else None
    if not isinstance(binaries, dict):
        raise EngineUpdateError('the manifest lists no binaries')
    if key not in binaries:
        raise EngineUpdateError(f'no prebuilt engine for {key}')
    binary = _engine_entry(binaries[key], key)
    net = None
    if binary.get('needs_net') and 'net' in man:
        net = _engine_entry(man['net'], 'net')
    return binary, net


def _manifest_bench(man, binary):
    """The NNUE bench signature the manifest gives this binary, or None.

    ``"bench": {"nnue": 438711}`` (a bare integer is read the same way), in
    the platform entry or else at the top level.  Absent means no bench
    gate at all; present but unreadable is refused rather than ignored,
    since the publisher meant the binary to be checked.
    """
    raw = binary.get('bench', man.get('bench'))
    if isinstance(raw, dict):
        if 'nnue' not in raw:
            return None
        raw = raw['nnue']
    if raw is None:
        return None
    if isinstance(raw, bool) or not isinstance(raw, int) or raw <= 0:
        raise EngineUpdateError(
            f'unreadable bench signature in the manifest: {raw!r}')
    return raw


def _engine_local_name(entry):
    """Where a downloaded binary lives in ``Engines``: its published name
    plus the first 12 hex digits of its sha256.

    A local path then always holds the same bytes.  A release that reuses a
    file name gets its own file, so no binary is ever replaced under a
    process that runs it -- which POSIX allows silently, and which would let
    a restart of that process run new bytes under the old signature -- and
    the swap does not depend on how releases are named.
    """
    name, digest = entry['file'], entry['sha256'][:12]
    if name.lower().endswith('.exe'):
        return f'{name[:-4]}-{digest}{name[-4:]}'
    return f'{name}-{digest}'


def _download_verified(server, entry, dest):
    """Put one manifest file at ``dest``, sha256-verified BEFORE it gets that
    name; a local copy that already matches is reused.

    The bytes are streamed to a sibling ``.part`` file and renamed into place
    only once they match, so a half-written binary never carries a real name
    and a file in use is never written over in place.  Returns True when
    something was downloaded.  Raises EngineUpdateError on a mismatch; HTTP
    and disk errors propagate.
    """
    entry = _engine_entry(entry, str(dest))
    dest = Path(dest)
    # Partial downloads of this same file that an interrupted run left behind
    # (Ctrl+C, a crash, a restart mid-download).  An hour without a write
    # keeps clear of a download another worker sharing the folder has under
    # way.  Swept before the reuse check: the usual case is a file that was
    # completed later and is only ever reused from then on.
    for stale in dest.parent.glob(dest.name + '.*.part'):
        try:
            if time.time() - stale.stat().st_mtime > 3600:
                stale.unlink()
        except OSError:
            pass
    if dest.is_file() and _file_sha256(dest) == entry['sha256']:
        return False
    print(f"downloading {entry['file']} ({entry.get('size_mb', '?')} MB)...",
          flush=True)
    response = _http_session().get(
        server.rstrip('/') + '/atomicdb/engines/' + entry['file'],
        stream=True,
        timeout=(HTTP_CONNECT_TIMEOUT_SECONDS,
                 ENGINE_DOWNLOAD_READ_TIMEOUT_SECONDS))
    try:
        response.raise_for_status()
        fd, temp_name = tempfile.mkstemp(prefix=dest.name + '.',
                                         suffix='.part', dir=str(dest.parent))
        temp = Path(temp_name)
        try:
            digest = hashlib.sha256()
            with os.fdopen(fd, 'wb') as stream:
                for block in response.iter_content(chunk_size=1 << 20):
                    if block:
                        digest.update(block)
                        stream.write(block)
                stream.flush()
                os.fsync(stream.fileno())
            if digest.hexdigest() != entry['sha256']:
                raise EngineUpdateError(
                    f"download of {entry['file']} failed the sha256 check")
            if os.name != 'nt':
                os.chmod(temp, 0o755)
            for attempt in range(5):
                try:
                    os.replace(temp, dest)
                    break
                except OSError:
                    # Another worker sharing this folder may have put the
                    # same file there -- and started it -- in the meantime.
                    if (dest.is_file()
                            and _file_sha256(dest) == entry['sha256']):
                        return False
                    # An antivirus still scanning the fresh file holds it
                    # for a moment.
                    if attempt == 4:
                        raise
                    time.sleep(0.5 * (attempt + 1))
        finally:
            try:
                temp.unlink()
            except FileNotFoundError:
                pass
    finally:
        response.close()
    return True


def _fetch_verified(server, entry, dest):
    """Descarga un archivo del manifest con sha256 verificado; reutiliza la
    copia local si ya coincide.  True si lo ha descargado."""
    try:
        return _download_verified(server, entry, dest)
    except EngineUpdateError as exc:
        sys.exit(str(exc))


def provision_engine(server):
    """Descarga el motor de referencia (y su red NNUE si el binario no la
    lleva embebida), todo sha256-verificado."""
    return _provision_engine(server)['path']


def _provision_engine(server):
    """``provision_engine`` plus the net entry the engine loads (None when
    the binary embeds its net), so the provenance can name it exactly.

    A binary that was just downloaded has to play here, and search as its
    build did, before it gets any work: the same probe as an update.  One
    that does not is deleted, so that the next start tries again."""
    key = _engine_platform_key()
    man = _http_session().get(
        server + ENGINE_MANIFEST_PATH,
        timeout=(HTTP_CONNECT_TIMEOUT_SECONDS, 60)).json()
    if key not in man['binaries']:
        sys.exit(f'no prebuilt engine for {key}: pass --engine with your own '
                 f'build (prebuilts: {", ".join(sorted(man["binaries"]))})')
    try:
        b = _engine_entry(man['binaries'][key], key)
    except EngineUpdateError as exc:
        sys.exit(str(exc))
    Path('Engines').mkdir(exist_ok=True)
    dest = Path('Engines') / _engine_local_name(b)
    fresh = _fetch_verified(server, b, dest)
    net = None
    if b.get('needs_net') and 'net' in man:
        # la red va al cwd del worker: el default EvalFile del motor la
        # resuelve desde ahi
        net = man['net']
        _fetch_verified(server, net, net['file'])
    if fresh:
        print('checking the engine on this computer...', flush=True)
        try:
            _probe_engine(str(dest), bench=_manifest_bench(man, b))
        except EngineUpdateError as exc:
            try:
                dest.unlink()
            except OSError:
                pass
            sys.exit(f'the engine does not work on this computer: {exc}\n'
                     f'Please tell us: {server}/atomicdb/docs/contributing/')
    print(f'engine ready: {dest}', flush=True)
    # str en el contrato: quien llama lo pasa a subprocess y telemetria tal
    # cual llevaba anos recibiendolo; pathlib es de puertas adentro.
    return {'path': str(dest), 'net': net}


def _file_sha256(path):
    """sha256 de un fichero, o '' si no se puede leer.

    Telemetria de PROCEDENCIA, opcional por diseno: el servidor la acepta si
    llega y no la echa de menos si no.  Una eval no puede envenenar la verdad
    del arbol (solo los cierres exactos lo hacen), pero un build roto puede
    redirigir el selector durante meses; con el sha del binario y el de la red
    ese sesgo es atribuible a algo concreto.
    """
    try:
        digest = hashlib.sha256()
        with open(path, 'rb') as handle:
            for chunk in iter(lambda: handle.read(1024 * 1024), b''):
                digest.update(chunk)
        return digest.hexdigest()
    except OSError:
        return ''


def _net_sha256(engine_path):
    """sha256 de la red NNUE que el motor va a cargar, si es un fichero suelto.

    Se busca en el cwd del worker (que es donde ``provision_engine`` la deja)
    y junto al binario.  Una red embebida en el binario ya queda cubierta por
    el sha del propio ejecutable.
    """
    candidates = sorted(Path('.').glob('*.nnue'))
    directory = Path(engine_path).resolve().parent
    candidates += sorted(directory.glob('*.nnue'))
    for candidate in candidates:
        digest = _file_sha256(candidate)
        if digest:
            return digest
    return ''


# ---------------------------------------------------------------------------
# Engine hot swap
# ---------------------------------------------------------------------------
#
# A volunteer should not have to stop a worker to get a newly published
# engine.  A background thread re-reads the manifest, installs a changed
# binary NEXT TO the one in use (the old files stay: they are the fallback),
# runs it once to prove it plays on this machine, and only then offers it.
# Each job switches its own engine process between tasks and the solver
# between proofs; the offer carries path and provenance together, so every
# result is signed with the sha of the binary that produced it.


_BENCH_NODES = re.compile(r'Nodes searched\s*:\s*(\d+)')


def _probe_engine(path, timeout=ENGINE_PROBE_TIMEOUT_SECONDS,
                  nodes=ENGINE_PROBE_NODES, bench=None):
    """Run a candidate engine once, beside the working ones, and check that
    it plays: ``uci``, ``isready`` and a short search from the start position
    must all answer within ``timeout`` seconds.

    The sha256 proves the file is the published one, not that it runs HERE:
    a CPU without the instructions it was built for, or a net it cannot find
    -- which this engine reports with ``info string ERROR`` and ``bestmove
    (none)`` while staying alive.  One thread and a small hash, so the live
    searches do not notice.  With ``bench`` (the manifest's signature) the
    default ``bench`` must also report exactly that many nodes: well under a
    second, and it proves the binary searches as its build did.  Returns the
    engine's ``id name``; raises EngineUpdateError otherwise.
    """
    try:
        process = subprocess.Popen(
            [path], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT, text=True, bufsize=1,
            **_engine_process_options())
    except OSError as exc:
        raise EngineUpdateError(f'cannot start {path}: {exc}') from exc
    lines = queue.Queue()

    def pump():
        try:
            for line in process.stdout:
                lines.put(line)
        except (OSError, ValueError):
            pass
        lines.put(None)

    reader = threading.Thread(target=pump, name='atomicdb-engine-probe',
                              daemon=True)
    reader.start()
    deadline = time.monotonic() + timeout
    seen = []

    def send(command):
        process.stdin.write(command + '\n')
        process.stdin.flush()

    def expect(token):
        """The next line whose first word is ``token`` (or that matches it,
        for a compiled pattern)."""
        label = getattr(token, 'pattern', token)
        while True:
            remaining = deadline - time.monotonic()
            try:
                if remaining <= 0:
                    raise queue.Empty
                line = lines.get(timeout=remaining)
            except queue.Empty:
                raise EngineUpdateError(
                    f'no {label!r} within {timeout:g}s') from None
            if line is None:
                raise EngineUpdateError(
                    f'it exited before {label!r}: '
                    + (' | '.join(seen[-3:]) or 'no output'))
            line = line.strip()
            if not line:
                continue
            seen.append(line[:200])
            if line.startswith('info string ERROR'):
                raise EngineUpdateError(line[:300])
            if (token.match(line) if hasattr(token, 'match')
                    else line.split()[0] == token):
                return line

    try:
        send('uci')
        expect('uciok')
        name = next((line[len('id name '):] for line in seen
                     if line.startswith('id name ')), Path(path).name)
        send('setoption name Threads value 1')
        send('setoption name Hash value 16')
        send('isready')
        expect('readyok')
        send('position startpos')
        send(f'go nodes {int(nodes)}')
        best = expect('bestmove').split()
        if len(best) < 2 or best[1] in ('(none)', '0000'):
            raise EngineUpdateError(
                'no move from the start position: ' + ' | '.join(seen[-3:]))
        if bench is not None:
            send('bench')
            found = int(_BENCH_NODES.match(expect(_BENCH_NODES)).group(1))
            if found != bench:
                raise EngineUpdateError(
                    f'bench signature {found} does not match the manifest '
                    f'({bench})')
    except (OSError, ValueError) as exc:
        raise EngineUpdateError(f'it stopped answering: {exc}') from exc
    finally:
        # quit, then end of input for a binary that only stops at EOF.
        for step in (lambda: send('quit'), process.stdin.close):
            try:
                step()
            except (OSError, ValueError):
                pass
        try:
            process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            process.kill()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                pass
        reader.join(timeout=5)
        if not reader.is_alive():
            try:
                process.stdout.close()
            except (OSError, ValueError):
                pass
    return name


class EngineUpdater:
    """The engine every job should run, kept in step with the manifest.

    ``run`` (one daemon thread) re-reads the manifest every ``interval``
    seconds.  Only the binary decides: a net ships with the binary that
    loads it by name, so a manifest whose binary sha256 is the one in use
    needs nothing.  A different binary is downloaded beside the old files
    exactly as provisioning does, with its net when it needs one, and run
    once by ``probe``; only then does it become the next generation.  Any
    failure leaves the generation alone -- the running engine stays -- and
    that binary is tried again at the next check, then ever less often
    (ENGINE_UPDATE_MAX_BACKOFF_SECONDS); a newly published one is tried at
    once.

    The jobs and the solver read ``current()`` between tasks.  A generation
    is (number, path, provenance), assigned at once and never edited, so a
    reader cannot pair one binary with another binary's sha.  A job whose
    newly offered engine keeps failing in real searches calls ``reject``:
    the engine that ran before it comes back as the next generation.
    """

    def __init__(self, server, path, provenance,
                 interval=ENGINE_UPDATE_INTERVAL_SECONDS, probe=None,
                 directory='Engines', log=print):
        self.server = server
        self.interval = interval
        self.directory = Path(directory)
        self._probe = probe or _probe_engine
        self._log = log
        self._lock = threading.Lock()
        self._current = (0, str(path), dict(provenance))
        # binary sha256 -> (consecutive failures, monotonic time of next try)
        self._failures = {}
        # generation -> (path, provenance) of the engine it replaced
        self._before = {}
        # shas taken back after failing in use; offered again never, until
        # the manifest names some other binary
        self._rejected = set()

    def current(self):
        """(generation, engine path, provenance) the jobs should run."""
        with self._lock:
            return self._current

    def check_once(self):
        """One manifest check.  True when a new engine was offered."""
        generation, path, provenance = self.current()
        try:
            response = _http_session().get(
                self.server + ENGINE_MANIFEST_PATH,
                timeout=(HTTP_CONNECT_TIMEOUT_SECONDS, 60))
            response.raise_for_status()
            manifest = response.json()
            binary, net = _manifest_engine(manifest, _engine_platform_key())
            bench = _manifest_bench(manifest, binary)
        except Exception as exc:
            self._log(f'engine update check skipped: {exc}', flush=True)
            return False
        if binary['sha256'] == provenance.get('engine_sha'):
            return False
        if binary['sha256'] in self._rejected:
            return False
        failures, next_try = self._failures.get(binary['sha256'], (0, 0.0))
        if time.monotonic() < next_try:
            return False
        try:
            new_path = self._install(binary, net, path)
            engine_sha = _file_sha256(new_path)
            if engine_sha != binary['sha256']:
                raise EngineUpdateError(f'{new_path} changed after its check')
            name = self._probe(new_path, bench=bench)
        except Exception as exc:
            failures += 1
            delay = (0 if failures == 1 else
                     min(self.interval * 4 ** min(failures - 1, 8),
                         ENGINE_UPDATE_MAX_BACKOFF_SECONDS))
            self._failures[binary['sha256']] = (failures,
                                                time.monotonic() + delay)
            self._log(f"engine update to {binary['file']} failed: {exc}; "
                      f'still running {path}, next try in about '
                      f'{max(delay, self.interval) / 60:.0f} min', flush=True)
            return False
        self._failures.pop(binary['sha256'], None)
        new_provenance = {
            'engine_sha': engine_sha,
            'net_sha': net['sha256'] if net else _net_sha256(new_path)}
        with self._lock:
            # Numbered from what is current NOW: a job may have taken an
            # engine back while this one was downloading.
            number, before_path, before_provenance = self._current
            self._before[number + 1] = (before_path, before_provenance)
            self._current = (number + 1, new_path, new_provenance)
        checked = f', bench {bench}' if bench is not None else ''
        self._log(f'engine update: {before_path} -> {new_path} ({name}'
                  f'{checked}); every job switches to it when its current '
                  'task ends', flush=True)
        return True

    def reject(self, generation, reason):
        """Take back a newly offered engine that keeps failing in use.

        The engine that ran before it becomes the next generation -- every
        job and the solver return to it between tasks -- and its sha is not
        offered again until the manifest names another binary.  True when
        this call took it back; False when ``generation`` is no longer
        current (another job did it, or a newer one arrived) or there is
        nothing to go back to (the engine the worker started with, or one
        that is itself a taken-back return).
        """
        with self._lock:
            number, path, provenance = self._current
            if number != generation or number not in self._before:
                return False
            back_path, back_provenance = self._before.pop(number)
            self._rejected.add(provenance.get('engine_sha', ''))
            self._current = (number + 1, back_path, back_provenance)
        self._log(f'engine update: {path} taken back after {reason}; every '
                  f'job returns to {back_path}, and this binary is not '
                  'offered again until another one is published', flush=True)
        return True

    def _install(self, binary, net, running):
        self.directory.mkdir(exist_ok=True)
        dest = self.directory / _engine_local_name(binary)
        if dest.resolve() == Path(running).resolve():
            # Only if the running file no longer matches its own name.
            raise EngineUpdateError(
                f'{dest} is the running engine; it is not overwritten in use')
        _download_verified(self.server, binary, dest)
        if net is not None:
            net_dest = Path(net['file'])
            if (net_dest.is_file()
                    and _file_sha256(net_dest) != net['sha256']):
                raise EngineUpdateError(
                    f'{net_dest} exists with other content and an engine in '
                    'use may load it; the new net loads at the next start')
            _download_verified(self.server, net, net_dest)
        return str(dest)

    def run(self, stop):
        """Check until ``stop`` is set.  Never raises."""
        while not stop.wait(self.interval * (
                1 + ENGINE_UPDATE_JITTER * (2 * random.random() - 1))):
            try:
                self.check_once()
            except Exception as exc:  # the thread must survive anything
                self._log(f'engine update check failed: {exc}', flush=True)


def _switch_engine(slot, eng, old_path, new_path, threads, a):
    """Move one job to ``new_path`` between tasks: (engine, switched).

    The old process is closed first, so two hash tables of one job never
    coexist; when the new binary does not come up, the old one -- still on
    disk -- is started again and the job carries on as before.
    """
    try:
        eng.close()
    except Exception:
        pass
    try:
        new = Engine(new_path, threads=threads, hash_mb=a.hash,
                     syzygy=a.syzygy)
        if not new.ready:
            new.close()
            raise EngineUpdateError('it did not answer isready')
    except Exception as exc:
        print(f'[{slot}] engine switch to {new_path} failed: {exc}; back on '
              f'{old_path}', flush=True)
        # A moment of memory pressure or an antivirus scan must not end the
        # job; a binary that stays unstartable still ends it, loudly, as a
        # failed restart after an engine crash always has.
        for attempt in range(3):
            try:
                return Engine(old_path, threads=threads, hash_mb=a.hash,
                              syzygy=a.syzygy), False
            except Exception:
                if attempt == 2:
                    raise
                time.sleep(5 * (attempt + 1))
    print(f'[{slot}] engine switched to {new_path}', flush=True)
    return new, True


class SolverEngineFailure(Exception):
    """El motor no BUSCO: no hay resultado que enviar, ni siquiera UNKNOWN.

    UNKNOWN es un veredicto -- "busque hasta agotar el presupuesto y no pude
    cerrar" -- y no un cajon de sastre para "este binario no sabe resolver".
    Confundirlos es lo que quemo 64 tareas el 21-ago: el build publicado en
    ``/atomicdb/engines`` no traia el comando ``solve``, contesto ``Unknown
    command`` en 0,6 s, y el cliente convirtio ese fallo del motor en un
    resultado que el servidor acepto de buena fe y marco COMPLETED.

    La regla que impone esta excepcion: una tarea solo se consume cuando el
    solver ha buscado de verdad.  Un fallo de motor suelta el arriendo en
    silencio y deja que caduque, porque una tarea caducada se reintenta y una
    tarea enviada como UNKNOWN esta cerrada para siempre.
    """


class Solver:
    """Drives the engine's `solve` command over a fresh process each time.

    A solve job is minutes long and allocates its own proof table, so it does
    NOT share the analysis engine's process: a solver that runs out of memory
    or wedges must not take the analysis worker down with it.
    """

    def __init__(self, path, hash_mb=256, build_sha=''):
        self.path = path
        self.hash_mb = hash_mb
        # sha256 del binario que firma CADA resultado enviado.  El servidor ya
        # tenia el campo -- ``api_solve_submit`` lee ``solver_build`` y lo
        # sanea con ``_sha_field`` -- pero el cliente nunca lo rellenaba, asi
        # que las 4602 filas historicas dicen ''.  Sin esa firma la pregunta
        # "que build produjo este resultado" no se contesta desde la base de
        # datos, y por eso el fallo de hoy fue invisible ahi dentro.
        self.build_sha = build_sha or ''

    @staticmethod
    def _first_signal(process):
        """La primera linea util de la salida, para que el error DIGA algo.

        El banner del motor es siempre la primera linea y nunca es la noticia;
        lo interesante viene detras (``Unknown command: 'solve ...'``).
        """
        for stream in (process.stdout, process.stderr):
            for line in (stream or '').splitlines():
                line = line.strip()
                if line and not line.startswith('Atomic-Stockfish '):
                    return line[:300]
        return '(no output)'

    def _assert_searched(self, process, reported, engine_error, outcome, nodes):
        """Levanta si lo que volvio NO es una busqueda. No devuelve nada."""
        if process.returncode != 0:
            raise SolverEngineFailure(
                f'the engine exited with code {process.returncode}: '
                f'{self._first_signal(process)}')
        if engine_error:
            # `solve error: invalid FEN (...)`: el motor entendio el comando y
            # se nego.  Es un fallo con nombre, no un veredicto.
            raise SolverEngineFailure(
                f'the engine refused the task: {engine_error[:300]}')
        if not reported:
            # El caso del 21-ago.  Un build sin el comando no imprime una sola
            # linea `solve outcome`, asi que el parser se queda con su tupla
            # inicial y devuelve un UNKNOWN que nadie ha calculado.
            raise SolverEngineFailure(
                'the engine printed no `solve outcome` line, so this build '
                f'has no solver: {self._first_signal(process)}')
        if outcome == 'UNKNOWN' and nodes <= 0:
            # Para poder decir "no cerre" hay que haber buscado.  Cero nodos
            # es un solver que no llego a arrancar.
            raise SolverEngineFailure(
                'the engine returned UNKNOWN without searching a single node')

    def solve(self, fen, goal, budget_nodes, movetime_ms=0):
        """Return (outcome, pn, dn, nodes, elapsed, certificate, telemetry).

        ``telemetry`` carries the fortress indicators the solver reports.  It
        is advisory scheduling information: the server stores it and never
        lets it near a verdict.

        Raises ``SolverEngineFailure`` when the engine did not search at all.
        Devolver un UNKNOWN inventado seria mas comodo aqui y carisimo tres
        capas mas arriba, donde ya no se distingue de un veredicto real.
        """
        command = (f'solve {fen} goal {goal} nodes {int(budget_nodes)} '
                   f'hash {int(self.hash_mb)}')
        if movetime_ms:
            command += f' movetime {int(movetime_ms)}'
        started = time.time()
        # stderr se CAPTURA (antes iba a DEVNULL): cuando el motor falla, su
        # queja suele ser lo unico que explica por que, y tirarla obliga a
        # diagnosticar a ciegas.  Se lee aparte, nunca se parsea como salida.
        # Popen rather than subprocess.run so that a stop can reach the
        # process (Â§ _stop_engines): a proof runs for minutes.
        running = subprocess.Popen(
            [self.path], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, text=True, **_engine_process_options())
        _ENGINE_PROCESSES.add(running)
        try:
            stdout, stderr = running.communicate(command + '\nquit\n')
        except BaseException:
            # As subprocess.run does: nothing is left running behind.
            running.kill()
            running.wait()
            raise
        finally:
            _ENGINE_PROCESSES.discard(running)
        process = subprocess.CompletedProcess(
            running.args, running.returncode, stdout, stderr)
        elapsed = time.time() - started

        outcome, pn, dn, nodes = 'UNKNOWN', None, None, 0
        telemetry = {}
        certificate = []
        in_certificate = False
        reported = False
        engine_error = ''
        for line in process.stdout.splitlines():
            if in_certificate:
                certificate.append(line)
                continue
            if line.startswith('# atomicdb-proof/'):
                in_certificate = True
                certificate.append(line)
                continue
            if not line.startswith('solve '):
                continue
            parts = line.split()
            if len(parts) < 3:
                continue
            name, value = parts[1], parts[2]
            if name == 'outcome':
                outcome = value
                reported = True
            elif name == 'error:':
                engine_error = line
            elif name == 'pn':
                pn = None if value == 'INF' else int(value)
            elif name == 'dn':
                dn = None if value == 'INF' else int(value)
            elif name == 'nodes':
                nodes = int(value)
            elif name.startswith('fortress_'):
                try:
                    telemetry[name] = float(value)
                except ValueError:
                    pass
        text = '\n'.join(certificate) + '\n' if certificate else ''
        self._assert_searched(process, reported, engine_error, outcome, nodes)
        return outcome, pn, dn, nodes, elapsed, text, telemetry


class SolveLeaseState:
    """La asignacion SOLVE viva, para que el latido sepa por quien latir.

    Deliberadamente SIN la guarda de progreso de ``CurrentTaskState``: el
    buscador de pruebas no publica contadores intermedios, asi que exigirle
    senales de avance seria condenarlo al silencio, y el silencio es
    exactamente lo que caduca el arriendo.  Aqui la evidencia de vida es que
    el hilo sigue dentro de su tarea.
    """

    def __init__(self, held=None, machine=''):
        self._lock = threading.Lock()
        self._task_id = None
        self._lease_token = ''
        # With ``held`` (Â§ HeldLeases) the lease is also on the list a stop
        # hands back: from ``start`` until the server answers its submit
        # (``settled``), not until ``clear``.  An engine failure ends the
        # heartbeat, but the lease is still this worker's until it expires.
        self._held = held
        self._machine = machine

    def start(self, task_id, lease_token=''):
        with self._lock:
            self._task_id = task_id
            self._lease_token = lease_token or ''
        if self._held is not None:
            self._held.hold('solve', self._machine,
                            [{'id': task_id, 'lease_token': lease_token}])

    def settled(self, task_id):
        """The server answered this task's submit: nothing to hand back."""
        if self._held is not None:
            self._held.drop('solve', self._machine, task_id)

    def clear(self):
        with self._lock:
            self._task_id = None
            self._lease_token = ''

    def snapshot(self):
        with self._lock:
            if self._task_id is None:
                return None
            return {'id': self._task_id, 'lease_token': self._lease_token}


def _solve_heartbeat_loop(server, auth, current_task, stop):
    """Mantiene vivo el arriendo mientras la prueba corre.

    Una tarea del estrato fortaleza retiene el hilo mucho mas que los
    ``SOLVE_LEASE_MINUTES`` del servidor.  Sin este latido el arriendo caduca
    a mitad de la busqueda, otro worker se lleva la misma tarea y el resultado
    que llega despues se rechaza por ficha caducada: trabajo tirado a la
    basura por no decir "sigo aqui".
    """
    while not stop.wait(HEARTBEAT_INTERVAL_SECONDS):
        current = current_task.snapshot()
        if current is None:
            continue
        try:
            _http_session().post(
                server + '/atomicdb/api/solve/heartbeat',
                data=dict(auth, task_id=current['id'],
                          lease_token=current['lease_token']),
                timeout=(SUBMIT_CONNECT_TIMEOUT_SECONDS, 30)) \
                    .raise_for_status()
        except requests.RequestException as exc:
            print(f'solve heartbeat skipped: {exc}', flush=True)


class SolveAcquireAmbiguous(Exception):
    """El acquire fallo sin saber si el servidor llego a asignar la tarea."""


def _solve_once(server, auth, solver, lease_session, current_task=None):
    """Acquire, solve and submit ONE proof task. Returns True if it did work."""
    try:
        response = _http_session().post(
            server + '/atomicdb/api/solve/acquire',
            data=dict(auth, lease_session=lease_session),
            timeout=(HTTP_CONNECT_TIMEOUT_SECONDS, 60))
        response.raise_for_status()
        tasks = response.json().get('tasks') or []
    except (requests.RequestException, ValueError) as exc:
        print(f'solve lease error: {exc}', flush=True)
        # La peticion pudo commitear antes de romperse: quien la repita tiene
        # que hacerlo con la MISMA sesion o el replay del servidor no la
        # reconoce y la asignacion se queda huerfana.
        raise SolveAcquireAmbiguous(str(exc)) from exc
    if not tasks:
        return False

    task = tasks[0]
    if current_task is not None:
        current_task.start(task['id'], task.get('lease_token', ''))
    try:
        try:
            outcome, pn, dn, nodes, elapsed, certificate, telemetry = \
                solver.solve(task['fen'], task.get('goal', 'WHITE_WIN'),
                             task['budget_nodes'])
        except SolverEngineFailure as exc:
            # NO se envia NADA.  El arriendo se suelta al salir (el ``finally``
            # para el latido) y el servidor devuelve la tarea a PENDING cuando
            # caduque, a los ``SOLVE_LEASE_MINUTES``.  Perder una tarea por
            # caducidad cuesta veinte minutos de espera; enviarla como UNKNOWN
            # la cierra en COMPLETED para siempre.  Esa asimetria es toda la
            # razon de ser de esta rama.
            print(f"solve task {task['id']} ENGINE FAILURE, nothing submitted "
                  f'(the task returns to the queue when its lease expires): '
                  f'{exc}', flush=True)
            raise
        payload = {**auth, 'task_id': task['id'], 'outcome': outcome,
                   'nodes': nodes, 'elapsed': f'{elapsed:.2f}',
                   'lease_token': task.get('lease_token', ''), **telemetry}
        if solver.build_sha:
            # Procedencia, igual que ``provenance`` en las rutas de analisis:
            # cada resultado queda firmado por el binario que lo produjo.
            payload['solver_build'] = solver.build_sha
        if pn is not None:
            payload['pn'] = pn
        if dn is not None:
            payload['dn'] = dn
        files = None
        if certificate:
            files = {'certificate': ('certificate.gz',
                                     gzip.compress(certificate.encode('utf-8')),
                                     'application/gzip')}
        try:
            submitted = _http_session().post(
                server + '/atomicdb/api/solve/submit',
                data=payload, files=files,
                timeout=(SUBMIT_CONNECT_TIMEOUT_SECONDS,
                         SUBMIT_READ_TIMEOUT_SECONDS))
            if current_task is not None and submitted.status_code < 500:
                # Stored, refused or a duplicate: the server has decided on
                # this lease, and a stop has nothing to hand back.
                current_task.settled(task['id'])
            summary = submitted.json().get('summary', submitted.text[:200])
        except (requests.RequestException, ValueError) as exc:
            summary = f'submit error: {exc}'
    finally:
        if current_task is not None:
            current_task.clear()
    print(f"solve task {task['id']} {outcome} ({nodes}n, {elapsed:.1f}s) "
          f'-> {summary}', flush=True)
    return True


def _solve_loop(server, auth, solver, stop_event, engines=None, held=None,
                drain=None):
    """Proof thread. The solver is single-threaded, so it runs BESIDE the
    analysis engine instead of in front of it: one core proves while the
    engine's threads keep the analysis queue (and visitor requests) moving.
    A fortress-stratum attempt can hold this thread for many minutes; that
    must never freeze the analysis loop again.

    With ``engines`` (an EngineUpdater) the solver takes a newly published
    engine between proofs.  This thread is the only one that touches
    ``solver.path`` and ``solver.build_sha``, and only between tasks, so a
    proof is always signed by the binary that ran it.

    With ``held`` (a HeldLeases) the proof it holds is handed back when the
    worker stops.  With ``drain`` (§ Drain) the thread ends between proofs
    once a drain has begun: a proof under way finishes first."""
    current_task = SolveLeaseState(held, auth.get('machine', ''))
    threading.Thread(
        target=_solve_heartbeat_loop,
        args=(server, auth, current_task, stop_event),
        name='atomicdb-solve-heartbeat', daemon=True).start()

    # Nonce de una peticion LOGICA de arriendo, con la misma regla que el
    # hilo de analisis: se conserva mientras el resultado sea ambiguo (la
    # asignacion pudo commitear y perderse la respuesta) y se renueva solo
    # cuando el servidor ya ha contestado algo que cierra la peticion.
    lease_session = secrets.token_urlsafe(24)
    engine_failures = 0
    generation = 0
    proven = None      # (path, sha) of the last binary that really solved
    while not stop_event.is_set():
        if drain is not None and drain.is_set():
            drain.finished('solve')
            return
        if engines is not None:
            offered, path, provenance = engines.current()
            if offered != generation:
                generation = offered
                solver.path = path
                solver.build_sha = provenance.get('engine_sha', '')
                engine_failures = 0
                print(f'solve: engine switched to {path}', flush=True)
        did = False
        try:
            did = _solve_once(server, auth, solver, lease_session,
                              current_task)
            lease_session = secrets.token_urlsafe(24)
            engine_failures = 0
            if did:
                proven = (solver.path, solver.build_sha)
        except SolveAcquireAmbiguous:
            pass                       # misma sesion en el reintento
        except SolverEngineFailure:
            # Ya se ha impreso arriba con el detalle que dio el motor.  Se
            # reintenta un par de veces por si el fallo era transitorio y
            # luego se APAGA el modo SOLVE: un binario que no sabe resolver
            # no cambia de opinion, y seguir pidiendo tareas para soltarlas
            # solo pasea la cola por arriendos de veinte minutos.  El analisis
            # sigue intacto; este hilo es el unico que se retira.
            lease_session = secrets.token_urlsafe(24)
            engine_failures += 1
            if engine_failures >= SOLVER_ENGINE_FAILURE_LIMIT:
                if engines is None:
                    print(f'solve DISABLED after {engine_failures} '
                          f'consecutive engine failures: {solver.path} cannot '
                          'solve. No solve task was consumed; analysis keeps '
                          'running. Check that this build answers the `solve` '
                          'command.', flush=True)
                    return
                # A newly published binary without the solver must not stop
                # the proofs the previous one -- still on disk -- was doing.
                # Path and signature go back together; the next engine
                # published is tried again.
                if (proven is not None
                        and proven != (solver.path, solver.build_sha)):
                    print(f'solve: {solver.path} cannot solve; proofs go '
                          f'back to {proven[0]} until another engine is '
                          'published', flush=True)
                    solver.path, solver.build_sha = proven
                    engine_failures = 0
                    continue
                # Same reasoning as above, but a newly published engine may
                # well solve: wait for one instead of retiring for good.
                print(f'solve PAUSED after {engine_failures} consecutive '
                      f'engine failures: {solver.path} cannot solve. No solve '
                      'task was consumed; analysis keeps running. Proofs '
                      'resume when a new engine is published.', flush=True)
                while not _idle_wait(stop_event, drain, 60):
                    if engines.current()[0] != generation:
                        break
                continue
        except Exception as exc:  # the thread must survive anything
            print(f'solve loop error: {exc}', flush=True)
            lease_session = secrets.token_urlsafe(24)
        if not did:
            _idle_wait(stop_event, drain, 60)


def probe_tb(tb, fen):
    """Return ``(wdl, dtz)``; ``dtz`` is None when the tables cannot give it.

    DTZ is what turns a tablebase win into a statement about the fifty-move
    counter, so the server can record for which entry clocks the closure
    holds.  It is strictly additive: a server that does not know the field
    ignores it, and a probe that cannot produce it still reports its WDL.
    """
    if tb is None:
        return None, None
    parts = fen.split()
    if parts[2] != '-' or parts[3] != '-':
        return None, None
    if sum(ch.isalpha() for ch in parts[0]) > 6:
        return None, None
    try:
        import chess.variant
        board = chess.variant.AtomicBoard(fen)
        wdl = tb.probe_wdl(board)
    except Exception:
        return None, None
    dtz = None
    try:
        dtz = tb.probe_dtz(board)
    except Exception:
        dtz = None
    return wdl, dtz


# ---------------------------------------------------------------------------
# What the console says
# ---------------------------------------------------------------------------
#
# One line when a search starts (which position, how deep, for whom) and one
# when it ends (how long, how fast, what it found, what the server did with
# it).  The server's raw reply and its timings are for debugging and only
# print with --verbose (cz_eclipsia, 9-Nov-2026: "nobody knows what the dict
# means, and you can't see which position is being analysed").
#
# Everything here is plain ASCII: a console on Windows, or a log file a
# launcher redirects the output to, may not be able to encode anything else,
# and a print that raises would end the job that called it.

# How often the one-line session status prints, at most.  It rides on the
# analysis heartbeat, which wakes once a minute.
STATUS_INTERVAL_SECONDS = 5 * 60
ATOMIC_START_BOARD = 'rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w'
_ASCII_SUBSTITUTES = {
    '\u2026': '...', '\u2265': '>=', '\u2264': '<=', '\u00b7': '-',
    '\u2013': '-', '\u2014': '-', '\u2212': '-', '\u00a0': ' ',
}
# What a definitive rejection of a submit means, in words.
_SUBMIT_REJECTIONS = {
    'not-leased': 'not accepted: the task is no longer leased '
                  '(it expired, or was cancelled)',
    'not-your-lease': 'not accepted: the task was handed to another worker',
    'stale-lease': 'not accepted: this lease expired and the task was '
                   'handed out again',
    'engine-not-accepted': 'not accepted: the server does not take results '
                           'from this engine build',
    'bad credentials': 'not accepted: wrong username or password',
}
_TB_RESULTS = {2: 'win', 1: 'win, but drawn by the 50-move rule',
               0: 'draw', -1: 'loss, but drawn by the 50-move rule',
               -2: 'loss'}


def ascii_text(text):
    """``text`` with nothing a console could fail to encode."""
    text = str(text)
    for char, substitute in _ASCII_SUBSTITUTES.items():
        text = text.replace(char, substitute)
    return text.encode('ascii', 'replace').decode('ascii')


def human_count(n, decimals=None):
    """128000000 -> '128M', 2190000 -> '2.19M'; ``decimals`` fixes them."""
    n = float(n or 0)
    for size, unit in ((1e12, 'T'), (1e9, 'G'), (1e6, 'M'), (1e3, 'k')):
        if abs(n) >= size:
            value = n / size
            break
    else:
        value, unit = n, ''
    if decimals is None:
        if value == int(value):
            return f'{int(value)}{unit}'
        decimals = 2 if abs(value) < 10 else 1 if abs(value) < 100 else 0
    return f'{value:.{decimals}f}{unit}'


# --max-budget: the suffixes a node count may carry.  B and G are the same
# thousand million (human_count prints G, people write B).
_NODE_SUFFIXES = {'': 1, 'K': 10 ** 3, 'M': 10 ** 6, 'B': 10 ** 9,
                  'G': 10 ** 9, 'T': 10 ** 12}
_NODE_COUNT = re.compile(r'(\d+(?:\.\d+)?)([KMBGT]?)')
# No task is smaller than a million nodes.  Most of the queue is 128M or more
# (the server's SERVER_PICKED_MIN_NODES and its request ladder), so a cap
# below that gets a startup note that the worker may often be idle.
MAX_BUDGET_MIN_NODES = 1_000_000
MAX_BUDGET_COMMON_NODES = 128_000_000


def parse_node_count(text):
    """'128M' -> 128000000, '2B' -> 2000000000, '1.5B', '512000000'.

    The argparse ``type`` of --max-budget.  Case-insensitive, with ``_`` or
    ``,`` allowed between digits; anything else, or less than
    ``MAX_BUDGET_MIN_NODES``, is refused with a message that says why.
    """
    cleaned = str(text).strip().upper().replace('_', '').replace(',', '')
    match = _NODE_COUNT.fullmatch(cleaned)
    if not match:
        raise argparse.ArgumentTypeError(
            f'{text!r} is not a node count (examples: 128M, 512M, 2B, '
            '500000000)')
    number, suffix = match.groups()
    if suffix == '' and '.' in number:
        raise argparse.ArgumentTypeError(
            f'{text!r}: a plain node count is a whole number')
    whole, _, fraction = number.partition('.')
    scale = _NODE_SUFFIXES[suffix]
    nodes = int(whole) * scale
    if fraction:
        nodes += int(fraction) * scale // 10 ** len(fraction)
    if nodes < MAX_BUDGET_MIN_NODES:
        raise argparse.ArgumentTypeError(
            f'{text!r} is below {human_count(MAX_BUDGET_MIN_NODES)} nodes; '
            'no task is that small')
    return nodes


def max_budget_note(nodes):
    """The startup line that says what --max-budget does on this machine."""
    note = (f'max budget: only tasks of up to {human_count(nodes)} nodes; '
            'larger ones are left for other workers')
    if nodes < MAX_BUDGET_COMMON_NODES:
        note += (f' (most tasks are {human_count(MAX_BUDGET_COMMON_NODES)} '
                 'or more, so this worker may often wait with nothing to do)')
    return note


def human_duration(seconds):
    """58.5 -> '58.5s', 3725 -> '1h02m', 90061 -> '1d01h'."""
    seconds = max(0.0, float(seconds))
    if seconds < 60:
        return f'{seconds:.1f}s'
    minutes = int(seconds // 60)
    if minutes < 60:
        return f'{minutes}m{int(seconds % 60):02d}s'
    hours = minutes // 60
    if hours < 24:
        return f'{hours}h{minutes % 60:02d}m'
    return f'{hours // 24}d{hours % 24:02d}h'


def short_fen(fen):
    """The board and the side to move: what tells a position apart."""
    return ' '.join(str(fen).split()[:2])


def pasteable_fen(fen):
    """Board, side to move, castling and en passant: what the website's
    position box takes when it is pasted there (it does not need the move
    counters, which never tell two positions apart)."""
    return ' '.join(str(fen).split()[:4])


def task_position(task):
    """The FEN of the position, always, and never shortened.

    It is printed with its castling and en passant fields so it can be
    copied and pasted into the website.  The server's ``line`` of moves is
    not printed: it often arrives abbreviated or not at all, and it cannot
    be pasted into the website.  The start position says so after its FEN.
    """
    fen = 'FEN ' + ascii_text(pasteable_fen(task.get('fen', '')))
    if short_fen(task.get('fen', '')) == ATOMIC_START_BOARD:
        return fen + ' (the start position)'
    return fen


def task_requester(task, username):
    """Who the search is for, or '' when the server does not say."""
    source = task.get('source')
    if not source:
        return ''
    if source != 'USER':
        return 'server work'
    requested_by = str(task.get('requested_by') or '')
    if not requested_by:
        return 'an anonymous request'
    if requested_by.lower() == str(username or '').lower():
        return 'your request'
    return f"{ascii_text(requested_by)}'s request"


def slot_prefix(slot, jobs):
    """'[1] ' when several jobs share the console, nothing with one."""
    return f'[{slot}] ' if jobs > 1 else ''


def format_task_start(task, username, slot=0, jobs=1):
    """The line that says what a search is about to look at."""
    parts = [f'searching {task_position(task)}',
             f"{human_count(task.get('budget_nodes', 0))} nodes"]
    restricted = task.get('searchmoves') or ()
    if restricted:
        parts.append(f'{len(restricted)} root move'
                     + ('' if len(restricted) == 1 else 's'))
    requester = task_requester(task, username)
    if requester:
        parts.append(requester)
    return slot_prefix(slot, jobs) + ' | '.join(parts)


# The engine prints a tablebase score as ``score cp +-(20000 - d)``, d the
# plies to the position where the tables were probed.  Copied from
# atomicdb/score_bands.py (ENGINE_TB_CP, TB_DISTANCE_MAX, ENGINE_TB_MIN_CP):
# this file has to stand alone, so keep the three in step with it.
ENGINE_TB_CP = 20_000
TB_DISTANCE_MAX = 250
ENGINE_TB_MIN_CP = ENGINE_TB_CP - TB_DISTANCE_MAX
# From this eval on provari proves the win often enough in ten seconds: 33 of
# 100 at +25 to +40, more above, 6 of 100 at +15 to +25 (31-Dec-2026, Max).
PROVE_FROM_CP = 2_500
_RAW_SCORE_CP = re.compile(r'\bscore cp (-?\d+)\b')


def engine_cp(line):
    """The engine's own cp score of a line, White's point of view.

    ``eval_cp`` is what is sent, clamped to +-9500 (the server reads the
    distance to the tables from ``raw``).  The console wants what the engine
    said, so a clamped value is put back from the raw line, with the sign
    ``eval_cp`` already gives it.  None for a line without a cp score.
    """
    value = line.get('eval_cp')
    if value is None:
        return None
    match = _RAW_SCORE_CP.search(line.get('raw') or '')
    if match is not None and value != 0:
        said = abs(int(match.group(1)))
        if said > abs(value):
            return said if value > 0 else -said
    return value


def format_eval(line):
    """From White's point of view: '+1.23', '-0.40', '#5' / '#-3', or
    'TB win, 19 plies' / 'TB loss, 19 plies' for a tablebase score (White
    wins or loses, the tables 19 plies down)."""
    if line.get('mate') is not None:
        return f"#{line['mate']}"
    cp = engine_cp(line)
    if cp is None:
        return '?'
    if abs(cp) >= ENGINE_TB_MIN_CP:
        plies = min(TB_DISTANCE_MAX, max(0, ENGINE_TB_CP - abs(cp)))
        return (f"TB {'win' if cp > 0 else 'loss'}, {plies} "
                f"{'ply' if plies == 1 else 'plies'}")
    return f'{cp / 100:+.2f}'


def describe_submit_reply(status, body):
    """What the server did with a result, in words."""
    if not isinstance(body, dict):
        return f'unexpected server answer (HTTP {status})'
    if 200 <= status < 300 and body.get('ok'):
        if body.get('dup'):
            return 'already delivered earlier; nothing more to do'
        summary = body.get('summary')
        if not isinstance(summary, dict):
            return 'sent'
        if summary.get('ingest_error'):
            return ('sent, but the server could not add it to the tree: '
                    + ascii_text(summary['ingest_error']))
        if summary.get('queued'):
            return 'sent, queued for the tree'
        return 'sent, added to the tree'
    error = str(body.get('error') or '')
    if error in _SUBMIT_REJECTIONS:
        detail = body.get('detail')
        return _SUBMIT_REJECTIONS[error] + (
            f' ({ascii_text(detail)})' if detail else '')
    if error.startswith('malformed'):
        return 'rejected as malformed: ' + ascii_text(
            error.partition(':')[2].strip() or error)
    return (f'not accepted (HTTP {status})'
            + (f': {ascii_text(error)}' if error else ''))


def format_task_done(elapsed, nodes, lines, outcome, slot=0, jobs=1):
    """The line that says how a search went and where its result went."""
    parts = [f'done in {human_duration(elapsed)}']
    if nodes:
        parts.append(f'{human_count(nodes, 1)} nodes')
        if elapsed > 0:
            parts.append(f'{human_count(nodes / elapsed, 2)} nodes/s')
    if lines:
        best = lines[0]
        parts.append(f"best move {best.get('move', '?')} "
                     f'({format_eval(best)})')
    parts.append(outcome)
    return slot_prefix(slot, jobs) + ' | '.join(parts)


def format_tb_done(wdl, dtz, outcome, slot=0, jobs=1):
    """The line for a position the tablebases answered without a search."""
    result = _TB_RESULTS.get(wdl, f'wdl {wdl}')
    parts = [f'tablebase: {result} for the side to move'
             + (f' (dtz {dtz})' if dtz is not None else ''), outcome]
    return slot_prefix(slot, jobs) + ' | '.join(parts)


class SessionStats:
    """What this worker did since it started, for the periodic status."""

    def __init__(self, clock=time.monotonic, interval=STATUS_INTERVAL_SECONDS):
        self._clock = clock
        self._lock = threading.Lock()
        self.started = clock()
        self.interval = interval
        self._next_report = self.started + interval
        self.tasks = 0
        self.nodes = 0
        self.seconds = 0.0

    def record(self, nodes, seconds):
        with self._lock:
            self.tasks += 1
            if nodes > 0 and seconds > 0:
                self.nodes += nodes
                self.seconds += seconds

    def status_line(self):
        with self._lock:
            tasks, nodes, seconds = self.tasks, self.nodes, self.seconds
        up = self._clock() - self.started
        parts = [f'status: up {human_duration(up)}',
                 f"{tasks} task{'' if tasks == 1 else 's'} done"]
        if seconds > 0:
            # Per engine: the speed of one search.  With several jobs the
            # machine does that many at once, which is what the website's
            # worker page shows, so the total over the uptime goes next to it.
            parts.append(f'average {human_count(nodes / seconds, 2)} nodes/s '
                         'per engine')
            if up > 0:
                parts.append(f'machine total {human_count(nodes / up, 2)} '
                             'nodes/s')
        return ' | '.join(parts)

    def due(self):
        """True at most once per ``interval``, whichever thread asks."""
        with self._lock:
            now = self._clock()
            if now < self._next_report:
                return False
            self._next_report = now + self.interval
            return True


SESSION = SessionStats()


def _next_tasks(body):
    """The next lease, when the answer to a submit brings it (``next=1``):
    a list, empty when the server has no work; None when it says nothing."""
    tasks = body.get('tasks') if isinstance(body, dict) else None
    if not isinstance(tasks, list) or not all(
            isinstance(task, dict) and 'id' in task for task in tasks):
        return None
    return tasks


class _Sender:
    """Sends the results of a batch while the engine searches the next one.

    Small searches come several at a time (Max, 29-Dec-2026).  One thread per
    slot, one result after the other; ``wait`` returns when the server has
    answered them all, and only then does the slot ask for more work."""

    def __init__(self, name):
        self._name = name
        self._jobs = queue.Queue()
        self._thread = None
        self._starting = threading.Lock()

    def put(self, job):
        # provari's senders are shared: two slots may bring the first job.
        with self._starting:
            if self._thread is None:
                self._thread = threading.Thread(target=self._run, daemon=True,
                                                name=self._name)
                self._thread.start()
        self._jobs.put(job)

    def _run(self):
        while True:
            job = self._jobs.get()
            try:
                job()
            except Exception as exc:                 # noqa: BLE001
                print(f'result not sent: {ascii_text(exc)}', flush=True)
            finally:
                self._jobs.task_done()

    def waiting(self):
        return self._jobs.unfinished_tasks

    def wait(self, stop):
        """Until everything is sent, or the worker stops: a stop hands back
        what the server has not answered."""
        while self.waiting() and not stop.wait(0.005):
            pass


def leaves_a_win(fen, lines):
    """Whether White should win by the best line and the site cannot close the
    position with it: a high eval, a win in the tables, or a mate seen by the
    side that is mated."""
    best = lines[0]
    if best.get('mate') is not None:
        return best['mate'] > 0 and fen.split()[1] == 'b'
    cp = engine_cp(best)
    return cp is not None and cp >= PROVE_FROM_CP


class Prover:
    """provari on this machine, after a search that ends with a win and for
    the wins that come with a task (Max, 30-Dec-2026).

    It gets a few seconds, and what comes out is a complete proof, which the
    server checks like an upload.  One runs at a time, in a thread of its
    own: the jobs hand over their positions and go on searching.  The program
    is downloaded for the first of them, with the same checks as the engine.
    """

    def __init__(self, server, auth, stop, drain, tables='',
                 directory='Engines'):
        self._server = server.rstrip('/')
        self._account = {k: auth.get(k, '') for k in ('username', 'password')}
        self._stop = stop
        self._drain = drain
        self._tables = tables
        self._directory = Path(directory)
        self._files = None
        self._failures = 0
        # One thread for the searches, the other for what they found.
        self._searches = _Sender('atomicdb-provari')
        self._proofs = _Sender('atomicdb-proofs')

    def ask(self, fen, asked, prefix=''):
        """Look for a proof as soon as the ones before it are over."""
        if (self._failures < PROVER_FAILURES
                and self._searches.waiting() < PROVER_KEEP):
            self._searches.put(functools.partial(
                self._search, fen, asked.get('attacker', 'white'),
                int(asked['seconds']), int(asked['memory_mb']), prefix))

    def spare(self):
        """The words of a lease that say provari has nothing to do: the
        server may send a win that nobody proved yet along with a task."""
        idle = (self._failures < PROVER_FAILURES
                and not self._searches.waiting())
        return {'wins': '1'} if idle else {}

    def finish(self):
        """Wait for the proof on its way, before the last job leaves; when
        others go on, not for long."""
        limit = time.monotonic() + PROVER_LEAVE_SECONDS
        while ((self._searches.waiting() or self._proofs.waiting())
               and time.monotonic() < limit and not self._stop.wait(0.05)):
            pass

    def _leaving(self):
        return self._stop.is_set() or self._drain.is_set()

    def _search(self, fen, attacker, seconds, memory, prefix):
        if self._leaving() or self._failures >= PROVER_FAILURES:
            return
        try:
            if self._files is None:
                self._fetch()
            free = memory_mb()[1]
            if free is not None and free < memory + PROVER_FREE_MB:
                return
            proof = self._prove(fen, attacker, seconds, memory)
            self._failures = 0
        except Exception as exc:                     # noqa: BLE001
            self._failures += 1
            print(f'{prefix}provari failed: {ascii_text(exc)}'
                  + ('; it will not run again until the worker restarts'
                     if self._failures >= PROVER_FAILURES else ''), flush=True)
            return
        if proof is not None and self._proofs.waiting() < PROVER_KEEP:
            self._proofs.put(functools.partial(self._send, fen, proof,
                                               prefix))

    def _fetch(self):
        man = _http_session().get(
            self._server + PROVER_MANIFEST_PATH,
            timeout=(HTTP_CONNECT_TIMEOUT_SECONDS, 60)).json()
        key = _engine_platform_key()
        if key not in man['binaries']:
            self._failures = PROVER_FAILURES
            raise EngineUpdateError(f'there is none for {key}')
        program = _engine_entry(man['binaries'][key], key)
        self._directory.mkdir(exist_ok=True)
        files = [self._directory / _engine_local_name(program)]
        _download_verified(self._server, program, files[0])
        for name in ('network', 'model'):
            entry = _engine_entry(man[name], name)
            files.append(self._directory / entry['file'])
            _download_verified(self._server, entry, files[-1])
        files = [str(path.resolve()) for path in files]
        subprocess.run([files[0], 'version'], check=True, timeout=60,
                       stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                       stderr=subprocess.DEVNULL)
        self._files = files

    def _prove(self, fen, attacker, seconds, memory):
        """The bytes of a proof that this side wins, or None."""
        program, network, model = self._files
        with tempfile.TemporaryDirectory(prefix='atomicdb-') as folder:
            proof = Path(folder) / 'proof.pvr'
            command = [program, 'prove', fen, '--attacker', attacker,
                       '--seconds', str(seconds), '--threads', '1',
                       '--memory', str(memory), '--network', network,
                       '--model', model, '--json', '--proofs', str(proof)]
            if self._tables:
                command += ['--tablebases', self._tables, '--tablebase-wins']
            process = subprocess.Popen(
                command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL, **_engine_process_options())
            limit = time.monotonic() + seconds + 30
            try:
                while process.poll() is None:
                    if self._stop.wait(0.05):
                        return None
                    if time.monotonic() > limit:
                        raise RuntimeError('it did not end in time')
                if process.returncode:
                    raise RuntimeError(f'exit code {process.returncode}')
                found = json.loads(process.stdout.read())['found']
            finally:
                if process.poll() is None:
                    process.kill()
                    process.wait(10)
                process.stdout.close()
            return proof.read_bytes() if found else None

    def _send(self, fen, proof, prefix):
        reply = self.deliver(fen, proof)
        if reply is None:
            print(f'{prefix}proof not sent: the server is busy', flush=True)
        else:
            self._say(reply, fen, prefix)

    def deliver(self, fen, proof, **more):
        """The server's answer to a proof; None when it stays busy."""
        for attempt in range(PROVER_TRIES):
            # Not all the workers at the same second.
            if attempt and not self._pause(delay * random.uniform(0.5, 1.5)):
                break
            delay = 30
            try:
                reply = _http_session().post(
                    self._server + '/atomicdb/api/proof',
                    data={**self._account, 'fen': fen, 'worker': '1',
                          **more},
                    files={'proof': ('proof.pvr', proof)},
                    timeout=(SUBMIT_CONNECT_TIMEOUT_SECONDS,
                             SUBMIT_READ_TIMEOUT_SECONDS))
            except requests.RequestException:
                continue
            if reply.status_code not in (429, 502, 503, 504):
                return reply
            try:
                delay = int(reply.headers.get('Retry-After', 30))
            except ValueError:
                pass
        return None

    def _pause(self, seconds):
        """False when the worker is about to end."""
        until = time.monotonic() + seconds
        while not self._leaving() and time.monotonic() < until:
            self._stop.wait(0.25)
        return not self._leaving()

    def _say(self, reply, fen, prefix):
        body = _reply_body(reply)
        body = body if isinstance(body, dict) else {}
        if body.get('outcome') == 'closed':
            said = 'provari proved the win, position solved'
        elif body.get('status') == 'accepted':
            said = 'provari proved the win'
        else:
            said = 'proof not accepted: ' + ascii_text(
                body.get('reason') or body.get('error')
                or f'HTTP {reply.status_code}')
        print(f'{prefix}{said} ({short_fen(fen)})', flush=True)


def _reply_body(response):
    """The JSON body of a server reply, or None when it has none."""
    try:
        return response.json()
    except Exception:
        return None


class WinList:
    """--provari-only: a machine that proves and searches nothing
    (jean_heibig, 31-Dec-2026).

    The site keeps a list of open positions that show a win.  One thread
    takes them from it, several at a time; every job gives provari its seconds
    on one after the other; WIN_LIST_SENDERS threads send the proofs.  When
    the server is slow to check them the jobs wait: no proof is thrown away.
    The first Ctrl+C lets the running ones finish, as with searches.
    """

    def __init__(self, server, auth, jobs, stop, drain, tables='',
                 auto_update=True, verbose=False):
        self._server = server.rstrip('/')
        self._account = {k: auth[k] for k in ('username', 'password')}
        self._jobs = jobs
        self._stop = stop
        self._drain = drain
        self._auto_update = auto_update
        self._verbose = verbose
        # The jobs end: a new worker is installed, or the server said no.
        self._pause = threading.Event()
        self.problem = None
        self.prover = Prover(server, auth, stop, self, tables)
        self._wins = queue.Queue()
        self._proofs = queue.Queue(maxsize=jobs)
        self._lock = threading.Lock()
        self._working = 0
        self._failures = 0
        self._quiet = None
        self._began = time.monotonic()
        self.tried = self.proved = self.solved = 0

    def is_set(self):
        """No new position: what provari's sender asks of a drain."""
        return self._drain.is_set() or self._pause.is_set()

    def _leaving(self):
        return self._stop.is_set() or self.is_set()

    def status_line(self):
        with self._lock:
            return (f'status: up {human_duration(time.monotonic() - self._began)}'
                    f' | {self.tried} positions tried | {self.proved} proved'
                    f' | {self.solved} solved')

    def run(self, graceful):
        """Until the worker is stopped (True) or the server says no."""
        graceful.status = self.status_line
        while True:
            self._working = self._jobs
            threads = [threading.Thread(target=self._job, args=(slot,),
                                        name=f'atomicdb-provari-{slot}')
                       for slot in range(self._jobs)]
            graceful.threads = threads
            for name, target in (('list', self._feed),
                                 *((f'proofs-{n}', self._deliver)
                                   for n in range(WIN_LIST_SENDERS))):
                threading.Thread(target=target, name=f'atomicdb-{name}',
                                 daemon=True).start()
            if _supervise(threads, graceful, drain=self._drain):
                return True
            if self.problem is not None:
                return False
            # Only a new worker ends the jobs: when it does not start, this
            # one goes on.
            _restart_updated_worker()
            self._pause.clear()

    def _tell(self, text):
        """Once, until something else happens."""
        if text != self._quiet:
            self._quiet = text
            if text:
                print(text, flush=True)

    def _refuse(self, why):
        self.problem = why
        self._pause.set()

    def _feed(self):
        update = time.monotonic() + WORKER_UPDATE_INTERVAL_SECONDS
        while not self._leaving():
            if SESSION.due():
                print(self.status_line(), flush=True)
            if self._auto_update and time.monotonic() >= update:
                update = time.monotonic() + WORKER_UPDATE_INTERVAL_SECONDS
                if _install_worker_update(self._server):
                    self._pause.set()
                    return
            if 2 * self._wins.qsize() > self._jobs:
                self._stop.wait(0.1)
                continue
            wins, why = self._ask()
            for win in wins:
                self._wins.put(win)
            self._tell(why)
            if not wins:
                _idle_wait(self._stop, self, WIN_LIST_PAUSE_SECONDS)

    def _ask(self):
        """The next positions of the list, or none and why."""
        try:
            reply = _http_session().post(
                self._server + WIN_LIST_PATH,
                data={**self._account,
                      'n': str(min(self._jobs, WIN_LIST_MOST))},
                timeout=(LEASE_CONNECT_TIMEOUT_SECONDS,
                         LEASE_READ_TIMEOUT_SECONDS))
        except requests.RequestException as exc:
            return [], f'no answer from the server: {ascii_text(exc)}'
        body = _reply_body(reply)
        body = body if isinstance(body, dict) else {}
        if reply.status_code == 403:
            self._refuse(ascii_text(body.get('error') or 'HTTP 403'))
            return [], None
        if reply.status_code != 200:
            return [], ('no list from the server: '
                        + ascii_text(body.get('error')
                                     or f'HTTP {reply.status_code}'))
        wins = body.get('wins') or []
        return wins, None if wins else ('nothing to prove now, asking again '
                                        'every minute')

    def _job(self, slot):
        try:
            while not self._leaving():
                try:
                    win = self._wins.get(timeout=DRAIN_POLL_SECONDS)
                except queue.Empty:
                    continue
                self._try(win)
        finally:
            with self._lock:
                self._working -= 1
                last = not self._working
            if last:
                self._send_the_rest()
            if self._drain.is_set():
                self._drain.finished(slot)

    def _try(self, win):
        memory = int(win['memory_mb'])
        while True:
            free = memory_mb()[1]
            if free is None or free >= memory + PROVER_FREE_MB:
                break
            if _idle_wait(self._stop, self, 5):
                return
        try:
            proof = self.prover._prove(win['fen'], win['attacker'],
                                       int(win['seconds']), memory)
        except Exception as exc:                     # noqa: BLE001
            print(f'provari failed: {ascii_text(exc)}', flush=True)
            with self._lock:
                self._failures += 1
                broken = self._failures >= PROVER_FAILURES * self._jobs
            if broken:
                self._refuse('provari does not run on this machine')
            return
        if self._stop.is_set():
            return
        with self._lock:
            self._failures = 0
            self.tried += 1
        while proof is not None and not self._stop.is_set():
            try:
                self._proofs.put((win['fen'], proof),
                                 timeout=DRAIN_POLL_SECONDS)
                return
            except queue.Full:
                pass

    def _deliver(self):
        """Send the proofs until the last job has ended and none waits."""
        while not self._stop.is_set():
            try:
                fen, proof = self._proofs.get(timeout=DRAIN_POLL_SECONDS)
            except queue.Empty:
                if not self._working:
                    return
                continue
            try:
                self._count(self.prover.deliver(fen, proof, list='1'), fen)
            except Exception as exc:                 # noqa: BLE001
                print(f'proof not sent: {ascii_text(exc)}', flush=True)
            finally:
                self._proofs.task_done()

    def _count(self, reply, fen):
        body = _reply_body(reply) if reply is not None else None
        body = body if isinstance(body, dict) else {}
        accepted = body.get('status') == 'accepted'
        with self._lock:
            self.proved += accepted
            self.solved += accepted and body.get('outcome') == 'closed'
        if reply is None:
            print('proof not sent: the server is busy', flush=True)
        elif self._verbose or not accepted:
            self.prover._say(reply, fen, '')

    def _send_the_rest(self):
        limit = time.monotonic() + PROVER_LEAVE_SECONDS
        while (self._proofs.unfinished_tasks and time.monotonic() < limit
               and not self._stop.wait(0.05)):
            pass


def _prove_only(a):
    """The whole worker with --provari-only."""
    jobs = a.jobs or a.T
    usable = usable_memory_mb()
    if usable is not None and usable < jobs * WIN_LIST_JOB_MB:
        jobs = max(1, usable // WIN_LIST_JOB_MB)
        print(f'note: {_count(jobs, "job")}, not {a.jobs or a.T}: the free '
              f'memory has room for {WIN_LIST_JOB_MB} MB each', flush=True)
    auth = {'username': a.U, 'password': a.P}
    stop, held = threading.Event(), HeldLeases()
    drain = Drain(PROVER_LEAVE_SECONDS * 2 if a.drain_timeout is None
                  else a.drain_timeout)
    graceful = GracefulStop(a.S, auth, held, stop)
    work = WinList(a.S, auth, jobs, stop, drain,
                   os.pathsep.join(split_syzygy_dirs(a.syzygy)),
                   not a.no_auto_update, a.verbose)
    while True:
        try:
            work.prover._fetch()
            break
        except requests.RequestException as exc:
            print(f'provari not downloaded: {ascii_text(exc)}; trying again '
                  'in a minute', flush=True)
            time.sleep(WIN_LIST_PAUSE_SECONDS)
        except Exception as exc:                     # noqa: BLE001
            print(f'error: provari cannot run here: {ascii_text(exc)}',
                  flush=True)
            sys.exit(2)
    print(f'working for {a.S}: {_count(jobs, "job")}, provari only',
          flush=True)
    with _stop_signals(graceful):
        if work.run(graceful):
            _exit_now(0)
    print(f'error: {work.problem}', flush=True)
    sys.exit(2)


def _hand_over_for_restart(server, auth, held, slot=0, release=None):
    """Before an update restarts the worker, give back every lease it holds.

    A restart ends every job at once, as a stop does, but it handed nothing
    back.  Each job's lease stayed LEASED under a heartbeat less than a
    minute old, and the restarted job, which asks under the same machine
    identity with a new session, was answered "no tasks" until that
    heartbeat was three minutes old (``RESTART_RECYCLE_MINUTES`` on the
    server).  Every job of every machine sat idle for three minutes after
    every update: Torom's 32 from 16:18 to 16:21 UTC on 12-Nov-2026, and 468
    of the 471 empty lease answers that day.  Handed back, the tasks go to
    the queue at once and the restarted jobs lease on their first request.

    From here on no job takes a new lease (``held.handing_over``): one taken
    now would be left behind by the restart in the same way.  A search
    still running on another job finishes into a lease the server no longer
    has, and its submit is refused; the restart was about to end it anyway.
    If the restart fails, the caller clears ``handing_over`` and the worker
    goes on.  Returns how many leases the server took back.
    """
    if held is None:
        return 0
    held.handing_over.set()
    leases = held.snapshot()
    if not leases:
        return 0
    release = release or _release_leases
    released, problem = release(server, auth, leases)
    if released is None:
        print(f'[{slot}] restart: {len(leases)} task(s) not handed back '
              f'({problem}); they return to the queue when their leases '
              'expire', flush=True)
        return 0
    print(f'[{slot}] restart: handed {released} task(s) back to the server',
          flush=True)
    return released


def _hand_back(server, auth, machine, task, held=None, slot=0,
               release=None):
    """Give one analysis lease back to the server now; True if it took it.

    For a lease this worker cannot finish -- its engine died, or the search
    produced nothing worth sending -- so the task goes to another worker at
    once instead of when its lease times out.  A server without
    ``api/release``, or one that does not answer, changes nothing: the lease
    then expires as it always did.
    """
    token = task.get('lease_token') or ''
    if not token:
        return False         # only a token proves to the server whose it is
    release = release or _release_leases
    released, problem = release(server, auth, [{
        'kind': 'analysis', 'machine': machine, 'task_id': task['id'],
        'lease_token': token}])
    if released is None:
        print(f"[{slot}] task {task['id']} not handed back ({problem}); it "
              'returns to the queue when its lease expires', flush=True)
        return False
    if held is not None:
        held.drop('analysis', machine, task['id'])
    print(f"[{slot}] task {task['id']} handed back to the server",
          flush=True)
    return True


def _analysis_slot(slot, a, tb, auth, provenance, engine_threads, stop,
                   owns_updates, engines=None, held=None, jobs=1, drain=None,
                   prover=None):
    """One independent leaseholder: its own engine, lease and heartbeat.

    A slot is a worker in every sense the server cares about.  It has its own
    machine identity, so every rule the protocol already enforces per machine
    -- one live assignment, the fencing token, heartbeat keepalive, replay of a
    lost response -- applies per slot with nothing added to the protocol and
    nothing added to the schema.  That is the whole reason the slot lives in
    the identity rather than in a new column.

    With ``engines`` (an EngineUpdater) the slot takes a newly published
    engine between batches; ``engine_path`` and ``provenance`` always change
    together, so each result names the binary that analysed it.  The slot
    starts on the engine main() provisioned (generation 0) and reaches any
    later one only through ``_switch_engine``, which can fall back.

    With ``held`` (a HeldLeases) the slot keeps its lease on the list a stop
    hands back, from the lease until the server answers its submit.  Once
    ``stop`` is set nothing more is submitted: an engine told to quit may
    still print ``bestmove``, and what it searched by then is cut short.

    With ``drain`` (§ Drain) the slot ends once a drain has begun: a search
    under way finishes and is submitted, a task not yet started is handed
    back, and the slot says it has finished working.  No update, engine
    switch or new lease happens after that.
    """
    machine = auth.get('machine', '')
    username = auth.get('username', '')
    verbose = getattr(a, 'verbose', False)
    prefix = slot_prefix(slot, jobs)
    engine_path = a.engine
    generation = 0
    eng = Engine(engine_path, threads=engine_threads, hash_mb=a.hash,
                 syzygy=a.syzygy)
    failed_offer, engine_retry_at = None, 0.0
    engine_failures = 0        # consecutive failed searches of this engine

    def pending_offer():
        """The other engine this job should move to now, if any."""
        if engines is None:
            return None
        offered = engines.current()
        if offered[0] == generation:
            return None
        if offered[0] == failed_offer and time.monotonic() < engine_retry_at:
            return None
        return offered

    current_task = CurrentTaskState()
    if drain is not None:
        drain.watch(current_task)   # its time left sizes the hard stop
        drain = SlotLeave(drain, slot)

    def stop_lost_search():
        # Runs on this slot's heartbeat thread, under current_task's lock
        # (CurrentTaskState.mark_lost), and reads ``eng`` at that moment: the
        # slot replaces its engine only while no task is in progress.
        stop_search = getattr(eng, 'stop_search', None)
        if stop_search is not None:
            stop_search()

    threading.Thread(
        target=_heartbeat_loop,
        args=(a.S, auth, current_task, stop, stop_lost_search, drain),
        name=f'atomicdb-heartbeat-{slot}', daemon=True).start()

    next_update_check = time.monotonic() + WORKER_UPDATE_INTERVAL_SECONDS
    # Idempotency nonce for one logical lease request. Preserve it only across
    # transport/ambiguous-response failures where the server may have committed;
    # rotate only after a valid 2xx payload or a definitive 4xx rejection.
    lease_session = secrets.token_urlsafe(24)
    lease_failures = 0
    # The lease that came with the answer to the last submit (celierra,
    # 29-Dec-2026): one trip to the server between two searches, not two.
    upcoming = []
    sender = _Sender(f'atomicdb-sender-{slot}')

    def deliver(t, payload, lines, searched, seconds, began):
        """Send one result and say what came of it; the next lease when the
        payload asked for one, else None."""
        came = None
        try:
            rr = _submit_until_definitive(a.S, payload, t['id'])
            if held is not None:
                held.drop('analysis', machine, t['id'])
            body = _reply_body(rr)
            came = _next_tasks(body) if payload.get('next') else None
            s = (body.get('summary', body) if isinstance(body, dict)
                 else f'HTTP {rr.status_code}: {rr.text[:200]}')
            outcome = describe_submit_reply(rr.status_code, body)
        except Exception as e:
            s = f'submit error: {e}'
            outcome = f'not sent: {ascii_text(e)}'
        SESSION.record(searched, seconds)
        print(format_task_done(seconds, searched, lines, outcome,
                               slot, jobs), flush=True)
        if verbose:
            print(f"[{slot}] task {t['id']} ({t['budget_nodes']}n, "
                  f"{time.time()-began:.1f}s) -> {s}", flush=True)
        return came

    while not stop.is_set():
        if drain is not None and drain.leaves():
            for unstarted in upcoming:
                _hand_back(a.S, auth, machine, unstarted, held, slot)
            drain.finished(slot)
            if prover is not None:
                prover.finish()
            break
        # Only one slot drives the self-update, and it does so between batches
        # exactly as before.  A successful update re-execs the process, which
        # ends every slot at once -- their leases then expire and are recycled,
        # which is the same thing that happens when a single worker restarts.
        if (owns_updates and not a.no_auto_update
                and time.monotonic() >= next_update_check):
            next_update_check = time.monotonic() + WORKER_UPDATE_INTERVAL_SECONDS
            if _install_worker_update(a.S):
                eng.close()
                _hand_over_for_restart(a.S, auth, held, slot)
                upcoming = []
                if not _restart_updated_worker():
                    if held is not None:
                        held.handing_over.clear()
                    eng = Engine(engine_path, threads=engine_threads,
                                 hash_mb=a.hash, syzygy=a.syzygy)
        # A newly published engine is taken here, between batches: never in
        # the middle of a search.  A failed switch keeps the old engine and
        # waits before trying that same offer again.
        offered = pending_offer()
        if offered is not None:
            eng, switched = _switch_engine(slot, eng, engine_path,
                                           offered[1], engine_threads, a)
            if switched:
                generation, engine_path, provenance = offered
                engine_failures = 0
            else:
                failed_offer = offered[0]
                engine_retry_at = (time.monotonic()
                                   + ENGINE_SWITCH_RETRY_SECONDS)
        if engine_failures:
            # The last search failed and its task went back: give the engine
            # (or the position that broke it) a moment before the next lease.
            delay = min(ENGINE_FAILURE_BACKOFF_SECONDS
                        * (2 ** min(engine_failures - 1, 5)),
                        ENGINE_FAILURE_BACKOFF_MAX_SECONDS)
            if _idle_wait(stop, drain, delay):
                continue            # stopped or draining: the loop says which
        if held is not None and held.handing_over.is_set():
            # An update is restarting the worker: a lease taken now would be
            # left behind (Â§ _hand_over_for_restart), and what came with the
            # last submit went back with the rest.
            upcoming = []
            _idle_wait(stop, drain, 1)
            continue
        try:
            tasks, upcoming = (upcoming or _request_tasks(
                a.S, {**auth, **provenance,
                      **(prover.spare() if prover is not None else {})},
                lease_session)), []
        except LeaseRequestError as e:
            if not e.ambiguous:
                lease_session = secrets.token_urlsafe(24)
            lease_failures += 1
            delay = min(LEASE_RETRY_INITIAL_SECONDS
                        * (2 ** min(lease_failures - 1, 4)),
                        LEASE_RETRY_MAX_SECONDS)
            print(f'[{slot}] lease response error: {e}; retrying in {delay}s',
                  flush=True)
            _idle_wait(stop, drain, delay)
            continue
        lease_failures = 0
        lease_session = secrets.token_urlsafe(24)
        if not tasks:
            print(f'[{slot}] no tasks available; waiting 60s', flush=True)
            if a.once:
                break
            _idle_wait(stop, drain, 60)
            continue
        if held is not None:
            # A machine gets a new assignment only once its previous one is
            # over, so this replaces whatever the slot held before.
            held.hold('analysis', machine, tasks)
        for index, t in enumerate(tasks):
            if stop.is_set():
                break          # still held: the stop hands it back
            if drain is not None and drain.is_set():
                # Leased as the drain began (or behind a search that
                # finished during it): not started, so it goes back now.
                for unstarted in tasks[index:]:
                    _hand_back(a.S, auth, machine, unstarted, held, slot)
                break
            # A stop meant for the previous task must not cut this one short.
            reset_stop = getattr(eng, 'reset_stop', None)
            if reset_stop is not None:
                reset_stop()
            current_task.start(t['id'], t.get('lease_token', ''),
                               t.get('budget_nodes'),
                               alive=lambda: _engine_alive(eng))
            t0 = time.time()
            print(format_task_start(t, username, slot, jobs), flush=True)
            if prover is not None and t.get('win'):
                prover.ask(t['win']['fen'], t['win'], prefix)
            if verbose:
                print(f"[{slot}] task {t['id']}: fen {t['fen']} | multipv "
                      f"{t['multipv']} | searchmoves "
                      f"{' '.join(t.get('searchmoves') or ()) or '-'}",
                      flush=True)
            wdl, dtz = probe_tb(tb, t['fen'])
            if wdl is not None:
                payload = {
                    **auth, **provenance,
                    'task_id': t['id'], 'lines': '[]',
                    'elapsed': f'{time.time() - t0:.2f}',
                    'tb_wdl': wdl,
                    'lease_token': t.get('lease_token', '')}
                if dtz is not None:
                    payload['tb_dtz'] = dtz
                try:
                    rr = _submit_until_definitive(a.S, payload, t['id'])
                    if held is not None:
                        held.drop('analysis', machine, t['id'])
                    body = _reply_body(rr)
                    SESSION.record(0, 0)
                    print(format_tb_done(
                        wdl, dtz, describe_submit_reply(rr.status_code, body),
                        slot, jobs), flush=True)
                    if verbose:
                        raw = (body.get('summary', body)
                               if isinstance(body, dict) else rr.text[:200])
                        print(f"[{slot}] task {t['id']} TB wdl={wdl} "
                              f"dtz={dtz} -> {raw}", flush=True)
                except Exception as e:
                    print(f'{prefix}tablebase result not sent: '
                          f'{ascii_text(e)}', flush=True)
                current_task.clear()
                continue
            try:
                lines = eng.analyse(
                    t['fen'], t['budget_nodes'], t['multipv'],
                    t.get('searchmoves'),
                    progress=current_task.progress,
                    **improve_search(t),
                )
                search_seconds = time.time() - t0
            except Exception as e:
                # Nothing is submitted: a truncated search is never stored as
                # if it were a result.
                current_task.clear()
                engine_failures += 1
                # Ctrl+C reaches the engines too, and as fast as this worker:
                # an engine ended that way waits for the stop instead of
                # being started again only to be ended.
                if (getattr(e, 'code', None) in _CONSOLE_EXIT_CODES
                        and not stop.is_set()):
                    stop.wait(STOP_GRACE_SECONDS)
                if stop.is_set():
                    print(f"[{slot}] task {t['id']} interrupted by the stop",
                          flush=True)
                    break
                # The engine is gone, so the task goes back to the server now
                # instead of when its lease expires.  A stop never gets here:
                # it hands back everything held itself.
                _hand_back(a.S, auth, machine, t, held, slot)
                if drain is not None and drain.is_set():
                    continue    # no new engine for a job about to end
                # A newly offered engine that keeps failing real searches is
                # taken back for every job (no-op for the engine the worker
                # started with, or one that already is a return).
                if (engines is not None
                        and engine_failures >= ENGINE_FAILURE_LIMIT):
                    engines.reject(generation,
                                   f'{engine_failures} failed searches in a '
                                   f'row ({e})')
                offered = pending_offer()
                if offered is not None:
                    print(f'[{slot}] engine failure: {e}; moving to '
                          f'{offered[1]}', flush=True)
                    eng, switched = _switch_engine(
                        slot, eng, engine_path, offered[1], engine_threads, a)
                    if switched:
                        generation, engine_path, provenance = offered
                        engine_failures = 0
                    else:
                        failed_offer = offered[0]
                        engine_retry_at = (time.monotonic()
                                           + ENGINE_SWITCH_RETRY_SECONDS)
                    continue
                print(f'[{slot}] engine failure: {e}; restarting the engine',
                      flush=True)
                try:
                    eng.close()
                except Exception:
                    pass
                eng = Engine(engine_path, threads=engine_threads,
                             hash_mb=a.hash, syzygy=a.syzygy)
                continue
            if current_task.lost(t['id']):
                # The heartbeat learned the lease is gone and stopped the
                # search: the server would refuse it (409), and the task may
                # already be another worker's.  Nothing is sent and nothing
                # is handed back -- the lease is not ours to return.
                print(f"[{slot}] task {t['id']}: lease lost, search stopped "
                      'and not sent', flush=True)
                if held is not None:
                    held.drop('analysis', machine, t['id'])
                current_task.clear()
                if stop.is_set():
                    break
                continue
            if stop.is_set():
                # The stop told the engine to quit, and the ``bestmove`` it
                # printed on the way out ends a search cut short: not a
                # result.  The lease goes back with the others.
                print(f"[{slot}] task {t['id']} interrupted by the stop",
                      flush=True)
                current_task.clear()
                break
            # The nodes the search really ran: fewer than the budget when it
            # stopped at a mate, which the server accepts as it is.
            searched = int(getattr(eng, 'last_nodes', 0) or 0)
            for ln in lines:
                m = re.search(r' nodes (\d+)', ln.get('raw', ''))
                if m:
                    searched = max(searched, int(m.group(1)))
            if not lines:
                # The engine answered ``bestmove`` without one complete, exact
                # iteration.  An empty result would be stored as an analysis
                # that says nothing, and it would count as the search this
                # task bought: the task goes back for someone else instead.
                current_task.clear()
                engine_failures += 1
                print(f"[{slot}] task {t['id']}: the engine finished without "
                      'a complete line; not sent', flush=True)
                _hand_back(a.S, auth, machine, t, held, slot)
                continue
            engine_failures = 0
            looked = None
            if t.get('look') and lines[0].get('mate') is None:
                # Asked for by the server: the replies this search did not
                # list, a few nodes each.  Whatever goes wrong here, the
                # search itself is sent.
                try:
                    count, mates = eng.look(
                        t['fen'], int(t['look']),
                        {ln['move'] for ln in lines}, t.get('searchmoves'))
                    looked = [int(t['look']), count, len(mates)]
                    lines = lines + mates
                except Exception as e:
                    print(f'{prefix}quick look not finished: '
                          f'{ascii_text(e)}', flush=True)
            block, seen = t.get('looks'), None
            if isinstance(block, dict):
                # Replies that nobody searched, which came with this search to
                # save a request.  Again, the search is sent whatever happens.
                try:
                    seen = eng.look_block(block['fens'], int(block['nodes']))
                    seen = ({'block': block['block'], 'seen': seen}
                            if any(s is not None for s in seen) else None)
                except Exception as e:
                    print(f'{prefix}quick looks not finished: '
                          f'{ascii_text(e)}', flush=True)
            # The next task may come with the answer to the last one, unless
            # something else is due between two searches.
            last = index == len(tasks) - 1
            ask_next = (last and not a.once
                        and not stop.is_set()
                        and (drain is None or not drain.is_set())
                        and (held is None or not held.handing_over.is_set())
                        and pending_offer() is None
                        and not (owns_updates and not a.no_auto_update
                                 and time.monotonic() >= next_update_check))
            payload = {
                **auth, **provenance,
                'task_id': t['id'], 'lines': json.dumps(lines),
                'elapsed': f'{time.time() - t0:.2f}',
                'nodes': searched,
                'lease_token': t.get('lease_token', ''),
                # Aditivo: se devuelve la restriccion CON LA QUE SE BUSCO,
                # para que el servidor sepa que estas lineas no hablan de
                # la posicion entera sino de lo que quedaba sin resolver.
                # Un servidor que no la conozca la ignora.
                'searchmoves': ' '.join(t.get('searchmoves') or ()),
                # Additive too: a server that does not know it ignores it.
                **({'trail': json.dumps(eng.trail)}
                   if getattr(eng, 'trail', None) else {}),
                **({'looked': json.dumps(looked),
                    'look_evals': json.dumps(eng.look_evals,
                                             separators=(',', ':'))}
                   if looked else {}),
                **({'looks': json.dumps(seen, separators=(',', ':'))}
                   if seen else {}),
            }
            if last:
                # What is still on its way first: the server gives the next
                # lease when this one is over.
                sender.wait(stop)
                if ask_next:
                    payload.update(next='1', lease_session=lease_session,
                                   age=_age_seconds(),
                                   **(prover.spare() if prover is not None
                                      else {}))
                came = deliver(t, payload, lines, searched, search_seconds, t0)
                if came is not None:
                    # That lease request was answered; without an answer the
                    # next one goes with the same nonce.
                    upcoming = came
                    lease_session = secrets.token_urlsafe(24)
                    if held is not None and came:
                        held.hold('analysis', machine, came)
            else:
                sender.put(functools.partial(
                    deliver, t, payload, lines, searched, search_seconds, t0))
            current_task.clear()
            if (prover is not None and t.get('prove') and not t.get('improve')
                    and leaves_a_win(t['fen'], lines)):
                prover.ask(t['fen'], t['prove'], prefix)
        sender.wait(stop)
        if a.once:
            break
    try:
        eng.close()
    except Exception:
        pass                    # an engine that already died is gone anyway


# The server hands one physical machine at most this many live analyses at once
# (``views.LEASES_PER_MACHINE``), shared by all its slots: an automatic job
# beyond it would only sit idle.  -T above it gives the jobs more threads.
AUTO_JOBS_MAX = 32
# Hash per engine when it is sized automatically: never more than the old
# default, never less than a table worth having.
AUTO_HASH_MAX_MB = 512
AUTO_HASH_MIN_MB = 16
# What one engine process holds besides its hash: the net (48 MB today), the
# binary and its stacks.
ENGINE_BASE_MB = 128
# What is left free for the rest of the machine: a quarter of the RAM, never
# more than 2 GB (``memory_margin_mb``).  Until build 2026111701 it was the
# OpenBench client's rule, 2 GB or an eighth of the RAM, whichever is LARGER:
# a floor that ate most of what a 4 GB machine had free, and 8 GB on a 64 GB
# box that the hash could have used.
MEMORY_MARGIN_MAX_MB = 2048
MEMORY_MARGIN_RAM_DIV = 4


def memory_margin_mb(total):
    """The memory left to the rest of the machine, for ``total`` MB of RAM.

    One helper for the automatic hash and for the guard on an explicit
    --hash, so the two never disagree about what is usable.
    """
    return min(MEMORY_MARGIN_MAX_MB, int(total) // MEMORY_MARGIN_RAM_DIV)


def default_jobs(total, solve):
    """How many analyses -T runs when --jobs is not given: one per thread.

    A single atomic position scales poorly with threads, and at a fixed node
    budget extra threads cost nodes rather than closures (1.7x the nodes to
    the mate with 6 threads, 2.1x with 4, audit of 11-Nov-2026), so one
    engine per thread is what a lent machine is worth most as.  The solver,
    when on, keeps its core; the count stops at ``AUTO_JOBS_MAX``.
    """
    total = max(1, int(total))
    available = max(1, total - (1 if solve else 0))
    return min(available, AUTO_JOBS_MAX)


def memory_mb():
    """(total, available) physical memory in MB, or (None, None).

    Windows counts what can still be committed too, because that is the
    limit an allocation dies against (the OpenBench client learned it the
    hard way); elsewhere ``MemAvailable``.  Never raises: not knowing is an
    answer, and the caller falls back to a conservative size.
    """
    try:
        if os.name == 'nt':
            import ctypes

            class MEMORYSTATUSEX(ctypes.Structure):
                _fields_ = [('dwLength', ctypes.c_uint32),
                            ('dwMemoryLoad', ctypes.c_uint32),
                            ('ullTotalPhys', ctypes.c_uint64),
                            ('ullAvailPhys', ctypes.c_uint64),
                            ('ullTotalPageFile', ctypes.c_uint64),
                            ('ullAvailPageFile', ctypes.c_uint64),
                            ('ullTotalVirtual', ctypes.c_uint64),
                            ('ullAvailVirtual', ctypes.c_uint64),
                            ('ullAvailExtendedVirtual', ctypes.c_uint64)]

            status = MEMORYSTATUSEX()
            status.dwLength = ctypes.sizeof(MEMORYSTATUSEX)
            if not ctypes.windll.kernel32.GlobalMemoryStatusEx(
                    ctypes.byref(status)):
                return None, None
            mb = 1024 ** 2
            return (int(status.ullTotalPhys) // mb,
                    min(int(status.ullAvailPhys),
                        int(status.ullAvailPageFile)) // mb)
        info = {}
        with open('/proc/meminfo', encoding='ascii') as handle:
            for line in handle:
                key, _, value = line.partition(':')
                info[key] = int(value.split()[0]) // 1024
        if 'MemTotal' in info and 'MemAvailable' in info:
            return info['MemTotal'], info['MemAvailable']
    except Exception:
        pass
    try:
        pages = os.sysconf('SC_PHYS_PAGES') * os.sysconf('SC_PAGE_SIZE')
        total = pages // 1024 ** 2
        # No figure for what is free: assume half of it is.
        return total, total // 2
    except (AttributeError, ValueError, OSError):
        return None, None


def auto_hash_mb(engines, memory=None):
    """The hash each of ``engines`` engines gets when --hash is not given.

    The memory free now, minus the margin left to the machine and what each
    engine holds besides its table, shared out and rounded down to a power of
    two, between ``AUTO_HASH_MIN_MB`` and ``AUTO_HASH_MAX_MB``.  Unknown
    memory gets the size that four gigabytes would give.
    """
    engines = max(1, int(engines))
    total, available = memory if memory is not None else memory_mb()
    if not total or available is None:
        budget = 4096
    else:
        budget = available - memory_margin_mb(total)
    share = (budget - engines * ENGINE_BASE_MB) // engines
    if share < AUTO_HASH_MIN_MB:
        return AUTO_HASH_MIN_MB
    size = 1 << (int(share).bit_length() - 1)
    return max(AUTO_HASH_MIN_MB, min(AUTO_HASH_MAX_MB, size))


# What the memory guard counts per engine besides an explicit --hash: the net,
# the binary, its stacks and the slack a real process carries past its table.
# Deliberately above ENGINE_BASE_MB: the guard is overriding a number the
# contributor chose, so it only acts when the machine clearly cannot hold it.
GUARD_ENGINE_OVERHEAD_MB = 300


def usable_memory_mb(memory=None):
    """Free memory minus the margin left to the machine, or None if unknown.

    The same measure and margin the automatic hash uses (``auto_hash_mb``).
    """
    total, available = memory if memory is not None else memory_mb()
    if not total or available is None:
        return None
    return available - memory_margin_mb(total)


def fit_hash(engines, hash_mb, memory=None):
    """(engines, hash_mb) that fit in the free memory, for an explicit --hash.

    --hash has always been per engine.  What build 2026111101 changed is
    that -T without --jobs runs one engine per thread instead of one engine of
    -T threads, so an old ``-T 8 --hash 4096`` (one engine, 4 GB) became eight
    engines asking for 32 GB, on a laptop.  When ``engines``
    tables of ``hash_mb`` plus ``GUARD_ENGINE_OVERHEAD_MB`` each do not fit,
    the hash comes down to the largest power of two that does (never below
    ``AUTO_HASH_MIN_MB``); when not even that fits, the engines come down too.
    Unknown memory changes nothing: the guard never invents a limit.
    """
    engines = max(1, int(engines))
    hash_mb = max(1, int(hash_mb))
    usable = usable_memory_mb(memory)
    if usable is None:
        return engines, hash_mb
    if engines * (hash_mb + GUARD_ENGINE_OVERHEAD_MB) <= usable:
        return engines, hash_mb
    share = usable // engines - GUARD_ENGINE_OVERHEAD_MB
    if share >= AUTO_HASH_MIN_MB:
        size = 1 << (int(min(share, hash_mb)).bit_length() - 1)
        return engines, max(AUTO_HASH_MIN_MB, size)
    room = max(1, usable // (AUTO_HASH_MIN_MB + GUARD_ENGINE_OVERHEAD_MB))
    return min(engines, room), min(hash_mb, AUTO_HASH_MIN_MB)


def _count(n, word):
    """1 -> '1 engine'; 8 -> '8 engines'."""
    return f'{n} {word}' if n == 1 else f'{n} {word}s'


def _size_text(mb):
    """1800 -> '1.8 GB'; 556 -> '556 MB'.  Below a gigabyte '0.5 GB' hides
    the difference that matters, so small sizes stay in megabytes."""
    mb = int(mb)
    return f'{mb / 1024:.1f} GB' if mb >= 1024 else f'{mb} MB'


def hash_guard_warning(why, asked_mb, engines, fit_engines, fit_mb, jobs,
                       memory, suggest_one_job):
    """The line the memory guard prints when it lowers an explicit --hash.

    It spells out the whole sum ``fit_hash`` did, so nobody has to guess it:
    what one engine needs (the hash plus ``GUARD_ENGINE_OVERHEAD_MB``), what
    all of them need, the memory free now, the margin left to the rest of the
    machine, what is usable after that, and what the worker does instead.
    The old line printed only the total, and with one engine "1 engines x
    256 MB would need 0.5 GB" read as if it had counted two: the 300 MB per
    engine and the 2 GB margin were nowhere in it.
    """
    total, available = memory
    margin = memory_margin_mb(total)
    usable = available - margin
    per_engine = asked_mb + GUARD_ENGINE_OVERHEAD_MB
    if fit_engines < engines:
        change = (f'Using {_count(jobs, "job")} of {fit_mb} MB each, the '
                  'most that fit.')
    else:
        change = f'Using --hash {fit_mb} MB per engine instead.'
    if usable > 0:
        left = f'so {_size_text(usable)} is usable'
    else:
        left = 'so nothing is left over'
    per_engine_note = ', and --hash is per engine' if engines > 1 else ''
    hint = ('Pass --jobs 1 for one big engine, or --allow-hash-overcommit to '
            'keep --hash as given.' if suggest_one_job
            else 'Pass --allow-hash-overcommit to keep --hash as given.')
    return (f'warning: {why}{per_engine_note}. Each engine needs {asked_mb} '
            f'MB of hash plus {GUARD_ENGINE_OVERHEAD_MB} MB for the net, '
            f'binary and stacks: {_size_text(engines * per_engine)} for '
            f'{_count(engines, "engine")}. Free memory now: '
            f'{_size_text(available)}; {_size_text(margin)} stays free for '
            f'the rest of the machine, {left}. {change} {hint}')


def plan_threads(total, jobs, solve):
    """Split the contributor's -T promise honestly, and spend all of it.

    -T is what the machine was promised to use, IN TOTAL, and the split has to
    respect that rather than multiply it: K engines at T threads each is K*T
    cores, which is how a worker quietly takes over a box it was lent a corner
    of.  The solver, when present, takes its core off the top first, exactly as
    it did before jobs existed.

    The remainder is distributed instead of discarded.  A flat ``available //
    jobs`` looks tidy and quietly wastes up to jobs-1 cores -- -T 24 --jobs 6
    --solve would run six engines of three and leave five of the twenty-four
    idle, which is precisely the thing this flag exists to stop.  So the first
    slots get one thread more and the sum is exact.

    Returns (jobs, [threads per slot], solver_cores).  Jobs is clamped down
    when the budget cannot give every slot a whole thread, because a slot with
    less than one core is not parallelism, it is contention with bookkeeping.
    """
    total = max(1, int(total))
    jobs = max(1, int(jobs))
    solver_cores = 1 if solve else 0
    available = max(1, total - solver_cores)
    jobs = min(jobs, available)
    base, extra = divmod(available, jobs)
    return jobs, [base + (1 if slot < extra else 0)
                  for slot in range(jobs)], solver_cores


# The account can stay off the command line (and out of screenshots of it):
# at startup the worker reads ``.env`` from the current directory, else from
# the folder this script lives in, and ATOMICDB_USER / ATOMICDB_PASSWORD there
# make -U / -P optional.  -U / -P given on the command line still win over the
# file.  --dotenv PATH points at one specific file instead, and then -U / -P
# are refused (the account comes from that file only).  The file gives the
# user name and the password only; the server is -S, which defaults to the
# public server.  The process environment is not read, except for
# RESTART_PASSWORD_ENV below.  No python-dotenv: the format is plain
# KEY=VALUE lines.
#
# With a user name and no password anywhere, a worker started in a terminal
# asks for it (Max, 28-Dec-2026).  When that worker installs an update, it
# hands the password to the new process in RESTART_PASSWORD_ENV, which the new
# process removes before anything else runs.
DEFAULT_SERVER = 'https://belzedar.duckdns.org'
DOTENV_KEYS = (('U', 'ATOMICDB_USER'), ('P', 'ATOMICDB_PASSWORD'))
ENV_FILE_NAME = '.env'
RESTART_PASSWORD_ENV = 'ATOMICDB_WORKER_RESTART_PASSWORD'
_asked_password = None
_ENV_KEY = re.compile(r'[A-Za-z_][A-Za-z0-9_]*\Z')


class DotenvError(Exception):
    """A --dotenv file that cannot give the account.  The message names the
    file and the key, never a value."""


def parse_env_file(text):
    """KEY=VALUE lines -> dict.

    Blank lines and lines starting with ``#`` are skipped, a leading
    ``export`` is allowed, the value may be wrapped in single or double
    quotes (kept verbatim inside, so a password may hold ``#`` or spaces),
    and an unquoted value ends at `` #`` (an inline comment).  Lines that are
    not KEY=VALUE are ignored rather than fatal: the file may be shared with
    other tools.
    """
    values = {}
    for raw in text.splitlines():
        line = raw.strip()
        if not line or line.startswith('#'):
            continue
        if line.startswith('export '):
            line = line[len('export '):].lstrip()
        key, sep, value = line.partition('=')
        key = key.strip()
        if not sep or not _ENV_KEY.match(key):
            continue
        value = value.strip()
        if len(value) >= 2 and value[0] in '"\'' and value[-1] == value[0]:
            value = value[1:-1]
        else:
            hash_at = value.find(' #')
            if hash_at >= 0:
                value = value[:hash_at].rstrip()
        values[key] = value
    return values


def default_dotenv_paths():
    """Where the worker looks for ``.env`` (and a bare --dotenv too): the
    current directory, then the folder this script lives in."""
    paths = []
    for path in (Path.cwd() / ENV_FILE_NAME,
                 Path(__file__).resolve().parent / ENV_FILE_NAME):
        if path not in paths:
            paths.append(path)
    return paths


def find_dotenv(path='', candidates=None):
    """The file --dotenv reads: ``path`` when given, else the first existing
    default.  Raises DotenvError naming what was looked for."""
    if path:
        found = Path(path).expanduser()
        if not found.is_file():
            raise DotenvError(f'--dotenv: no file at {found}')
        return found
    candidates = default_dotenv_paths() if candidates is None else candidates
    for candidate in candidates:
        if Path(candidate).is_file():
            return Path(candidate)
    looked = ' or '.join(str(candidate) for candidate in candidates)
    raise DotenvError(f'--dotenv: no {ENV_FILE_NAME} file at {looked}')


def read_dotenv_account(path):
    """(user, password) from the file at ``path``.

    Only ATOMICDB_USER and ATOMICDB_PASSWORD are read; anything else in the
    file is ignored.  A missing or empty key raises DotenvError naming the
    key and the file.
    """
    try:
        text = Path(path).read_text(encoding='utf-8-sig')
    except (OSError, UnicodeError) as exc:
        raise DotenvError(f'--dotenv: cannot read {path} '
                          f'({type(exc).__name__})') from None
    values = parse_env_file(text)
    missing = [name for _, name in DOTENV_KEYS if not values.get(name)]
    if missing:
        raise DotenvError(f'--dotenv: {path} has no '
                          f'{" and no ".join(missing)} (one KEY=VALUE per '
                          'line, e.g. ATOMICDB_USER=your_user)')
    return tuple(values[name] for _, name in DOTENV_KEYS)


def read_dotenv_values(path):
    """The account keys present (and not empty) in ``path``, or {} when the
    file cannot be read.  Used for the automatic ``.env``, where a partial
    file is fine as long as the command line supplies the rest."""
    try:
        text = Path(path).read_text(encoding='utf-8-sig')
    except (OSError, UnicodeError):
        return {}
    values = parse_env_file(text)
    return {name: values[name] for _, name in DOTENV_KEYS if values.get(name)}


def ask_password(user):
    """The password typed in the terminal, or the one the worker before this
    restart was given.  None when there is no terminal to ask in."""
    global _asked_password
    password = os.environ.pop(RESTART_PASSWORD_ENV, None)
    if not password:
        try:
            if not sys.stdin.isatty():
                return None
            password = getpass.getpass(f'AtomicDB password for {user}: ')
        except (AttributeError, EOFError, OSError, ValueError):
            return None
    _asked_password = password or None
    return _asked_password


def resolve_account(a, candidates=None, ask=None):
    """Fill a.U / a.P; return (error, note), each None or one line.

    ``ask(user)`` is called for a password that is given nowhere.

    ``note`` names the file used (never a value).  With ``--dotenv`` (a.dotenv
    not None) the account comes from that file only and -U / -P are refused;
    a bare --dotenv uses the automatic lookup.  Without it, the first
    existing ``.env`` of ``candidates`` fills whatever -U / -P left empty.
    """
    candidates = default_dotenv_paths() if candidates is None else candidates
    a.dotenv_path = None
    if a.dotenv is not None:
        if a.U or a.P:
            return ('--dotenv cannot be combined with -U or -P: the account '
                    'comes from one place or the other'), None
        try:
            a.dotenv_path = find_dotenv(a.dotenv, candidates)
            a.U, a.P = read_dotenv_account(a.dotenv_path)
        except DotenvError as exc:
            return str(exc), None
        return None, f'note: account {a.U} read from {a.dotenv_path}'
    found = next((Path(c) for c in candidates if Path(c).is_file()), None)
    values = read_dotenv_values(found) if found else {}
    used, overridden, from_cli = [], [], []
    for flag, name in DOTENV_KEYS:
        if getattr(a, flag, None):
            from_cli.append(f'-{flag}')
            if name in values:
                overridden.append(f'-{flag}')
        elif name in values:
            setattr(a, flag, values[name])
            used.append(name)
    if a.U and not a.P and ask is not None:
        a.P = ask(a.U)
    missing = [flag for flag, _ in DOTENV_KEYS if not getattr(a, flag, None)]
    if missing:
        flags = ', '.join(f'-{flag}' for flag in missing)
        keys = ' and '.join(dict(DOTENV_KEYS)[flag] for flag in missing)
        if found:
            where = f'{found} has no {keys}'
        else:
            where = ('no .env found at '
                     + ' or '.join(str(c) for c in candidates))
        them = 'them' if len(missing) > 1 else 'it'
        return (f'missing {flags}: pass {them} on the command line, or put '
                f'{keys} in a .env file in the current directory or next to '
                f'atomicdb_worker.py (or give --dotenv PATH); {where}'), None
    if used and from_cli:
        note = (f'note: {" and ".join(used)} read from {found}; '
                f'{", ".join(from_cli)} from the command line')
    elif used:
        note = f'note: account {a.U} read from {found}'
    elif overridden:
        note = (f'note: {", ".join(overridden)} on the command line '
                f'override {found}')
    else:
        note = None
    if found:
        a.dotenv_path = found
    return None, note


def main():
    ap = argparse.ArgumentParser(
        description='AtomicDB worker: leases positions, analyses them with '
                    'Atomic-Stockfish and sends the lines back.',
        epilog='Defaults: every thread of -T runs its own engine (one engine '
               'of one thread per analysis), up to '
               f'{AUTO_JOBS_MAX}, each with a hash sized to the free memory. '
               'Give --jobs to run fewer, wider engines and --hash to fix '
               'the table size.')
    ap.add_argument('-U', default=None, metavar='USER',
                    help='your username on the server.  Optional when a '
                         '.env file (current directory, else next to this '
                         'script) has ATOMICDB_USER; given here, it wins')
    ap.add_argument('-P', default=None, metavar='PASSWORD',
                    help='your password on the server.  Optional when that '
                         '.env file has ATOMICDB_PASSWORD; given here, it '
                         'wins.  Given nowhere, the worker asks for it')
    ap.add_argument('--dotenv', nargs='?', const='', default=None,
                    metavar='PATH',
                    help='read ATOMICDB_USER and ATOMICDB_PASSWORD from this '
                         'file only (cannot be combined with -U/-P).  '
                         'Without PATH: the same .env the worker looks for '
                         'by itself')
    ap.add_argument('-S', default=DEFAULT_SERVER, metavar='SERVER',
                    help='server URL (default %(default)s)')
    ap.add_argument('--engine', default='',
                    help='your own binary (optional; without it the '
                         'reference build is downloaded)')
    ap.add_argument('-T', type=int, default=4,
                    help='threads this machine lends, in total '
                         '(default %(default)s)')
    ap.add_argument('--jobs', type=int, default=None,
                    help='concurrent analyses; -T is SPLIT between them. '
                         'Default: one per thread of -T (at most '
                         f'{AUTO_JOBS_MAX}), because a single position '
                         'scales poorly with threads.  --jobs 1 runs one '
                         'engine with all of -T, as before this default')
    ap.add_argument('--hash', type=int, default=None,
                    help='hash per engine in MB.  Default: sized to the free '
                         f'memory, between {AUTO_HASH_MIN_MB} and '
                         f'{AUTO_HASH_MAX_MB}')
    ap.add_argument('--syzygy', default='',
                    help='atomic TB dirs separated by ; (or : on Linux and '
                         'macOS); when given, nothing is downloaded')
    ap.add_argument('--no-fetch-syzygy', action='store_true',
                    help=f'do not download the {SYZYGY_SET} set (1.3 GB) '
                         'when --syzygy was not given')
    ap.add_argument('--once', action='store_true',
                    help='run a single task on one engine and exit (for testing)')
    ap.add_argument('-v', '--verbose', action='store_true',
                    help="also print the server's raw replies and timings, "
                         'for debugging')
    ap.add_argument('--no-auto-update', action='store_true',
                    help='do not update this file from the official server')
    ap.add_argument('--no-engine-update', action='store_true',
                    help='do not switch to a newly published engine while '
                         'running (it is still picked up at the next start)')
    ap.add_argument('--engine-update-minutes', type=float,
                    default=ENGINE_UPDATE_INTERVAL_SECONDS / 60,
                    help='minutes between checks for a newly published '
                         'engine (default %(default)g, minimum '
                         f'{ENGINE_UPDATE_MIN_SECONDS // 60})')
    ap.add_argument('--no-provari', action='store_true',
                    help='do not run provari.  Without this, a search that '
                         'ends with a win is followed by a few seconds of '
                         'provari when the site needs a proof of it')
    ap.add_argument('--provari-only', action='store_true',
                    help='no searches: every thread of -T takes the next '
                         'open position that shows a win from the site\'s '
                         'list and looks for a proof of it with provari.  '
                         'For trusted accounts')
    ap.add_argument('--max-budget', type=parse_node_count, default=None,
                    metavar='N',
                    help='take only tasks of at most N nodes, e.g. 128M, '
                         '512M, 2B or a plain number; larger tasks are left '
                         'for other workers.  For a slow machine (with '
                         '--solve, proofs too).  Default: any size')
    ap.add_argument('--solve', action='store_true',
                    help='also serve SOLVE tasks (exhaustive proofs) besides '
                         'analysis; without this flag the worker behaves '
                         'exactly as before')
    ap.add_argument('--allow-hash-overcommit', action='store_true',
                    help='keep --hash as given even when the engines would '
                         'not fit in the free memory (by default the hash, '
                         'and if need be the number of jobs, is reduced)')
    ap.add_argument('--drain-timeout', type=parse_duration,
                    default=None, metavar='TIME',
                    help='the first Ctrl+C lets the running searches finish '
                         'and takes no new task; after TIME (e.g. 90s, 10m, '
                         '1h; a plain number is seconds) whatever is still '
                         'running is stopped and handed back to the server.  '
                         'A second Ctrl+C stops at once, and so do SIGTERM, '
                         'Ctrl+Break and closing the window.  0: the first '
                         'Ctrl+C stops at once.  Default: '
                         f'{human_duration(DRAIN_TIMEOUT_DEFAULT_SECONDS)}, '
                         'or longer when a running search needs it (its '
                         'estimated time left plus '
                         f'{round((DRAIN_ADAPTIVE_MARGIN - 1) * 100)}%%, at '
                         'most '
                         f'{human_duration(DRAIN_ADAPTIVE_MAX_SECONDS)})')
    ap.add_argument('--skip-engine-check', action='store_true',
                    help='start even if the engine does not identify itself '
                         'as an Atomic-Stockfish build')
    a = ap.parse_args()
    if a.provari_only and (a.no_provari or a.solve or a.once or a.engine):
        ap.error('--provari-only does no searches: leave out --engine, '
                 '--no-provari, --solve and --once')
    try:
        problem, note = resolve_account(a, ask=ask_password)
    except KeyboardInterrupt:
        raise SystemExit(130) from None
    os.environ.pop(RESTART_PASSWORD_ENV, None)
    if problem:
        ap.error(problem)
    if note:
        print(note, flush=True)

    if not a.no_auto_update and _install_worker_update(a.S):
        _restart_updated_worker(once=a.once)

    # Deliberately AFTER the self-update: a restarted worker re-enters main()
    # from the top, so the set is re-verified on every start rather than only
    # on cold ones.  Verification of an intact set is a stat and a hash, so
    # this costs seconds and downloads nothing.
    a.syzygy = resolve_syzygy(a, a.S)
    if a.provari_only:
        _prove_only(a)
        return

    # The probing tablebase and the ADVERTISED capability are two different
    # things.  python-chess gives the worker a fast pre-probe that skips the
    # engine entirely; the engine gets SyzygyPath either way and resolves
    # endgames itself.  So a missing python-chess must degrade the pre-probe,
    # not the capability -- reporting tb=0 there would send every tablebase
    # position to some other worker for no reason.
    tb = None
    if a.syzygy:
        dirs = split_syzygy_dirs(a.syzygy)
        # The engine gets the list in its own platform's form.
        a.syzygy = os.pathsep.join(dirs)
        try:
            import chess.syzygy
            import chess.variant
            tb = chess.syzygy.open_tablebase(
                dirs[0], VariantBoard=chess.variant.AtomicBoard)
            for d in dirs[1:]:
                tb.add_directory(d)
            print(f'syzygy: {len(dirs)} dirs, pre-probe active', flush=True)
        except Exception as error:
            print(f'syzygy: {len(dirs)} dirs for the engine; no pre-probe '
                  f'({error})', flush=True)

    import platform
    provisioned = None
    if not a.engine:
        provisioned = _provision_engine(a.S)
        a.engine = provisioned['path']

    # The engine has to be one for this game before anything is leased: a
    # chess or multi-variant build answers UCI just as well, with numbers
    # about something else.
    if not a.skip_engine_check:
        problem = check_engine_identity(a.engine)
        if problem:
            print(f'error: {a.engine} cannot analyse for AtomicDB: {problem}.'
                  '\nRun without --engine to use the reference build (it is '
                  'downloaded by itself), or pass --skip-engine-check if you '
                  'know this binary plays atomic chess.', flush=True)
            sys.exit(2)

    # --once keeps the historical smoke semantics, which are single-slot.
    auto_jobs = a.jobs is None
    if a.once:
        a.jobs = 1
    elif auto_jobs:
        a.jobs = default_jobs(a.T, a.solve)
    jobs, slot_threads, solver_cores = plan_threads(a.T, a.jobs, a.solve)
    if jobs < a.jobs:
        print(f'note: --jobs {a.jobs} reduced to {jobs}: -T {a.T} does not '
              f'give each job a full thread', flush=True)
    if a.hash is None:
        a.hash = auto_hash_mb(jobs + (1 if a.solve else 0))
        hash_note = f'hash {a.hash} MB each, sized to the free memory'
    else:
        solver_engines = 1 if a.solve else 0
        engines = jobs + solver_engines
        asked = a.hash
        asked_jobs = jobs
        # One reading of the memory for both the guard and its message, so
        # the numbers printed are the ones the guard decided on.
        memory = (None, None) if a.allow_hash_overcommit else memory_mb()
        fit_engines, fit_mb = ((engines, asked) if a.allow_hash_overcommit
                               else fit_hash(engines, asked, memory))
        if (fit_engines, fit_mb) != (engines, asked):
            if fit_engines < engines:
                fewer = max(1, fit_engines - solver_engines)
                jobs, slot_threads, solver_cores = plan_threads(
                    a.T, fewer, a.solve)
            why = (f'-T {a.T} without --jobs runs '
                   f'{_count(asked_jobs, "engine")} since build 2026111101'
                   if auto_jobs
                   else f'--jobs {a.jobs} runs '
                        f'{_count(asked_jobs, "engine")}')
            if solver_engines:
                why += ' plus the solver'
            print(hash_guard_warning(why, asked, engines, fit_engines, fit_mb,
                                     jobs, memory, asked_jobs > 1),
                  flush=True)
            a.hash = fit_mb
        hash_note = f'hash {a.hash} MB each'
    if a.solve and a.T < 2:
        print('note: --solve with -T 1 shares the single thread between '
              'analysis and proofs', flush=True)

    base = f'{a.U}-{platform.node() or "worker"}-atomicdb'
    # With a single job the identity is byte-identical to every previous
    # build, so an existing deployment sees no change at all.  With more, each
    # slot is its own leaseholder and says so.
    if jobs == 1:
        machines = [base[:64]]
    else:
        machines = [f'{base[:60]}#{slot}' for slot in range(jobs)]

    # Each slot reports ITS OWN thread count, because that is what it will
    # actually run and the capacity view should not have to guess.
    auth_base = {'username': a.U, 'password': a.P,
                 'threads': slot_threads[0], 'hash': a.hash,
                 'tb': '1' if a.syzygy else '0',
                 'os': f'{platform.system()} {platform.release()}',
                 'worker_build': ATOMICDB_WORKER_BUILD}
    if not a.once:
        auth_base['batch'] = str(LEASE_BATCH)
    # Blocks of quick looks may come with a big search (``look_block``).
    auth_base['look_blocks'] = '1'
    provari = not a.once and not a.no_provari
    if provari:
        auth_base['prover'] = '1'
    # Only with --max-budget: without it every request is the same as before.
    # The server reads it on api/lease and api/solve/acquire; the other
    # calls carry it and ignore it.
    if a.max_budget is not None:
        auth_base['max_budget'] = str(a.max_budget)
    # Additive provenance: an older server simply ignores these POST fields.
    # A downloaded engine that loads its net from disk names exactly the net
    # the manifest gave it; the directory scan is the fallback for the rest.
    provenance = {'engine_sha': _file_sha256(a.engine),
                  'net_sha': (provisioned['net']['sha256'].lower()
                              if provisioned and provisioned['net']
                              else _net_sha256(a.engine))}

    stop = threading.Event()
    # Every lease the jobs and the solver hold, for a stop to hand back: Ctrl+C,
    # SIGTERM, Ctrl+Break or the console window closed (Â§ GracefulStop).
    held = HeldLeases()
    graceful = GracefulStop(a.S, dict(auth_base, machine=machines[0]), held,
                            stop)
    # The first Ctrl+C (§ Drain).  A single pass (--once) is not drained: it
    # runs in the main thread, where Ctrl+C has always ended it.
    # Without --drain-timeout the hard stop also waits for the longest running
    # search (§ Drain, ``adaptive``); a TIME given keeps its exact meaning.
    drain = None if a.once else Drain(
        DRAIN_TIMEOUT_DEFAULT_SECONDS if a.drain_timeout is None
        else a.drain_timeout, adaptive=a.drain_timeout is None)
    # Only the downloaded reference engine follows the manifest: a binary
    # given with --engine is the contributor's choice and stays.
    engines = None
    if provisioned is not None and not a.once and not a.no_engine_update:
        engines = EngineUpdater(
            a.S, a.engine, provenance,
            interval=min(max(ENGINE_UPDATE_MIN_SECONDS,
                             a.engine_update_minutes * 60), 24 * 3600))
        threading.Thread(target=engines.run, args=(stop,),
                         name='atomicdb-engine-update', daemon=True).start()
    solver = (Solver(a.engine, hash_mb=a.hash,
                     build_sha=provenance['engine_sha'])
              if a.solve else None)

    spread = ('x'.join(str(n) for n in sorted(set(slot_threads), reverse=True))
              if len(set(slot_threads)) > 1 else str(slot_threads[0]))
    # One line on what this worker is about to do; what --max-budget, the
    # engine updates and Ctrl+C do is in --help (contributors asked for a
    # short banner).  The max-budget line stays only as a warning.
    hash_total = a.hash * (jobs + (1 if a.solve else 0))
    print(f'working for {a.S}: {jobs} '
          f'{"job" if jobs == 1 else "jobs"} of {spread} '
          f'{"thread" if spread == "1" else "threads"}'
          + (f' + {solver_cores} solver' if solver_cores else '')
          + f' ({hash_total} MB hash in total)', flush=True)
    if a.max_budget is not None and a.max_budget < MAX_BUDGET_COMMON_NODES:
        print(max_budget_note(a.max_budget), flush=True)

    with _stop_signals(graceful):
        helpers = []
        if solver is not None and not a.once:
            # Started by _supervise with the jobs, and waited for by a drain.
            helpers.append(threading.Thread(
                target=_solve_loop,
                args=(a.S, dict(auth_base, machine=machines[0]), solver, stop,
                      engines),
                kwargs={'held': held, 'drain': drain},
                name='atomicdb-solver', daemon=True))

        if a.once:
            # The single pass runs in this thread, so a stop arrives in it as
            # KeyboardInterrupt and leaves exactly as it always did, after
            # handing back what it holds.
            try:
                solved = False
                if a.solve:
                    try:
                        solved = _solve_once(
                            a.S, dict(auth_base, machine=machines[0]), solver,
                            secrets.token_urlsafe(24),
                            SolveLeaseState(held, machines[0]))
                    except (SolveAcquireAmbiguous, SolverEngineFailure):
                        # Una sola pasada no reintenta nada: aqui tanto el
                        # acquire roto como el motor sin solver son "no hubo
                        # prueba", y se baja al analisis.  El fallo de motor
                        # ya se ha impreso con su detalle; lo que NO puede
                        # hacer es tumbar el smoke entero, que existe
                        # precisamente para comprobar el resto del camino.
                        solved = False
                if not solved:
                    _analysis_slot(0, a, tb,
                                   dict(auth_base, machine=machines[0]),
                                   provenance, slot_threads[0], stop,
                                   owns_updates=False, held=held, jobs=1)
            except KeyboardInterrupt:
                graceful.run()
                # A plain KeyboardInterrupt, not a _HardStop: Python exits
                # with the Ctrl+C status only for that exact type.
                raise KeyboardInterrupt from None
            # A window closing during the pass stops it from another thread;
            # an engine failure leaves its lease held.
            if graceful.requested.is_set() or held.snapshot():
                graceful.run()
            stop.set()
            return

        prover = (Prover(a.S, auth_base, stop, drain, a.syzygy)
                  if provari else None)
        threads = [
            threading.Thread(
                target=_analysis_slot,
                args=(slot, a, tb,
                      dict(auth_base, machine=machines[slot],
                           threads=slot_threads[slot]),
                      provenance, slot_threads[slot], stop, slot == 0,
                      engines),
                kwargs={'held': held, 'jobs': jobs, 'drain': drain,
                        'prover': prover},
                name=f'atomicdb-analysis-{slot}')
            for slot in range(jobs)]
        graceful.threads = threads + helpers
        if _supervise(threads, graceful, drain=drain, helpers=helpers):
            _exit_now(0)


if __name__ == '__main__':
    main()
