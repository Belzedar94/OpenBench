"""Roll AtomicDB back from v2 to v1: replay the worker payloads v2 accepted.

PLAN.  docs/atomicdb/v2-plan.md, section 8, step 6: "v2's log holds every raw
payload it accepted.  Switching nginx back and feeding those payloads into
v1's ``IngestJob`` queue brings v1 up to date with its own code."  The
runbook is atomicdb-v2/docs/ops.md ("Rollback").

INPUT.  The JSON lines ``av2-ops rollback-export`` writes from a stopped v2
store: a header, then one line per accepted search in v2's commit order,
with the submit body as v2 received it (``payload``: the form fields,
credentials and lease token removed; or, for what the v1 follower logged,
v1's `IngestJob.payload` itself), the account that delivered it, the
task id, the position's key and FEN, and the task's ``RequestQueued`` fact
when v2 created the task.

WHAT EACH LINE BECOMES.  Exactly what ``views.api_submit`` would have
written for the same form, in one transaction: the task claimed
(``COMPLETED`` with machine, completion time, nodes, elapsed, account,
engine and net), the ``IngestJob`` with the payload ``api_submit`` builds
(same parsing, same clamps: ``searched <= 2 * budget_nodes``, elapsed in
[0, 86400], ``tb_dtz`` dropped beyond 1024...), and the machine's
``WorkerPing`` counters.  The tree itself is then written by v1's own
code: the ingest units (``process_ingest_queue``) apply the jobs in id
order, which is v2's order, or ``--inline`` applies each job here, at once.

TASKS.  A task id up to ``--v1-max-task-id`` (the largest ``AnalysisTask``
id at the cut-over, recorded by the cut-over script) is v1's own row and is
claimed.  A larger id was handed out by v2 and does not exist in v1 (v1's
sequence will hand the same numbers to other rows, so such an id is never
looked up): a new row is created on the position, of the kind the
``RequestQueued`` fact says (source, arm, requester, route, budget, MultiPV;
AUTO otherwise), at the position's next free generation.

POSITIONS.  A position v2 created after the cut-over exists in v1 once the
job that expands its parent has been applied: the command waits for the
queue to drain (or, with ``--inline``, it already has) and looks again.
If it is still missing it is created from its FEN by
``ingest.get_or_create_position``, unlinked, as a search on a FEN that
nobody reached would be.

IDEMPOTENT.  Every line done is recorded in the state file (default:
``<input>.state.jsonl``); a rerun skips them.  A claimed task (``COMPLETED``)
is a duplicate, as ``api_submit`` answers ``dup``; a v2 task is a duplicate
when a row with the same position, account, machine, nodes and completion
time exists.

    manage.py atomicdb_v2_replay payloads.jsonl --v1-max-task-id N [--inline]
        [--dry-run] [--state FILE] [--wait-seconds 900] [--limit N]

Exit status 0 when every line was replayed or was a duplicate, 1 otherwise.
"""

import datetime
import json
import math
import sys
import time

from django.core.management.base import BaseCommand, CommandError
from django.db.models import F, Max
from django.utils import timezone

from atomicdb import ingest, ingest_queue
from atomicdb.database import atomic
from atomicdb.models import (AnalysisTask, IngestJob, Position,
                             PropagationSeed, WorkerPing)
from atomicdb.views import (MAX_REPORTED_NPS, MAX_SUBMIT_LINES_BYTES,
                            MAX_SUBMIT_PV_PLIES, _sha_field)

FORMAT = 1


class Malformed(ValueError):
    """The form would have been a 400 in ``api_submit``."""


def parse_lines(raw_lines):
    """``api_submit``'s validation of ``lines``, unchanged."""
    if len(raw_lines.encode('utf-8')) > MAX_SUBMIT_LINES_BYTES:
        raise Malformed('lines payload is too large')
    lines = json.loads(raw_lines)
    if not isinstance(lines, list) or len(lines) > 32:
        raise Malformed('lines must be a list with at most 32 entries')
    for line in lines:
        if not isinstance(line, dict):
            raise Malformed('each line must be an object')
        move = line.get('move')
        if not isinstance(move, str) or not move or len(move) > 16:
            raise Malformed('invalid root move')
        for score_name in ('eval_cp', 'mate'):
            score = line.get(score_name)
            if score is not None and (not isinstance(score, int)
                                      or isinstance(score, bool)):
                raise Malformed(f'invalid {score_name}')
        pv = line.get('pv')
        if pv is not None and (not isinstance(pv, list)
                               or len(pv) > MAX_SUBMIT_PV_PLIES
                               or any(not isinstance(item, str)
                                      or len(item) > 16 for item in pv)):
            raise Malformed('invalid or excessively long PV')
        raw = line.get('raw')
        if raw is not None and (not isinstance(raw, str)
                                or len(raw) > 65_536):
            raise Malformed('raw line is too large')
    return lines


