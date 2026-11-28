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
                        'cap': ingest.QUALITY_QUEUE_CAP}}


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
    return {'now_ms': _ms(timezone.now()), 'tasks': tasks, 'priority': priority}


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


WRITEBACK['ingest.request_analysis'] = write_tasks
