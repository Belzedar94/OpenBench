"""Tests of the feed's rules that need no database: python -m unittest."""
import unittest

from events_feed import opening_records, short_day


class OpeningRecords(unittest.TestCase):
    def runs(self, *values):
        sealed, out = {}, []
        for i, value in enumerate(values):
            sealed, rose = opening_records({'1.e4': (value, 'k')}, sealed,
                                           '2026-12-%d' % (10 + i))
            out.append([(new, old) for _, new, old, _, _ in rose])
        return sealed, out

    def test_the_first_run_only_seals(self):
        self.assertEqual(self.runs(385), ({'1.e4': {'best': 385, 'at': '2026-12-10', 'last': 385}},
                                          [[]]))

    def test_a_record_needs_two_runs_and_a_quarter_of_a_pawn(self):
        _, out = self.runs(385, 409, 409, 410, 415, 415)
        self.assertEqual(out, [[], [], [], [], [(410, 385)], []])

    def test_a_spike_is_not_a_record(self):
        sealed, out = self.runs(385, 900, 380, 900, 380)
        self.assertEqual(out, [[]] * 5)
        self.assertEqual(sealed['1.e4']['best'], 385)

    def test_the_best_stays_after_a_fall(self):
        _, out = self.runs(400, 450, 450, 100, 440, 440, 480, 480)
        self.assertEqual(out, [[], [], [(450, 400)], [], [], [], [], [(480, 450)]])

    def test_an_opening_that_is_missing_keeps_its_record(self):
        sealed = {'1.e4': {'best': 385, 'last': 385}}
        self.assertEqual(opening_records({}, sealed, '2026-12-25'), (sealed, []))

    def test_a_record_says_the_day_of_the_old_one(self):
        # One from the first day has no date stored.
        sealed = {'1.e4': {'best': 385, 'last': 420}}
        sealed, rose = opening_records({'1.e4': (420, 'k')}, sealed, '2026-12-28')
        self.assertEqual(rose, [('1.e4', 420, 385, '2026-12-24', 'k')])
        sealed, _ = opening_records({'1.e4': (460, 'k')}, sealed, '2027-01-02')
        self.assertEqual(sealed['1.e4']['at'], '2026-12-28')
        _, rose = opening_records({'1.e4': (460, 'k')}, sealed, '2027-01-02')
        self.assertEqual(rose, [('1.e4', 460, 420, '2026-12-28', 'k')])
        self.assertEqual(short_day('2027-01-02'), '2 Jan')


if __name__ == '__main__':
    unittest.main()