def form_fields(form):
    """``(lines, searched, elapsed, tb_wdl, tb_dtz, restricted)`` of a submit
    form, parsed exactly as ``views.api_submit`` parses ``request.POST``."""
    try:
        lines = parse_lines(form['lines'])
    except Malformed:
        raise
    except Exception as error:      # noqa: BLE001 - same net as api_submit
        raise Malformed(str(error)) from error
    try:
        elapsed = float(form.get('elapsed', 0) or 0)
        if not math.isfinite(elapsed):
            raise ValueError
        elapsed = min(max(elapsed, 0.0), 86_400.0)
    except (TypeError, ValueError):
        elapsed = 0.0
    try:
        searched = max(0, int(form.get('nodes', 0) or 0))
    except (TypeError, ValueError):
        searched = 0
    tb_wdl = form.get('tb_wdl')
    try:
        parsed_wdl = None if tb_wdl in (None, '') else int(tb_wdl)
    except (TypeError, ValueError) as error:
        raise Malformed('invalid tb_wdl') from error
    tb_dtz = form.get('tb_dtz')
    try:
        parsed_dtz = None if tb_dtz in (None, '') else int(tb_dtz)
    except (TypeError, ValueError):
        parsed_dtz = None
    if parsed_dtz is not None and abs(parsed_dtz) > 1024:
        parsed_dtz = None
    restricted = bool((form.get('searchmoves') or '').split())
    return lines, searched, elapsed, parsed_wdl, parsed_dtz, restricted


def job_payload(form, budget_nodes, username, machine):
    """The ``IngestJob.payload`` ``api_submit`` writes for this form, with the
    task's budget and the authenticated account.  Returns ``(payload,
    searched, elapsed)``; ``searched`` is clamped as ``api_submit`` clamps it."""
    lines, searched, elapsed, tb_wdl, tb_dtz, restricted = form_fields(form)
    searched = min(searched, 2 * budget_nodes)
    return ({
        'lines': lines,
        'nodes': searched,
        'elapsed': elapsed,
        'machine': machine,
        'username': username,
        'tb_wdl': tb_wdl,
        'tb_dtz': tb_dtz,
        'restricted': restricted,
    }, searched, elapsed)


V1_JOB_KEYS = ('lines', 'nodes', 'elapsed', 'machine', 'username', 'tb_wdl',
               'tb_dtz', 'restricted')


def is_v1_job(payload):
    """A payload already in ``IngestJob.payload`` form (``lines`` a list):
    what the v1 follower logs for the jobs it copied from v1."""
    return isinstance(payload, dict) and isinstance(payload.get('lines'), list)


def v1_job_payload(payload, username, machine):
    """``(payload, searched, elapsed)`` of a payload already in v1's job form,
    kept as it is (``api_submit`` applied its clamps when it was written)."""
    job = {k: payload.get(k) for k in V1_JOB_KEYS}
    job['lines'] = payload['lines']
    job['nodes'] = int(payload.get('nodes') or 0)
    job['elapsed'] = float(payload.get('elapsed') or 0.0)
    job['machine'] = payload.get('machine') or machine
    job['username'] = payload.get('username') or username
    job['restricted'] = bool(payload.get('restricted'))
    return job, job['nodes'], job['elapsed']


def received_at(entry):
    ms = entry.get('received_unix_ms') or 0
    if ms > 0:
        return datetime.datetime.fromtimestamp(ms / 1000.0,
                                               tz=datetime.timezone.utc)
    return timezone.now()


def read_state(path):
    done = {}
    try:
        with open(path, encoding='utf-8') as handle:
            for line in handle:
                try:
                    row = json.loads(line)
                except ValueError:
                    continue
                done[(row['v2_seq'], row['v2_index'])] = row
    except FileNotFoundError:
        pass
    return done


