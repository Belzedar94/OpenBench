"""Tests of the feed's rules that need no database: python -m unittest."""
import unittest

from events_feed import opening_records


class OpeningRecords(unittest.TestCase):
    def runs(self, *values):
        sealed, out = {}, []
        for value in values:
            sealed, rose = opening_records({'1.e4': (value, 'k')}, sealed)
            out.append([(new, old) for _, new, old, _ in rose])
        return sealed, out

    def test_the_first_run_only_seals(self):
        self.assertEqual(self.runs(385), ({'1.e4': {'best': 385, 'last': 385}}, [[]]))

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
        self.assertEqual(opening_records({}, sealed), (sealed, []))


if __name__ == '__main__':
    unittest.main()
