"""Los agregados caros no se pueden volver a apilar (30-nov-2026).

Esa manana 28 copias del mismo agregado de portada corrieron a la vez sobre
``atomicdb_position``, de 20 a 108 minutos cada una.  Lo que fijan estos
tests:

* un medidor por nombre en toda la base, y quien no coge el turno no espera
  ni consulta: sirve lo que hubiera (§ bounded.single_flight);
* cada sentencia lleva plazo, y el plazo no se queda puesto despues;
* el calentador renueva lo que puede aunque una entrada falle o la este
  midiendo otro;
* los contadores del arbol salen de la captura horaria aunque sea vieja, sin
  barrer la tabla;
* una captura horaria no arranca encima de la anterior.

Los de Postgres se saltan en SQLite: alli no hay ni cerrojos consultivos ni
``statement_timeout``, ni hace falta (un solo proceso).
"""

from contextlib import contextmanager
from datetime import timedelta
from io import StringIO
from unittest import mock, skipUnless

from django.conf import settings
from django.core.cache import cache
from django.core.management import call_command
from django.db import OperationalError, connections
from django.test import override_settings
from django.test.utils import CaptureQueriesContext
from django.utils import timezone

from . import bounded, metrics
from .management.commands import capture_atomicdb_progress as capture
from .models import Position, ProgressSnapshot
from .test_home_performance import CACHE_FOR_TESTS, populate_home
from .testing import TestCase


def _connection():
    return connections[settings.ATOMICDB_DATABASE_ALIAS]


def _on_postgres():
    return _connection().vendor == 'postgresql'


@contextmanager
def _busy(name, *, timeout_ms, wait=False):
    """Otro proceso tiene el turno de ``name``."""
    raise bounded.Busy(name)
    yield  # pragma: no cover


def _busy_only(names):
    """Ocupadas ``names``; las demas se miden con normalidad."""
    real = bounded.single_flight

    @contextmanager
    def fake(name, *, timeout_ms, wait=False):
        if name in names:
            raise bounded.Busy(name)
        with real(name, timeout_ms=timeout_ms, wait=wait):
            yield
    return fake


class LockIdTests(TestCase):

    def test_the_id_is_a_stable_int4(self):
        value = bounded.lock_id(metrics.PUBLIC_COUNTERS_KEY)

        self.assertEqual(value, bounded.lock_id(metrics.PUBLIC_COUNTERS_KEY))
        self.assertGreaterEqual(value, -(1 << 31))
        self.assertLess(value, 1 << 31)
        self.assertNotEqual(value, bounded.lock_id(metrics.ATTRIBUTION_KEY))


@override_settings(CACHES=CACHE_FOR_TESTS)
class SharedSnapshotSingleFlightTests(TestCase):

    def setUp(self):
        cache.clear()
        metrics.reset_public_snapshot()
        self.now = timezone.now()
        populate_home(self.now)

    def test_the_warm_keeps_going_past_an_entry_measured_elsewhere(self):
        """La que mide otro se salta; las demas se publican igual."""
        with mock.patch.object(bounded, 'single_flight',
                               _busy_only({metrics.ATTRIBUTION_KEY})):
            keys = metrics.refresh_public_snapshot(now=self.now)

        self.assertNotIn(metrics.ATTRIBUTION_KEY, keys)
        self.assertIsNone(cache.get(metrics.ATTRIBUTION_KEY))
        for key in (metrics.PUBLIC_COUNTERS_KEY, metrics.PUBLIC_ACTIVITY_KEY,
                    metrics.CAMPAIGN_PROGRESS_KEY):
            self.assertIn(key, keys)
            self.assertIsNotNone(cache.get(key))

    def test_a_failing_entry_does_not_cost_the_others(self):
        """Revienta una: las de detras se publican y luego se avisa."""
        def boom(_now):
            raise RuntimeError('canceling statement due to statement timeout')

        with mock.patch.object(metrics, '_measure_tree_totals', boom), \
                self.assertLogs('atomicdb.metrics', level='ERROR'), \
                self.assertRaisesRegex(RuntimeError, '1 of 5 entries failed'):
            metrics.refresh_public_snapshot(now=self.now)

        self.assertIsNone(cache.get(metrics.PUBLIC_COUNTERS_KEY))
        self.assertIsNotNone(cache.get(metrics.PUBLIC_ACTIVITY_KEY))
        self.assertIsNotNone(cache.get(metrics.ATTRIBUTION_KEY))

    def test_a_stale_entry_measured_elsewhere_is_served_untouched(self):
        """Vieja, y el turno en otro proceso: se sirve lo viejo, sin errores."""
        metrics.refresh_public_snapshot(now=self.now)
        stale = self.now + timedelta(seconds=metrics.PUBLIC_FRESH_SECONDS + 1)
        jobs = []

        with mock.patch.object(metrics, 'REVALIDATE_EXECUTOR',
                               lambda work, name: jobs.append(work)), \
                mock.patch.object(bounded, 'single_flight', _busy):
            activity = metrics.activity_totals(now=stale)
            self.assertEqual(len(jobs), 1)
            with self.assertLogs('atomicdb.metrics', level='INFO') as logs:
                jobs[0]()

        self.assertEqual(activity['measured_at'], self.now)
        self.assertEqual(cache.get(metrics.PUBLIC_ACTIVITY_KEY)['measured_at'],
                         self.now)
        self.assertTrue(all(r.levelname == 'INFO' for r in logs.records))
        # Y el turno local se suelta: el proximo lector puede volver a pedir.
        self.assertIsNone(cache.get(metrics.PUBLIC_ACTIVITY_KEY + '.lock'))

    def test_an_absent_entry_measured_elsewhere_falls_back_to_the_capture(self):
        connection = _connection()

        with mock.patch.object(bounded, 'single_flight', _busy), \
                CaptureQueriesContext(connection) as captured:
            totals = metrics.tree_totals(now=self.now)

        snapshot = ProgressSnapshot.objects.order_by('-bucket_start').first()
        self.assertEqual(totals['total'], snapshot.positions_total)
        self.assertTrue(totals['from_snapshot'])
        statements = ' '.join(q['sql'].upper() for q in captured)
        self.assertNotIn('"ATOMICDB_POSITION"', statements)

    def test_with_nothing_to_serve_it_waits_for_the_measurer(self):
        """Ausente, sin respaldo y el turno en otro: se le espera, no se duplica."""
        published = {'analyses': 7, 'requested': 0, 'closed_24h': 1,
                     'nodes_24h': 2, 'measured_at': self.now}

        @contextmanager
        def leader(name, *, timeout_ms, wait=False):
            if not wait:
                raise bounded.Busy(name)
            # Mientras se esperaba, el que tenia el turno publico.
            cache.set(name, published, 60)
            yield

        def must_not_measure(_now):
            raise AssertionError('measured the same thing twice')

        with mock.patch.object(bounded, 'single_flight', leader), \
                mock.patch.object(metrics, '_measure_activity',
                                  must_not_measure):
            activity = metrics.activity_totals(now=self.now)

        self.assertEqual(activity, published)

    def test_an_old_capture_is_served_instead_of_sweeping_the_table(self):
        """Captura de hace cinco horas: se sirve con su hora, sin barrer."""
        snapshot = ProgressSnapshot.objects.order_by('-bucket_start').first()
        later = snapshot.bucket_start + timedelta(hours=5)

        with mock.patch.object(Position.objects, 'aggregate',
                               side_effect=AssertionError('swept')), \
                self.assertLogs('atomicdb.metrics', level='WARNING'):
            totals = metrics._measure_tree_totals(later)

        self.assertTrue(totals['from_snapshot'])
        self.assertEqual(totals['total'], snapshot.positions_total)
        self.assertEqual(totals['bucket_start'], snapshot.bucket_start)