class Command(BaseCommand):
    help = ('Replay the worker payloads AtomicDB v2 accepted into v1\'s '
            'IngestJob queue (rollback, atomicdb-v2/docs/ops.md).')

    def add_arguments(self, parser):
        parser.add_argument('input', help='av2-ops rollback-export output')
        parser.add_argument('--v1-max-task-id', type=int, default=None,
                            help='largest AnalysisTask id at the cut-over '
                                 '(cutover record); larger ids are v2 tasks')
        parser.add_argument('--inline', action='store_true',
                            help='apply each job here, at once, instead of '
                                 'leaving it to the ingest units')
        parser.add_argument('--dry-run', action='store_true')
        parser.add_argument('--state', default=None,
                            help='state file (default: INPUT.state.jsonl)')
        parser.add_argument('--wait-seconds', type=float, default=900.0,
                            help='how long to wait for the queue to drain '
                                 'before creating a missing position')
        parser.add_argument('--limit', type=int, default=None)

    # ------------------------------------------------------------------
    def handle(self, *args, **opts):
        path = opts['input']
        state_path = opts['state'] or path + '.state.jsonl'
        if opts['v1_max_task_id'] is None:
            raise CommandError('--v1-max-task-id is required (the largest '
                               'AnalysisTask id at the cut-over, in the '
                               'cut-over record)')
        self.v1_max = opts['v1_max_task_id']
        self.inline = opts['inline']
        self.dry = opts['dry_run']
        self.wait = opts['wait_seconds']
        done = {} if self.dry else read_state(state_path)
        counts = {}
        header = None
        handled = 0
        state = None if self.dry else open(state_path, 'a', encoding='utf-8')
        try:
            with open(path, encoding='utf-8') as handle:
                for number, raw in enumerate(handle, 1):
                    raw = raw.strip()
                    if not raw:
                        continue
                    entry = json.loads(raw)
                    if 'av2_rollback_export' in entry:
                        header = entry
                        if entry['av2_rollback_export'] != FORMAT:
                            raise CommandError(
                                f'export format {entry["av2_rollback_export"]}'
                                f', this command reads {FORMAT}')
                        continue
                    if header is None:
                        raise CommandError('no av2-ops rollback-export header')
                    ident = (entry['v2_seq'], entry['v2_index'])
                    if ident in done:
                        counts['already-done'] = counts.get('already-done',
                                                            0) + 1
                        continue
                    if opts['limit'] is not None and handled >= opts['limit']:
                        break
                    handled += 1
                    outcome = self.replay(entry)
                    counts[outcome['result']] = counts.get(
                        outcome['result'], 0) + 1
                    outcome.update({'v2_seq': ident[0], 'v2_index': ident[1],
                                    'task': entry.get('task'), 'line': number})
                    self.stdout.write(json.dumps(outcome, sort_keys=True))
                    if state is not None and outcome['result'] not in (
                            'missing-position', 'error'):
                        state.write(json.dumps(outcome, sort_keys=True) + '\n')
                        state.flush()
        finally:
            if state is not None:
                state.close()
        ok = {'replayed', 'duplicate', 'already-done', 'would-replay',
              'malformed'}
        summary = {'stage': 'v2_replay', 'input': path, 'state': state_path,
                   'dry_run': self.dry, 'counts': counts,
                   'header': header}
        self.stdout.write(json.dumps(summary, sort_keys=True))
        if any(k not in ok for k in counts):
            sys.exit(1)

    # ------------------------------------------------------------------
    def _queue_open(self):
        return (IngestJob.objects.filter(state__in=['PENDING', 'PROCESSING'])
                .exists() or PropagationSeed.objects.exists())

    def _position(self, entry):
        key = entry.get('position') or ''
        pos = Position.objects.filter(key=key).first()
        if pos is not None or self.dry:
            return pos, False
        if not self.inline:
            deadline = time.monotonic() + self.wait
            while self._queue_open() and time.monotonic() < deadline:
                time.sleep(1.0)
            pos = Position.objects.filter(key=key).first()
            if pos is not None:
                return pos, False
        fen = entry.get('fen')
        if not fen:
            return None, False
        pos = ingest.get_or_create_position(fen)
        if pos.key != key:
            raise ValueError(f'FEN {fen!r} has key {pos.key}, not {key}')
        return pos, True

    def replay(self, entry):
        form = entry.get('payload')
        if not isinstance(form, dict):
            return {'result': 'malformed', 'detail': 'payload is not an object'}
        username = entry.get('account') or form.get('username') or ''
        machine = form.get('machine') or entry.get('machine') or ''
        task_id = int(entry.get('task') or 0)
        try:
            # Budget first (the clamp needs it); a v1 task has its own.
            v1_task = None
            if 0 < task_id <= self.v1_max:
                v1_task = AnalysisTask.objects.filter(id=task_id).first()
                if v1_task is None:
                    return {'result': 'error',
                            'detail': f'v1 task {task_id} does not exist'}
                budget = v1_task.budget_nodes
            else:
                request = entry.get('request') or {}
                budget = int(entry.get('budget_nodes')
                             or request.get('budget_nodes') or 0)
            if is_v1_job(form):
                payload, searched, elapsed = v1_job_payload(form, username,
                                                            machine)
            else:
                payload, searched, elapsed = job_payload(form, budget,
                                                         username, machine)
        except Malformed as error:
            # api_submit would have answered 400 and v2 should not have
            # accepted it: recorded, nothing written.
            return {'result': 'malformed', 'detail': str(error)}
        when = received_at(entry)
        engine_sha = _sha_field(form.get('engine_sha', '')
                                or entry.get('engine_sha', ''))
        net_sha = _sha_field(form.get('net_sha', '')
                             or entry.get('net_sha', ''))
        if v1_task is not None and v1_task.state == 'COMPLETED':
            return {'result': 'duplicate', 'detail': 'task already COMPLETED'}
        pos, created = self._position(entry)
        if pos is None:
            return {'result': 'missing-position' if not self.dry
                    else 'would-replay',
                    'detail': 'no such position in v1 and no FEN'}
        if self.dry:
            return {'result': 'would-replay',
                    'detail': 'v1 task' if v1_task else 'new task'}
        if v1_task is None:
            dup = AnalysisTask.objects.filter(
                position=pos, state='COMPLETED', delivered_by=username,
                machine=machine, nodes_searched=searched,
                completed=when).exists()
            if dup:
                return {'result': 'duplicate',
                        'detail': 'a row for this v2 task exists'}
        with atomic():
            if v1_task is not None:
                task = (AnalysisTask.objects.select_for_update(of=('self',))
                        .get(id=task_id))
                if task.state == 'COMPLETED':
                    return {'result': 'duplicate',
                            'detail': 'task already COMPLETED'}
            else:
                request = entry.get('request') or {}
                generation = (AnalysisTask.objects.filter(position=pos)
                              .aggregate(m=Max('generation'))['m'])
                task = AnalysisTask.objects.create(
                    position=pos, budget_nodes=budget,
                    multipv=int(request.get('multipv')
                                or entry.get('multipv') or 5),
                    generation=0 if generation is None else generation + 1,
                    source=request.get('source') or 'AUTO',
                    arm=request.get('arm') or '',
                    requested_by=request.get('account') or '',
                    background=bool(request.get('background')),
                    route=request.get('route') or '',
                    then_verify=bool(request.get('then_verify')),
                    state='LEASED', machine=machine)
            job, job_created = ingest_queue.enqueue(task, payload)
            task.state, task.machine = 'COMPLETED', machine
            task.completed = when
            task.nodes_searched = searched
            task.elapsed_seconds = elapsed
            task.delivered_by = username
            task.engine_sha = engine_sha
            task.net_sha = net_sha
            task.save(update_fields=[
                'state', 'machine', 'completed', 'delivered_by',
                'nodes_searched', 'elapsed_seconds', 'engine_sha',
                'net_sha'])
            ping = {'tasks_done': F('tasks_done') + 1, 'current_task_id': None}
            if searched > 0 and elapsed > 0:
                ping.update({'last_nps': min(round(searched / elapsed),
                                             MAX_REPORTED_NPS),
                             'nps_updated': when})
            WorkerPing.objects.filter(machine=machine,
                                      user=username).update(**ping)
            WorkerPing.objects.filter(machine=machine, user=username).filter(
                last_result_at__lt=when).update(last_result_at=when)
            WorkerPing.objects.filter(machine=machine, user=username,
                                      last_result_at__isnull=True).update(
                last_result_at=when)
        outcome = {'result': 'replayed', 'job': job.pk,
                   'v1_task': task.pk, 'new_task': v1_task is None,
                   'position_created': created,
                   'job_created': job_created}
        if self.inline:
            summary, error = ingest_queue.process_job(job)
            outcome['applied'] = error is None
            if error is not None:
                outcome['apply_error'] = error
        return outcome
