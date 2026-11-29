"""Inputs an entry needs from v1's other models, and the writes it hands back.

v2's writer gets *prepared* inputs (plan 3.1): whatever lives outside the
graph is read before the batch.  In the shim the same happens per call:
``PREPARE[v1_name](args, kwargs, alias)`` returns a JSON-able dict that the
entry reads as ``ctx.extra.prepared``.  Preparers only read; they must not
write (a v1 helper that leaves a receipt is called back as a follow-up
instead, when the entry decides v1 would have called it).

The ``apply_*`` functions are the follow-up calls entries ask for
(``$calls``) to write models the rules port does not own, exactly as v1
writes them.
"""

from django.utils import timezone


def _quality_arm(args, kwargs, alias):
    """What the ascent's purchases read (BKD-11): the quality arm's hourly
    rate, tasks it created in the window, PENDING tasks, its cap."""
    from .. import ingest
    from ..models import AnalysisTask
    tasks = AnalysisTask.objects.using(alias)
    arm = ingest.QUALITY_ARM
    rate = ingest.arm_rate(arm)
    made = (tasks.filter(arm=arm, created__gte=timezone.now() - ingest.ARM_RATE_WINDOW).count()
            if rate > 0 else 0)
    return {'quality': {'arm': arm, 'rate': rate, 'made': made,
                        'pending': tasks.filter(state='PENDING', arm=arm).count(),
                        'cap': ingest.QUALITY_QUEUE_CAP},
            # Inside `carried_cuts()` v1 hands the guard's frontiers to the
            # caller (BKD-9.2, not ported).
            'carrying': ingest._carried.get() is not None}


PREPARE = {
    'ingest.backup_backed_evals': _quality_arm,
}


def apply_purchase(child_key, generation, budget):
    """One purchase of the quality arm, as ``ingest._queue_quality_convergence``
    and ``_queue_cycle_disambiguation`` write it: create the task, or raise a
    PENDING one with a smaller budget (compare-and-set on the old budget)."""
    from .. import ingest
    from ..database import current_alias
    from ..models import AnalysisTask, Position
    alias = current_alias()
    child = Position.objects.using(alias).get(pk=child_key)
    task, created = AnalysisTask.objects.using(alias).get_or_create(
        position=child, generation=generation,
        defaults={'budget_nodes': budget,
                  'multipv': ingest.multipv_for(child.visits, budget),
                  'source': AnalysisTask.Source.FILL,
                  'arm': ingest.QUALITY_ARM})
    if not created and task.state == 'PENDING' and task.budget_nodes < budget:
        AnalysisTask.objects.using(alias).filter(
            id=task.id, state='PENDING', budget_nodes=task.budget_nodes).update(
                budget_nodes=budget, source=AnalysisTask.Source.FILL,
                arm=ingest.QUALITY_ARM)


def arm_rate_receipt(arm, rate, made):
    """The receipt a full arm leaves (``ingest._arm_rate_receipt``)."""
    from .. import ingest
    ingest._arm_rate_receipt(arm, rate, made)


def write_proof_nodes(writes, alias):
    """The ``ProofNode`` rows ``proof.refresh_proof_numbers`` created or changed,
    keyed by (campaign, position) as v1 keeps them."""
    from ..models import ProofNode
    for row in writes.get('atomicdb_proofnode', []):
        ProofNode.objects.using(alias).update_or_create(
            campaign_id=row['campaign_id'], position_id=row['position_id'],
            defaults={'pn': row['pn'], 'dn': row['dn'],
                      'expanded_in_proof': row['expanded_in_proof'],
                      'selected_child': row['selected_child']})


# Per-entry write-back of ``writes`` (rows outside the graph).
WRITEBACK = {
    'proof.refresh_proof_numbers': write_proof_nodes,
}


TIME_FIELDS = ('created', 'requested_at', 'leased_at', 'lease_heartbeat_at', 'completed')


def _ms(value):
    return None if value is None else int(value.timestamp() * 1000)


def _from_ms(value):
    import datetime
    if value is None:
        return None
    return datetime.datetime.fromtimestamp(value / 1000, tz=datetime.timezone.utc)


def _queue(args, kwargs, alias):
    """What a queue input reads (``av2-queue``): every ``AnalysisTask`` with
    its times in epoch ms, the stored priorities (the queue orders by them,
    D5 off for the exact port), and the call's ``now``."""
    from ..models import AnalysisTask, Position
    tasks = []
    for row in AnalysisTask.objects.using(alias).order_by('id').values():
        for name in TIME_FIELDS:
            row[name] = _ms(row[name])
        tasks.append(row)
    priority = dict(Position.objects.using(alias).values_list('key', 'priority'))
    from .. import ingest
    arm_rates = {arm: ingest.arm_rate(arm) for arm in ingest.ARM_RATE_SETTING}
    return {'now_ms': _ms(timezone.now()), 'tasks': tasks, 'priority': priority,
            'arm_rates': arm_rates}