class CaptureSingleFlightTests(TestCase):

    def test_a_capture_does_not_start_on_top_of_the_previous_one(self):
        out = StringIO()

        with mock.patch.object(bounded, 'single_flight', _busy), \
                mock.patch.object(capture.roots, 'capture',
                                  side_effect=AssertionError('walked')):
            call_command('capture_atomicdb_progress', stdout=out)

        self.assertIn('another capture is still running', out.getvalue())
        self.assertFalse(ProgressSnapshot.objects.exists())

    def test_the_capture_takes_its_own_turn(self):
        names = []
        real = bounded.single_flight

        @contextmanager
        def spy(name, *, timeout_ms, wait=False):
            names.append((name, timeout_ms))
            with real(name, timeout_ms=timeout_ms, wait=wait):
                yield

        with mock.patch.object(bounded, 'single_flight', spy):
            capture.capture_progress(now=timezone.now(), full=False)

        self.assertEqual(names, [(capture.CAPTURE_LOCK,
                                  capture.CAPTURE_STATEMENT_TIMEOUT_MS)])
        self.assertLess(capture.CAPTURE_STATEMENT_TIMEOUT_MS, 60 * 60 * 1000)


@skipUnless(_on_postgres(), 'advisory locks and statement_timeout are '
                            'PostgreSQL features')
class PostgresSingleFlightTests(TestCase):
    """Contra un Postgres de verdad: el cerrojo y el plazo los pone el servidor."""

    def _show_timeout(self):
        with _connection().cursor() as cursor:
            cursor.execute("SELECT current_setting('statement_timeout')")
            return cursor.fetchone()[0]

    def test_a_second_session_gets_busy_without_waiting(self):
        other = _connection().copy()
        try:
            with other.cursor() as cursor:
                cursor.execute('SELECT pg_advisory_lock(%s, %s)',
                               [bounded.LOCK_NAMESPACE,
                                bounded.lock_id('test.counter')])
            with self.assertRaises(bounded.Busy):
                with bounded.single_flight('test.counter', timeout_ms=5_000):
                    self.fail('ran while another session held the turn')
            # Otro nombre es otro turno.
            with bounded.single_flight('test.other', timeout_ms=5_000):
                pass
        finally:
            other.close()
        # Con la otra sesion cerrada, el turno vuelve a estar libre.
        with bounded.single_flight('test.counter', timeout_ms=5_000):
            pass

    def test_a_statement_past_its_deadline_fails(self):
        before = self._show_timeout()

        with self.assertRaises(OperationalError):
            with bounded.single_flight('test.slow', timeout_ms=200):
                with _connection().cursor() as cursor:
                    cursor.execute('SELECT pg_sleep(5)')

        # El plazo no se queda puesto y la conexion sigue sirviendo.
        self.assertEqual(self._show_timeout(), before)

    def test_the_deadline_applies_inside_and_is_restored_after(self):
        before = self._show_timeout()

        with bounded.single_flight('test.inside', timeout_ms=1_234):
            self.assertEqual(self._show_timeout(), '1234ms')

        self.assertEqual(self._show_timeout(), before)

    def test_waiting_is_bounded_by_the_same_deadline(self):
        other = _connection().copy()
        try:
            with other.cursor() as cursor:
                cursor.execute('SELECT pg_advisory_lock(%s, %s)',
                               [bounded.LOCK_NAMESPACE,
                                bounded.lock_id('test.wait')])
            with self.assertRaises(OperationalError):
                with bounded.single_flight('test.wait', timeout_ms=300,
                                           wait=True):
                    self.fail('ran while another session held the turn')
        finally:
            other.close()
