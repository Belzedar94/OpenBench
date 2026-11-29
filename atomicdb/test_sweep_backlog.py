"""The sweep timer never inherits more than an hour (28/29-Nov-2026).

The loop of production: a ``--keys`` backfill held the sweep lock for four
and a half hours, every timer run found it held and wrote no event, and the
first run that got the lock sized its rotation slice and its recent window
from the last event with cursors, 4.5 hours back.  It ran past systemd's 20
minutes and was killed, writing nothing again, so each run after it inherited
more, up to a day's slice, which the statement timeout cancelled every time.

Here the same sequence: lock held, then a run that times out, then a run
that works.  The slice of every run stays within an hour's share, and the run
after a failure starts from the failure, not from the last finished run.
"""

import math
from datetime import timedelta
from io import StringIO
from types import SimpleNamespace
from unittest import mock

from django.core.management import call_command
from django.db import OperationalError
from django.utils import timezone

from .management.commands import sweep_stale_backed as sweep
from .models import AnalysisTask, DBEvent, IngestJob, Position
from .testing import TestCase

# The production table on 29-Nov: 8.39 million blocks.
BLOCKS = 8_389_837
ROTATION_DAYS = 7.0


def _hour_share():
    return math.ceil(BLOCKS * sweep.MAX_RUN_BACKLOG_SECONDS
                     / (ROTATION_DAYS * 86_400))


def _events():
    return list(DBEvent.objects.filter(kind=sweep.SWEEP_EVENT).order_by('id'))


def _last_finished(ago, rotation=4_755_402):
    """The last run that wrote cursors, ``ago`` back."""
    event = DBEvent.objects.create(kind=sweep.SWEEP_EVENT, payload={
        'mode': 'scheduled', 'pending': ['p' * 64],
        'cursors': {'rotation': rotation, 'rotation_unit': 'block',
                    'recent_until': (timezone.now() - ago).isoformat(),
                    'guard_event': None}})
    DBEvent.objects.filter(pk=event.pk).update(ts=timezone.now() - ago)
    return event


def _run(*args, lock=True, rotation_error=None):
    """One timer run on a table of BLOCKS blocks, as on PostgreSQL.

    ``lock=False``: another sweep holds the advisory lock.  ``rotation_error``:
    the block scan fails with it (the statement timeout).  Returns the
    rotation slice the run asked for, or None.
    """
    asked = {}

    def read_only(function, *rest):
        if rotation_error is not None:
            raise rotation_error
        return []

    real_rotation = sweep.Command._rotation

    def rotation(self, opts, last, summary):
        keys = real_rotation(self, opts, last, summary)
        asked.update(summary['rotation'])
        return keys

    with mock.patch.object(sweep, 'connection',
                           SimpleNamespace(vendor='postgresql')), \
            mock.patch.object(sweep.Command, '_postgres_session',
                              return_value={'statement_timeout': '0'}), \
            mock.patch.object(sweep.Command, '_restore_session'), \
            mock.patch.object(sweep.Command, '_advisory',
                              side_effect=lambda name: lock), \
            mock.patch.object(sweep.Command, '_table_extent',
                              return_value=('block', BLOCKS)), \
            mock.patch.object(sweep.Command, '_read_only',
                              side_effect=read_only), \
            mock.patch.object(sweep.Command, '_rotation', rotation), \
            mock.patch.object(sweep.Command, '_check', return_value={}), \
            mock.patch.object(sweep.Command, '_check_closures',
                              return_value={}):
        call_command('sweep_stale_backed', '--settle-seconds', '0',
                     '--no-spine', '--no-guards', *args,
                     stdout=StringIO(), stderr=StringIO())
    return asked or None


class BacklogTests(TestCase):

    def test_the_lock_starvation_loop_is_broken(self):
        # 09:36: the last run that finished.
        _last_finished(timedelta(hours=4, minutes=31))
        before = len(_events())

        # Until 14:07 the backfill holds the lock: each timer run carries
        # the position forward instead of leaving the next one the backlog.
        for _ in range(3):
            self.assertIsNone(_run(lock=False))
        skipped = _events()[before:]
        self.assertEqual(len(skipped), 3)
        for event in skipped:
            self.assertEqual(event.payload['skipped'], 'lock')
            self.assertEqual(event.payload['cursors']['rotation'], 4_755_402)
            self.assertEqual(event.payload['pending'], ['p' * 64])

        # 14:07: the lock is free.  The slice follows from the last skip,
        # seconds ago, not from 09:36.
        first = _run()
        self.assertEqual(first['from'], 4_755_402)
        self.assertLessEqual(first['to'] - first['from'], _hour_share())

        # A run that the statement timeout cancels still leaves its time.
        DBEvent.objects.filter(pk=_events()[-1].pk).update(
            ts=timezone.now() - timedelta(hours=3))
        cursor = _events()[-1].payload['cursors']['rotation']
        with self.assertRaises(OperationalError):
            _run(rotation_error=OperationalError(
                'canceling statement due to statement timeout'))
        failed = _events()[-1]
        self.assertEqual(failed.payload['skipped'], 'OperationalError')
        self.assertEqual(failed.payload['cursors']['rotation'], cursor)

        # And the run after it is small again, from where the failure was.
        after = _run()
        self.assertEqual(after['from'], cursor)
        self.assertLessEqual(after['to'] - after['from'],
                             math.ceil(BLOCKS * 120 / (ROTATION_DAYS * 86_400)))

    def test_a_backlog_older_than_an_hour_is_capped(self):
        # Without the carry (an old event, nothing since), the slice and the
        # recent window are an hour, not the 20 hours that went by.
        _last_finished(timedelta(hours=20), rotation=0)
        old, fresh = (timezone.now() - timedelta(hours=3),
                      timezone.now() - timedelta(minutes=30))
        for name, created in (('OLD', old), ('FRESH', fresh)):
            position = Position.objects.create(
                key=(name * 64)[:64].lower().replace('o', 'a'),
                fen='4k3/8/8/8/8/8/8/4K3 w - - 0 1')
            task = AnalysisTask.objects.create(
                position=position, generation=0, budget_nodes=128_000_000)
            job = IngestJob.objects.create(task=task, position=position,
                                           payload={},
                                           state=IngestJob.JState.DONE)
            IngestJob.objects.filter(pk=job.pk).update(created=created)

        asked = _run('--recent-depth', '0')

        self.assertEqual(asked['to'] - asked['from'], _hour_share())
        self.assertEqual(_events()[-1].payload['recent']['jobs'], 1)

    def test_a_run_with_keys_or_a_dry_run_carries_nothing(self):
        _last_finished(timedelta(minutes=30))
        before = len(_events())

        _run('--keys', 'a' * 64, lock=False)
        _run('--dry-run', lock=False)

        self.assertEqual(len(_events()), before)

    def test_the_first_run_ever_has_nothing_to_carry(self):
        _run(lock=False)

        self.assertEqual(_events(), [])

    def test_sigterm_carries_the_position_and_ends_the_run(self):
        _last_finished(timedelta(minutes=30))

        with self.assertRaises(sweep._Terminated):
            _run(rotation_error=sweep._Terminated())

        self.assertEqual(_events()[-1].payload['skipped'], '_Terminated')