PREPARE['ingest.request_analysis'] = _queue


def write_tasks(writes, alias):
    """Task rows a queue input changed (``av2-queue`` deltas): an id v1 has is
    updated, a new one is created (Django assigns the id), a dropped one is
    deleted."""
    from ..models import AnalysisTask
    out = writes.get('$tasks') or {}
    existing = set(AnalysisTask.objects.using(alias).values_list('id', flat=True))
    new_ids = {}
    for row in out.get('tasks', []):
        row = dict(row)
        task_id = row.pop('id')
        for name in TIME_FIELDS:
            row[name] = _from_ms(row[name])
        if task_id in existing:
            AnalysisTask.objects.using(alias).filter(id=task_id).update(**row)
        elif task_id in new_ids:
            AnalysisTask.objects.using(alias).filter(id=new_ids[task_id]).update(**row)
        else:
            new_ids[task_id] = AnalysisTask.objects.using(alias).create(**row).id
    for task_id in out.get('dropped', []):
        AnalysisTask.objects.using(alias).filter(id=new_ids.get(task_id, task_id)).delete()
    # Solve tasks (the debt arm): new rows created, known ones updated.
    from ..models import SolveTask
    solve_ids = set(SolveTask.objects.using(alias).values_list('id', flat=True))
    for row in out.get('solves', []):
        row = dict(row)
        solve_id = row.pop('id')
        for name in ('created', 'leased_at', 'lease_heartbeat_at', 'completed'):
            row[name] = _from_ms(row[name])
        if solve_id in solve_ids:
            SolveTask.objects.using(alias).filter(id=solve_id).update(**row)
        else:
            SolveTask.objects.using(alias).create(**row)
    # Tombstones (PRI-1.7): v1 marks them with ``priority = DEAD``.
    tombstones = out.get('tombstones') or []
    if tombstones:
        from .. import ingest
        from ..models import Position
        Position.objects.using(alias).filter(key__in=tombstones).update(priority=ingest.DEAD)
    TASK_IDS.clear()
    TASK_IDS.update(new_ids)


# v2 task id -> Django id of the tasks the last write-back created; a result
# naming a task ({"$task": id}) is decoded through it.
TASK_IDS = {}


WRITEBACK['ingest.request_analysis'] = write_tasks


def _coverage(args, kwargs, alias):
    """The queue, plus v1's scan order for the coverage arm (``-updated``)."""
    from ..models import Position
    out = _queue(args, kwargs, alias)
    out['updated_order'] = list(Position.objects.using(alias).order_by('-updated').values_list('key', flat=True))
    return out


def _solves(args, kwargs, alias):
    """The queue plus every ``SolveTask`` (times in epoch ms; no certificates)."""
    from ..models import SolveTask
    out = _queue(args, kwargs, alias)
    rows = []
    for row in SolveTask.objects.using(alias).order_by('id').values(
            'id', 'position_id', 'campaign_id', 'goal', 'budget_stage', 'budget_nodes', 'state',
            'machine', 'leased_at', 'lease_heartbeat_at', 'lease_token', 'lease_session', 'attempts',
            'outcome', 'verified', 'reject_reason', 'searched_nodes', 'elapsed_seconds',
            'solver_build', 'arm', 'created', 'completed'):
        for name in ('created', 'leased_at', 'lease_heartbeat_at', 'completed'):
            row[name] = _ms(row[name])
        rows.append(row)
    out['solves'] = rows
    return out


def _v1(fn):
    """The v1 function behind an intercept wrapper (a preparer's own reads
    are not the test's calls)."""
    return getattr(fn, '__av2_original__', fn)


def _priorities(args, kwargs, alias):
    """What ``refresh_priorities_v1`` reads besides the graph: the stored
    priorities (tombstones), the ACTIVE campaigns' votes, the root key, and
    how old the pass cache is (seconds, or None)."""
    import time
    from .. import ingest
    from ..models import Campaign, Position
    cached = ingest._priority_refresh_cache.get('at')
    return {
        'priority': dict(Position.objects.using(alias).values_list('key', 'priority')),
        'votes': {str(k): v for k, v in Campaign.objects.using(alias)
                  .filter(state=Campaign.CState.ACTIVE).values_list('id', 'votes')},
        'root': _v1(ingest.root_key)(),
        'cache_age': (time.monotonic() - cached) if cached else None,
        'started': time.monotonic(),
    }


