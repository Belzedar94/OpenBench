"""Tests of the feed's rules: python -m unittest."""
import json
import sqlite3
import unittest

from av2meta import values_of
from events_feed import (OPENINGS, RECORDS_FROM, RENAMED, closings_after, opening_records,
                         record_mate_in, renamed, saved_records, short_day)


class Explain(unittest.TestCase):
    def test_the_values_are_beside_the_rest(self):
        pos = values_of({'fen': 'x', 'core': {'status': 'WHITE_WIN', 'mate_in': 25}})
        self.assertEqual((pos['fen'], pos['status'], pos['mate_in']), ('x', 'WHITE_WIN', 25))
        self.assertIsNone(values_of(None))


class Closings(unittest.TestCase):
    def test_both_tables_in_the_order_of_their_numbers(self):
        conn = sqlite3.connect(':memory:')
        conn.executescript("""
            CREATE TABLE db_event(id INTEGER PRIMARY KEY, ts, kind, key, payload);
            CREATE TABLE closing(id INTEGER PRIMARY KEY, ts, key BLOB, kind, mate_in);
            CREATE TABLE closing_kind(id INTEGER PRIMARY KEY, status, closure);
            INSERT INTO closing_kind VALUES (1, 'WHITE_WIN', 'MATE_PV');
            INSERT INTO closing VALUES (4, 40, x'00ff', 1, 21), (6, 60, x'0a', 1, NULL);
            INSERT INTO db_event VALUES (2, 20, 'NODE_CLOSED', 'old', '{"mate_in": 3}'),
                (3, 30, 'SEEDED', 's', '{}'), (5, 50, 'CLOSURE_REVOKED', 'gone', '{}');""")
        rows = closings_after(conn, 1, 9)
        self.assertEqual([(r[0], r[1], r[2], r[4]) for r in rows],
                         [(2, 'NODE_CLOSED', 'old', 20), (4, 'NODE_CLOSED', '00ff', 40),
                          (5, 'CLOSURE_REVOKED', 'gone', 50), (6, 'NODE_CLOSED', '0a', 60)])
        self.assertEqual([record_mate_in(json.loads(r[3])) for r in rows[1::2]], [21, 0])
        self.assertEqual([r[0] for r in closings_after(conn, 2, 2)], [4, 5])


class MateRecords(unittest.TestCase):
    def test_only_a_mate_of_the_engine_counts(self):
        rec = record_mate_in
        self.assertEqual(rec({'closure': 'MATE_PV', 'mate_in': 62}), 62)
        for body in ({'closure': 'SOLVE', 'mate_in': 753},
                     {'closure': 'MINIMAX', 'mate_in': 754},
                     {'closure': 'MATE_PV'}, {'closure': 'MATE_PV', 'mate_in': True}, {}):
            self.assertEqual(rec(body), 0, body)

class OpeningRecords(unittest.TestCase):
    def runs(self, *values):
        sealed, out = {}, []
        for i, value in enumerate(values):
            sealed, rose = opening_records({'1.e4': (value, 'k')}, sealed,
                                           '2026-12-%d' % (10 + i))
            out.append([(new, old) for _, new, old, _, _ in rose])
        return sealed, out

    def test_the_first_run_only_seals(self):
        self.assertEqual(self.runs(385), ({'1.e4': {'best': 385, 'at': '2026-12-10', 'low': 385,
                                                    'low_at': '2026-12-10', 'last': 385}}, [[]]))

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

    def test_an_opening_good_for_black_has_its_record_downwards(self):
        _, out = self.runs(-500, -550, -545, -520, -400, -400, -600, -600)
        self.assertEqual(out, [[], [], [(-545, -500)], [], [], [], [], [(-600, -545)]])

    def test_a_spike_for_black_is_not_a_record(self):
        self.assertEqual(self.runs(-500, -900, -490, -900, -490)[1], [[]] * 5)

    def test_going_down_is_no_record_while_white_stands_better(self):
        self.assertEqual(self.runs(900, 500, 500, 100, 100)[1], [[]] * 5)

    def test_an_opening_that_changes_sides(self):
        _, out = self.runs(-60, -30, -30, 40, 40, -90, -90)
        self.assertEqual(out, [[], [], [], [], [(40, -30)], [], [(-90, -60)]])

    def test_a_record_from_before_has_no_lowest_value(self):
        sealed = {'1.g4': {'best': -748, 'at': '2026-12-27', 'last': -790}}
        sealed, rose = opening_records({'1.g4': (-800, 'k')}, sealed, '2026-12-28')
        self.assertEqual(rose, [])
        sealed, rose = opening_records({'1.g4': (-820, 'k')}, sealed, '2026-12-28')
        self.assertEqual(rose, [])
        _, rose = opening_records({'1.g4': (-830, 'k')}, sealed, '2026-12-28')
        self.assertEqual(rose, [('1.g4', -820, -790, '2026-12-27', 'k')])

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

    def test_the_records_of_the_old_net_do_not_count(self):
        row = {'1.d4': {'best': 358, 'last': 297}}
        self.assertEqual(saved_records({'openings': row}), {})
        self.assertEqual(saved_records({'openings': row, 'records_from': RECORDS_FROM}), row)
        self.assertEqual(saved_records({'records_from': RECORDS_FROM}), {})

    def test_a_renamed_line_keeps_its_record(self):
        row = {'best': 385, 'last': 385}
        self.assertEqual(renamed({'1.Nf3 f6 2.e4': row, '1.d4': row}), {'Nf3 e4': row, '1.d4': row})
        names = [name for name, _ in OPENINGS]
        self.assertEqual(len(set(names)), len(names))
        self.assertTrue(set(RENAMED.values()) <= set(names) and not set(RENAMED) & set(names))


if __name__ == '__main__':
    unittest.main()
