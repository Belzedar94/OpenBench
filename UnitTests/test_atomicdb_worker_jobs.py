"""``--jobs``: one worker, several engines, one honest thread budget.

The server's half (a slot is a machine name, the cap is per machine) is in
atomicdb-v2/crates/av2-queue/tests/lease.rs.
"""

import importlib.util
import pathlib
import unittest

_SPEC = importlib.util.spec_from_file_location(
    'atomicdb_worker_under_test',
    pathlib.Path(__file__).resolve().parent.parent / 'Client'
    / 'atomicdb_worker.py')
worker = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(worker)


class ThreadBudgetTests(unittest.TestCase):
    """-T is a promise about the whole machine, not a per-engine setting."""

    def test_the_budget_is_split_never_multiplied(self):
        for total in (1, 2, 4, 8, 16, 24, 64):
            for jobs in (1, 2, 3, 8, 100):
                for solve in (False, True):
                    got, per_slot, solver = worker.plan_threads(total, jobs,
                                                                solve)
                    self.assertEqual(len(per_slot), got)
                    self.assertTrue(all(n >= 1 for n in per_slot))
                    self.assertLessEqual(
                        sum(per_slot) + solver, max(total, solver + 1),
                        f'-T {total} --jobs {jobs} solve={solve} would use '
                        'more than promised')

    def test_every_promised_core_is_actually_spent(self):
        """The reason the split returns a list instead of one number.

        A flat ``available // jobs`` is tidy and quietly idles up to jobs-1
        cores: -T 24 --jobs 6 --solve would run six engines of three and leave
        five of the twenty-four doing nothing, which is exactly what this flag
        exists to stop.
        """
        for total in (2, 4, 7, 8, 16, 24, 25, 64):
            for jobs in (1, 2, 3, 5, 6, 8):
                for solve in (False, True):
                    got, per_slot, solver = worker.plan_threads(total, jobs,
                                                                solve)
                    self.assertEqual(sum(per_slot), max(1, total - solver),
                                     f'-T {total} --jobs {jobs} solve={solve} '
                                     f'left cores idle: {per_slot}')
                    self.assertLessEqual(max(per_slot) - min(per_slot), 1,
                                         'the remainder must be spread evenly')

    def test_the_awkward_case_from_the_docstring(self):
        jobs, per_slot, solver = worker.plan_threads(24, 6, solve=True)
        self.assertEqual(jobs, 6)
        self.assertEqual(sum(per_slot) + solver, 24)
        self.assertEqual(sorted(per_slot, reverse=True), [4, 4, 4, 4, 4, 3])

    def test_the_solver_core_comes_off_the_top_first(self):
        jobs, per_slot, solver = worker.plan_threads(8, 4, solve=True)
        self.assertEqual(solver, 1)
        self.assertEqual(sum(per_slot) + solver, 8)

    def test_jobs_are_clamped_rather_than_starved(self):
        """A slot with less than a whole core is contention, not parallelism."""
        jobs, per_slot, _ = worker.plan_threads(4, 16, solve=False)
        self.assertEqual(jobs, 4)
        self.assertEqual(per_slot, [1, 1, 1, 1])

    def test_a_single_job_is_exactly_the_old_behaviour(self):
        self.assertEqual(worker.plan_threads(8, 1, solve=False), (1, [8], 0))
        self.assertEqual(worker.plan_threads(8, 1, solve=True), (1, [7], 1))

    def test_degenerate_input_still_yields_something_runnable(self):
        for total, jobs in ((0, 0), (-5, -5), (1, 1)):
            got, per_slot, _ = worker.plan_threads(total, jobs, solve=False)
            self.assertGreaterEqual(got, 1)
            self.assertTrue(all(n >= 1 for n in per_slot))