def write_priorities(writes, alias):
    """The changed priorities (bulk, as v1 writes them) and v1's bookkeeping
    of a full pass: the refresh cache and ``_record_pass``."""
    from .. import ingest
    from ..models import Position
    out = writes.get('$priorities')
    if out is None:
        return
    for key, prio in out['changed'].items():
        Position.objects.using(alias).filter(key=key).update(priority=prio)
    started = _PRIORITY_STARTED.pop() if _PRIORITY_STARTED else None
    import time
    ingest._priority_refresh_cache['at'] = started if started is not None else time.monotonic()
    _v1(ingest._record_pass)('full', out['scored'], started or time.monotonic(),
                             delivered_at=timezone.now())


# The monotonic start the preparer took, for the write-back's bookkeeping.
_PRIORITY_STARTED = []


def _priorities_prepared(args, kwargs, alias):
    out = _priorities(args, kwargs, alias)
    _PRIORITY_STARTED[:] = [out.pop('started')]
    return out


PREPARE['ingest.refresh_priorities'] = _priorities_prepared
WRITEBACK['ingest.refresh_priorities'] = write_priorities


for _name in ('ingest.next_tasks', 'ingest.enqueue_coverage_completion', 'ingest.enqueue_engine_debt'):
    WRITEBACK[_name] = write_tasks
PREPARE['ingest.next_tasks'] = _queue
PREPARE['ingest.enqueue_coverage_completion'] = _coverage
PREPARE['ingest.enqueue_engine_debt'] = _solves

PREPARE['ingest.request_subtree'] = _queue
WRITEBACK['ingest.request_subtree'] = write_tasks

for _name in ('idle_repair.queue_from_landing', 'autosolve.queue_from_landing'):
    PREPARE[_name] = _solves
    WRITEBACK[_name] = write_tasks



def _backlog(args, kwargs, alias):
    """The queue plus every ``BacklogItem`` and ``BacklogSubscription`` (times
    in epoch ms), and the subscribers whose account is active (top-up)."""
    from django.contrib.auth import get_user_model
    from ..models import BacklogItem, BacklogSubscription
    out = _queue(args, kwargs, alias)
    items = []
    for row in BacklogItem.objects.using(alias).order_by('id').values(
            'id', 'backlog', 'position_key', 'state', 'reason', 'adopted_by',
            'adopted_at', 'task_id', 'added'):
        row['adopted_at'], row['added'] = _ms(row['adopted_at']), _ms(row['added'])
        items.append(row)
    subs = []
    for row in BacklogSubscription.objects.using(alias).order_by('id').values(
            'id', 'username', 'backlog', 'batch_size', 'active', 'created',
            'checked_at', 'last_status', 'adopted_total'):
        row['created'], row['checked_at'] = _ms(row['created']), _ms(row['checked_at'])
        subs.append(row)
    names = {s['username'] for s in subs}
    out['backlog_items'] = items
    # v1 counts the legal moves of the FEN (`lines_short`); v2's graph
    # env counts edges, which an unexpanded position has none of.
    from .. import logic
    from ..models import Position
    keys = {row['position_key'] for row in items}
    legal_moves = _v1(logic.legal_moves)
    out['legal_counts'] = {key: len(legal_moves(fen)) for key, fen in
                           Position.objects.using(alias).filter(key__in=keys).values_list('key', 'fen')}
    out['backlog_subs'] = subs
    out['active_accounts'] = sorted(get_user_model().objects.using(alias).filter(
        username__in=names, is_active=True).values_list('username', flat=True))
    return out


def write_backlog(writes, alias):
    """Tasks first (``write_tasks``: new ids into ``TASK_IDS``), then the
    backlog rows the call changed, and the counts cache v1 clears."""
    from ..models import BacklogItem, BacklogSubscription
    write_tasks(writes, alias)
    out = writes.get('$backlog') or {}
    known = set(BacklogItem.objects.using(alias).values_list('id', flat=True))
    for row in out.get('items', []):
        row = dict(row)
        item_id = row.pop('id')
        row['adopted_at'], row['added'] = _from_ms(row['adopted_at']), _from_ms(row['added'])
        if row.get('task_id') is not None:
            row['task_id'] = TASK_IDS.get(row['task_id'], row['task_id'])
        if item_id in known:
            BacklogItem.objects.using(alias).filter(id=item_id).update(**row)
        else:
            BacklogItem.objects.using(alias).create(**row)
    known = set(BacklogSubscription.objects.using(alias).values_list('id', flat=True))
    for row in out.get('subs', []):
        row = dict(row)
        sub_id = row.pop('id')
        row['created'], row['checked_at'] = _from_ms(row['created']), _from_ms(row['checked_at'])
        if sub_id in known:
            BacklogSubscription.objects.using(alias).filter(id=sub_id).update(**row)
        else:
            BacklogSubscription.objects.using(alias).create(**row)
    if out.get('clear_counts'):
        from django.core.cache import cache
        from .. import backlog
        cache.delete(backlog.COUNTS_CACHE_KEY)


for _name in ('backlog.load_keys', 'backlog.adopt', 'backlog.subscribe', 'backlog.unsubscribe',
              'backlog.top_up'):
    PREPARE[_name] = _backlog
    WRITEBACK[_name] = write_backlog
# ---------------------------------------------------------------- landing
#
# Stage (a), ``ingest.ingest_analysis`` (``crates/av2-shim/src/landing.rs``):
# what v1 prepares before its transaction, prepared by v1's own code, so a v1
# test through the shim lands with v1's verdicts (wall clock and all) instead
# of v2's step budget; the inline climb's producers (Q-8.23) get the queue.
# ``ingest_queue.apply_job`` on an ``IngestJob`` row runs on v1: its job
# lifecycle (DONE, absorption, notices) is the v2 writer's.

def _mate_proofs_json(prepared):
    """v1's ``mate_proofs`` dict (``{index: (winner_white, pv_rest, verdict,
    worst_run_or_slack)}``) in the JSON form the shim reads."""
    return {str(index): [bool(t[0]), list(t[1]), t[2], t[3] if len(t) > 3 else None]
            for index, t in prepared.items()}


def _tb_line_ends(fen, lines, prepared):
    """What the server's tables say of the end of each `TB_LINE` (MPV-5.4
    re-checks it): `{key: status}`, the shim has no tables of its own."""
    from .. import ingest, logic
    out = {}
    for index, t in prepared.items():
        if len(t) < 3 or t[2] != 'TB_LINE' or index >= len(lines):
            continue
        move = lines[index].get('move')
        fens = _v1(logic.walk_pv)(fen, [move] + list(t[1]))
        if not fens:
            continue
        end = fens[-1]
        wdl = _v1(ingest.server_tables_wdl)(end)
        if wdl is not None:
            out[_v1(logic.key_of)(end)] = _v1(logic.wdl_to_status)(int(wdl), end.split()[1] == 'w')
    return out


def _now_iso():
    return timezone.now().isoformat()


def _arg(args, kwargs, index, name, default=None):
    return args[index] if len(args) > index else kwargs.get(name, default)


def _landing_ingest_analysis(args, kwargs, alias):
    """``ingest_analysis`` prepares the mate proofs itself when the caller
    passed none (and the position is open); the ends of its TB lines are
    probed either way."""
    from .. import ingest, score_bands
    from ..models import Position
    out = {'now': _now_iso()}
    if _arg(args, kwargs, 6, 'defer_propagation') is None:
        # The inline climb runs the producers riding on the landing (Q-8.23):
        # the queue, its solve tasks and the stored priorities.
        out.update(_solves(args, kwargs, alias))
    key = _arg(args, kwargs, 0, 'position_key')
    key = getattr(key, 'pk', key)
    snapshot = Position.objects.using(alias).only('fen', 'status').filter(key=key).first()
    if snapshot is None:
        return out
    lines = score_bands.normalize_lines(_arg(args, kwargs, 1, 'lines') or [],
                                        snapshot.fen.split()[1] == 'w')
    given = _arg(args, kwargs, 4, 'mate_proofs')
    if given is not None:
        out['tb_line_ends'] = _tb_line_ends(snapshot.fen, lines, given)
        return out
    if snapshot.status != 'UNKNOWN':
        return out
    prepared = _v1(ingest.prepare_mate_proofs)(snapshot.fen, lines)
    out['mate_proofs'] = _mate_proofs_json(prepared)
    out['tb_line_ends'] = _tb_line_ends(snapshot.fen, lines, prepared)
    return out

def write_landing(writes, alias):
    """A landing's rows outside the graph: the queue's (`write_tasks`) and
    any other table (the deferred climb's `PropagationSeed`)."""
    from .bridge import _write_table
    if '$tasks' in writes:
        write_tasks(writes, alias)
    for table, rows in writes.items():
        if not table.startswith('$'):
            _write_table(table, rows, alias)


WRITEBACK['ingest.ingest_analysis'] = write_landing
PREPARE['ingest.ingest_analysis'] = _landing_ingest_analysis
