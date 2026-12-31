"""How the worker searches: stop at the mate, a clean engine per task, only
exact lines from a finished iteration, and what it does when a search fails.

Release of 11-Nov-2026 (worker build 2026111101), item 5 of the AtomicDB plan:

  * ``go nodes N mate 250`` stops at the first mate.  Closures were 14 % of the
    fleet's compute and needed a median of ~2,400 nodes of their 128M;
  * ``ucinewgame`` + ``isready`` before a task, so a result does not depend
    on the position the engine searched before (since 28-Dec-2026, but for two
    replies of the same position in a row);
  * the lines sent are the last complete iteration's, never a
    ``lowerbound``/``upperbound`` line or the half of an iteration that the
    node limit cut;
  * an engine that dies hands its lease back at once, an empty result is
    never sent, and an engine that is not an atomic one is refused at start;
  * one engine per thread of -T unless --jobs says otherwise.
"""

import importlib.util
import io
import json
import pathlib
import subprocess
import sys
import tempfile
import threading
from contextlib import redirect_stdout
from types import SimpleNamespace
import unittest
from unittest import mock

from server_constants import server_constant

_SPEC = importlib.util.spec_from_file_location(
    'atomicdb_worker_search_under_test',
    pathlib.Path(__file__).resolve().parent.parent / 'Client'
    / 'atomicdb_worker.py')
worker = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(worker)

START_FEN = 'rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1'


def _info(depth, multipv, score, nodes, pv, bound=''):
    kind, value = score
    bound = f' {bound}' if bound else ''
    return (f'info depth {depth} seldepth {depth + 2} multipv {multipv} '
            f'score {kind} {value}{bound} nodes {nodes} nps 1000000 '
            f'hashfull 1 tbhits 0 time 10 pv {pv}\n')


class _Process:
    """A stand-in for the engine's Popen: scripted output, recorded input."""

    def __init__(self, output, code=3):
        self.stdin = io.StringIO()
        self.stdout = io.StringIO(output)
        self.code = code

    def wait(self, timeout=None):
        return self.code

    def sent(self):
        return [line for line in self.stdin.getvalue().splitlines() if line]


def _engine(output):
    engine = worker.Engine.__new__(worker.Engine)
    engine.p = _Process(output)
    engine.last_nodes = 0
    return engine


class GoCommandTests(unittest.TestCase):
    """What the worker tells the engine for one task, in order."""

    def test_every_task_clears_the_engine_and_waits_before_searching(self):
        engine = _engine('readyok\n' + _info(1, 1, ('cp', 12), 100, 'e2e4')
                         + 'bestmove e2e4\n')

        engine.analyse(START_FEN, 1000, 3)

        self.assertEqual(engine.p.sent(), [
            'ucinewgame', 'setoption name MultiPV value 3', 'isready',
            f'position fen {START_FEN}', 'go nodes 1000 mate 250'])

    def test_two_replies_of_one_position_in_a_row_keep_the_table(self):
        after = 'rnbqkbnr/pppppppp/8/8/8/{}/{}/{} b KQkq - 0 1'
        nf3 = after.format('5N2', 'PPPPPPPP', 'RNBQKB1R')
        nc3 = after.format('2N5', 'PPPPPPPP', 'R1BQKBNR')
        two_on = 'rnbqkbnr/1ppppppp/p7/8/8/2N2N2/PPPPPPPP/R1BQKB1R b KQkq - 0 1'
        once = ('readyok\n' + _info(1, 1, ('cp', 12), 100, 'e7e5')
                + 'bestmove e7e5\n')
        for fens, cleared in (([nf3, nc3], 1), ([nf3, nf3], 2),
                              ([START_FEN, nf3], 2), ([nf3, START_FEN, nc3], 3),
                              # Two plies further on one line: not a sister.
                              ([nf3, two_on], 2)):
            engine = _engine(once * len(fens))
            for fen in fens:
                engine.analyse(fen, 1000, 1)
            self.assertEqual(engine.p.sent().count('ucinewgame'), cleared, fens)

    def test_searchmoves_stays_last_on_the_go_line(self):
        engine = _engine('readyok\n' + _info(1, 1, ('cp', 12), 100, 'e2e4')
                         + 'bestmove e2e4\n')

        engine.analyse(START_FEN, 1000, 2, searchmoves=['e2e4', 'd2d4'])

        self.assertEqual(engine.p.sent()[-1],
                         'go nodes 1000 mate 250 searchmoves e2e4 d2d4')

    def test_the_mate_stop_can_be_turned_off(self):
        engine = _engine('readyok\n' + _info(1, 1, ('cp', 12), 100, 'e2e4')
                         + 'bestmove e2e4\n')

        engine.analyse(START_FEN, 1000, 1, mate=0)

        self.assertEqual(engine.p.sent()[-1], 'go nodes 1000')

    def test_the_line_says_how_large_the_hash_table_is(self):
        engine = _engine('readyok\n' + _info(1, 1, ('cp', 12), 100, 'e2e4')
                         + 'bestmove e2e4\n')
        engine.hash_mb = 512
        self.assertIn(' hashfull 1 hash 512MB tbhits 0 ',
                      engine.analyse(START_FEN, 100, 1)[0]['raw'])

    def test_an_engine_that_dies_while_clearing_raises(self):
        engine = _engine('')          # no readyok: the process is gone

        with self.assertRaises(worker.EngineExited) as caught:
            engine.analyse(START_FEN, 1000, 1)

        self.assertNotIn('position', ' '.join(engine.p.sent()))
        self.assertIn('exit code 3', str(caught.exception))


class TrailTests(unittest.TestCase):
    """The eval and the best move at 8M nodes and at every doubling."""

    def trail(self, budget, body, fen=START_FEN):
        engine = _engine('readyok\n' + body + 'bestmove e2e4\n')
        engine.analyse(fen, budget, 2)
        return engine.trail

    BODY = (_info(10, 1, ('cp', 30), 5_000_000, 'e2e4')
            + _info(10, 2, ('cp', 90), 5_000_000, 'd2d4')
            + _info(11, 1, ('cp', 75), 7_000_000, 'g1f3', bound='lowerbound')
            + _info(11, 1, ('cp', 60), 9_000_000, 'g1f3')
            + _info(12, 1, ('mate', 7), 40_000_000, 'g1f3')
            + _info(13, 1, ('mate', 6), 64_000_500, 'g1f3'))

    def test_each_point_has_the_last_exact_first_line_before_it(self):
        self.assertEqual(self.trail(64_000_000, self.BODY), [
            [8, 'cp', 30, 'e2e4'], [16, 'cp', 60, 'g1f3'],
            [32, 'cp', 60, 'g1f3']])

    def test_the_values_are_from_whites_side(self):
        black = START_FEN.replace(' w ', ' b ')
        self.assertEqual(self.trail(256_000_000, self.BODY, black)[-1],
                         [64, 'mate', -7, 'g1f3'])

    def test_a_short_search_has_none_and_the_next_one_starts_empty(self):
        self.assertEqual(self.trail(8_000_000, self.BODY), [])


class QuickLookTests(unittest.TestCase):
    """The replies a search with Black to move did not list."""

    FEN = START_FEN.replace(' w ', ' b ')
    PERFT = 'a7a6: 1\nb7b6: 1\nc7c6: 1\nd7d6: 1\n\nNodes searched: 4\n\n'

    def look(self, body, **kwargs):
        engine = _engine(body)
        engine._stop_requested = False
        engine.last_nodes, engine.trail, engine._budget = 5, ['kept'], 7
        out = engine.look(self.FEN, 10_000, **kwargs)
        self.assertEqual((engine.last_nodes, engine.trail, engine._budget),
                         (5, ['kept'], 7))
        return engine, out

    def test_whole_mates_are_sent_from_whites_side(self):
        engine, (looked, found) = self.look(
            self.PERFT
            + _info(5, 1, ('mate', 2), 900, 'e2e4 e7e5 d1h5') + 'bestmove e2e4\n'
            + _info(5, 1, ('mate', 3), 900, 'e2e4') + 'bestmove e2e4\n'
            + _info(9, 1, ('mate', 3), 90_000, 'e2e4') + 'bestmove e2e4\n'
            + _info(9, 1, ('mate', 3), 90_000, 'e2e4') + 'bestmove e2e4\n'
            + _info(9, 1, ('cp', 300), 10_000, 'e2e4') + 'bestmove e2e4\n',
            skip={'d7d6'})
        self.assertEqual(looked, 3)
        # The second mate stays cut short, also with more nodes: nobody
        # could check it.
        self.assertEqual(found, [{
            'move': 'a7a6', 'pv': ['a7a6', 'e2e4', 'e7e5', 'd1h5'],
            'mate': 2, 'eval_cp': 9_998, 'raw': '', 'look': True}])
        # The evals of all three are kept, for measurements.
        self.assertEqual(engine.look_evals, [
            ['a7a6', 'mate', 2], ['b7b6', 'mate', 3], ['c7c6', 'cp', 300]])
        self.assertIn(f'position fen {self.FEN} moves c7c6', engine.p.sent())
        self.assertNotIn(f'position fen {self.FEN} moves d7d6',
                         engine.p.sent())
        self.assertNotIn('ucinewgame', engine.p.sent())

    def test_a_win_for_black_is_counted_from_the_position(self):
        _, (looked, found) = self.look(
            _info(5, 1, ('mate', -1), 900, 'e2e4 e7e5') + 'bestmove e2e4\n',
            moves=['a7a6'])
        self.assertEqual((looked, found[0]['mate'], found[0]['eval_cp']),
                         (1, -2, -9_998))

    def test_a_reply_that_looks_lost_gets_more_nodes(self):
        def cp(value):
            return (_info(9, 1, ('cp', value), 10_000, 'e2e4')
                    + 'bestmove e2e4\n')
        mate = (_info(9, 1, ('mate', 2), 90_000, 'e2e4 e7e5 d1h5')
                + 'bestmove e2e4\n')
        engine, (looked, found) = self.look(
            cp(400) + mate              # a mate in the second look
            + cp(399)                   # not lost enough for one
            + cp(400) + cp(499)         # nor for the third
            + cp(900) + cp(500) + mate,
            moves=['a7a6', 'b7b6', 'c7c6', 'd7d6'])
        self.assertEqual((looked, [f['move'] for f in found]),
                         (4, ['a7a6', 'd7d6']))
        # The evals are those of the quick look.
        self.assertEqual(engine.look_evals, [
            ['a7a6', 'cp', 400], ['b7b6', 'cp', 399], ['c7c6', 'cp', 400],
            ['d7d6', 'cp', 900]])
        self.assertEqual(
            [int(line.split()[2]) for line in engine.p.sent()
             if line.startswith('go nodes')],
            [10_000, 100_000, 10_000, 10_000, 100_000,
             10_000, 100_000, 1_000_000])

    def test_a_reply_of_white_gets_the_quick_look_only(self):
        engine = _engine(_info(9, 1, ('cp', -900), 10_000, 'e7e5')
                         + 'bestmove e7e5\n')
        engine._stop_requested = False
        engine.last_nodes, engine.trail, engine._budget = 5, [], 0
        self.assertEqual(engine.look(START_FEN, 10_000, moves=['a2a3']),
                         (1, []))

    def test_a_stop_ends_it(self):
        engine = _engine('')
        engine._stop_requested = True
        engine.trail, engine._budget = [], 0
        self.assertEqual(engine.look(self.FEN, 10_000, moves=['a7a6']),
                         (0, []))


class LookBlockTests(unittest.TestCase):
    """Positions nobody searched, a few nodes each."""

    def look(self, body, fens, **kwargs):
        engine = _engine(body)
        engine._stop_requested = False
        engine.last_nodes, engine.trail, engine._budget = 5, ['kept'], 7
        seen = engine.look_block(fens, 10_000, **kwargs)
        self.assertEqual((engine.last_nodes, engine.trail, engine._budget),
                         (5, ['kept'], 7))
        return engine, seen

    def test_one_entry_a_position_from_whites_side(self):
        black = START_FEN.replace(' w ', ' b ')
        engine, seen = self.look(
            _info(9, 1, ('cp', 35), 10_000, 'e2e4') + 'bestmove e2e4\n'
            + _info(1, 1, ('mate', 1), 40, 'g5f7') + 'bestmove g5f7\n'
            + _info(9, 1, ('mate', -2), 900, 'e2e4 e7e5 d2d4 d8h4')
            + 'bestmove e2e4\n'
            + _info(9, 1, ('mate', 4), 900, 'e2e4') + 'bestmove e2e4\n'
            + 'bestmove e2e4\n'
            + _info(9, 1, ('cp', 35), 10_000, 'e7e5') + 'bestmove e7e5\n'
            + _info(9, 1, ('mate', 2), 900, 'e7e5 e2e4 d8h4')
            + 'bestmove e7e5\n',
            [START_FEN] * 5 + [black] * 2)
        self.assertEqual(seen, [
            35, 'g5f7', 'e2e4 e7e5 d2d4 d8h4',
            9_996,          # a mate cut short: nobody could check it
            None, -35, 'e7e5 e2e4 d8h4'])
        self.assertEqual(engine.p.sent()[:3], [
            'setoption name MultiPV value 1', f'position fen {START_FEN}',
            'go nodes 10000 mate 250'])
        self.assertNotIn('ucinewgame', engine.p.sent())

    def slow(self, answers):
        """An engine whose second search ends when ``answers`` is written or
        called: until then its output stands still."""
        engine = _engine('')
        first = iter((_info(9, 1, ('cp', 35), 10_000, 'e2e4')
                      + 'bestmove e2e4\n').splitlines(True))
        woken, sent = threading.Event(), []

        def readline():
            line = next(first, None)
            if line is None:
                woken.wait(20)
                line = 'bestmove d2d4\n' if answers == 'stop' else ''
            return line

        def did(what):
            sent.append(what)
            if what.strip() == answers:
                woken.set()

        engine.p = SimpleNamespace(
            stdin=SimpleNamespace(write=did, flush=lambda: None),
            stdout=SimpleNamespace(readline=readline),
            poll=lambda: None, wait=lambda timeout=None: 1,
            kill=lambda: did('kill'))
        engine._stop_requested = False
        engine.last_nodes, engine.trail, engine._budget = 5, [], 7
        return engine, sent

    def test_a_look_that_does_not_end_is_stopped(self):
        engine, sent = self.slow('stop')
        self.assertEqual(
            engine.look_block([START_FEN] * 4, 10_000, seconds=0.2),
            [35, None, None, None])
        self.assertEqual([s.strip() for s in sent].count('stop'), 1)
        self.assertNotIn('kill', sent)

    def test_an_engine_that_does_not_stop_is_ended(self):
        engine, sent = self.slow('kill')
        with mock.patch.object(worker, 'LOOK_BLOCK_GRACE', 0.2):
            with self.assertRaises(Exception):
                engine.look_block([START_FEN] * 4, 10_000, seconds=0.1)
        self.assertIn('kill', sent)
        self.assertEqual(engine.last_nodes, 5)

    def test_stopped_the_rest_is_empty(self):
        engine = _engine('')
        engine._stop_requested = True
        engine.trail, engine._budget = [], 0
        self.assertEqual(engine.look_block([START_FEN], 10_000), [None])


class IterationFilterTests(unittest.TestCase):
    """The exact lines of the last group, from line 1 to the first bound."""

    def analyse(self, body, multipv=2):
        engine = _engine('readyok\n' + body + 'bestmove e2e4\n')
        return engine.analyse(START_FEN, 10 ** 9, multipv), engine

    def test_a_bound_line_never_becomes_the_result(self):
        lines, _ = self.analyse(
            _info(10, 1, ('cp', 30), 1000, 'e2e4 e7e5')
            + _info(10, 2, ('cp', 20), 1000, 'd2d4 d7d5')
            # Fail high at depth 11, then the node limit: no exact depth 11.
            + _info(11, 1, ('cp', 75), 2000, 'g1f3', bound='lowerbound')
            + _info(11, 1, ('cp', 75), 2000, 'g1f3', bound='lowerbound')
            + _info(10, 2, ('cp', 20), 2000, 'd2d4 d7d5'))

        self.assertEqual([(line['move'], line['eval_cp']) for line in lines],
                         [('e2e4', 30), ('d2d4', 20)])
        self.assertTrue(all('bound' not in line['raw'] for line in lines))

    def test_an_iteration_cut_by_the_node_limit_keeps_its_deeper_lines(self):
        # The last group: line 1 already at depth 12, line 2 still the
        # depth-11 line it was.  Both are exact: line 2 is the previous
        # iteration's score, printed until its turn comes.
        lines, engine = self.analyse(
            _info(11, 1, ('cp', 30), 1000, 'e2e4')
            + _info(11, 2, ('cp', 20), 1000, 'd2d4')
            + _info(12, 1, ('cp', 45), 1800, 'c2c4')
            + _info(11, 2, ('cp', 20), 1800, 'd2d4'))

        self.assertEqual([(line['move'], line['eval_cp']) for line in lines],
                         [('c2c4', 45), ('d2d4', 20)])
        self.assertIn('depth 12', lines[0]['raw'])
        self.assertIn('depth 11', lines[1]['raw'])
        # The nodes are the search's, not the kept group's.
        self.assertEqual(engine.last_nodes, 1800)

    def test_a_node_cut_group_with_mixed_depths_is_kept_whole(self):
        # 128M, MultiPV 5: depth 35 had re-searched lines 1-2 when the node
        # limit hit.  The depth-34 group before is no longer the result.
        lines, engine = self.analyse(
            _info(34, 1, ('cp', 120), 90_000_000, 'e2e4 e7e5')
            + _info(34, 2, ('cp', 95), 90_000_000, 'd2d4 d7d5')
            + _info(34, 3, ('cp', 80), 90_000_000, 'c2c4 e7e5')
            + _info(34, 4, ('cp', 60), 90_000_000, 'g1f3 d7d5')
            + _info(34, 5, ('cp', 40), 90_000_000, 'b2b3 e7e5')
            + _info(35, 1, ('cp', 131), 128_000_000, 'e2e4 e7e5')
            + _info(35, 2, ('cp', 101), 128_000_000, 'd2d4 d7d5')
            + _info(34, 3, ('cp', 80), 128_000_000, 'c2c4 e7e5')
            + _info(34, 4, ('cp', 60), 128_000_000, 'g1f3 d7d5')
            + _info(34, 5, ('cp', 40), 128_000_000, 'b2b3 e7e5'),
            multipv=5)

        self.assertEqual([(line['move'], line['eval_cp']) for line in lines],
                         [('e2e4', 131), ('d2d4', 101), ('c2c4', 80),
                          ('g1f3', 60), ('b2b3', 40)])
        self.assertEqual([line['raw'].split()[2] for line in lines],
                         ['35', '35', '34', '34', '34'])
        self.assertEqual(engine.last_nodes, 128_000_000)

    def test_a_bound_in_the_middle_takes_the_whole_group_before(self):
        # Line 3 failed low when the node limit hit.  Until 14-Nov this kept
        # lines 1-2 of the last group; now the last group free of bounds is
        # sent whole, so no line asked for is lost.
        lines, _ = self.analyse(
            _info(20, 1, ('cp', 50), 1000, 'e2e4')
            + _info(20, 2, ('cp', 40), 1000, 'd2d4')
            + _info(20, 3, ('cp', 30), 1000, 'c2c4')
            + _info(20, 4, ('cp', 20), 1000, 'g1f3')
            + _info(21, 1, ('cp', 55), 1800, 'e2e4')
            + _info(21, 2, ('cp', 42), 1800, 'd2d4')
            + _info(21, 3, ('cp', 10), 1800, 'c2c4', bound='upperbound')
            + _info(20, 4, ('cp', 20), 1800, 'g1f3'), multipv=4)

        self.assertEqual([(line['move'], line['eval_cp']) for line in lines],
                         [('e2e4', 50), ('d2d4', 40), ('c2c4', 30),
                          ('g1f3', 20)])
        self.assertTrue(all('depth 20' in line['raw'] for line in lines))

    def test_a_bound_in_line_two_no_longer_leaves_one_line(self):
        # The 128M case from 14-Nov-2026: MultiPV 5, the node limit hit
        # while line 2 was failing high.  The mixed-depth group before it
        # (line 1 re-searched, lines 2-5 from the previous iteration) has no
        # bound, so all five lines are kept.
        lines, _ = self.analyse(
            _info(30, 1, ('cp', -1290), 100_000_000, 'b7b5')
            + _info(30, 2, ('cp', -1500), 100_000_000, 'a7a6')
            + _info(30, 3, ('cp', -1700), 100_000_000, 'a5b4')
            + _info(30, 4, ('cp', -1800), 100_000_000, 'h8g8')
            + _info(30, 5, ('cp', -1900), 100_000_000, 'f8f7')
            + _info(31, 1, ('cp', -1283), 120_000_000, 'b7b5')
            + _info(30, 2, ('cp', -1500), 120_000_000, 'a7a6')
            + _info(30, 3, ('cp', -1700), 120_000_000, 'a5b4')
            + _info(30, 4, ('cp', -1800), 120_000_000, 'h8g8')
            + _info(30, 5, ('cp', -1900), 120_000_000, 'f8f7')
            + _info(31, 1, ('cp', -1283), 128_000_000, 'b7b5')
            + _info(31, 2, ('cp', -1450), 128_000_000, 'a7a6',
                    bound='lowerbound')
            + _info(30, 3, ('cp', -1700), 128_000_000, 'a5b4')
            + _info(30, 4, ('cp', -1800), 128_000_000, 'h8g8')
            + _info(30, 5, ('cp', -1900), 128_000_000, 'f8f7'),
            multipv=5)

        self.assertEqual([line['move'] for line in lines],
                         ['b7b5', 'a7a6', 'a5b4', 'h8g8', 'f8f7'])
        self.assertEqual([line['raw'].split()[2] for line in lines],
                         ['31', '30', '30', '30', '30'])
        self.assertTrue(all('bound' not in line['raw'] for line in lines))

    def test_without_a_clean_group_the_exact_prefix_is_kept(self):
        # Every group has a bound somewhere: the old prefix rule still
        # applies, rather than sending nothing.
        lines, _ = self.analyse(
            _info(9, 1, ('cp', 40), 1000, 'e2e4')
            + _info(9, 2, ('cp', 35), 1000, 'd2d4', bound='upperbound')
            + _info(9, 3, ('cp', 30), 1000, 'c2c4'), multipv=3)

        self.assertEqual([(line['move'], line['eval_cp']) for line in lines],
                         [('e2e4', 40)])

    def test_line_one_a_bound_falls_back_to_the_group_before(self):
        lines, _ = self.analyse(
            _info(20, 1, ('cp', 50), 1000, 'e2e4')
            + _info(21, 1, ('cp', 52), 1500, 'e2e4')
            + _info(20, 2, ('cp', 40), 1500, 'd2d4')
            + _info(22, 1, ('cp', 90), 1800, 'g1f3', bound='lowerbound')
            + _info(21, 2, ('cp', 52), 1800, 'e2e4'))

        self.assertEqual([(line['move'], line['eval_cp']) for line in lines],
                         [('e2e4', 52), ('d2d4', 40)])
        self.assertIn('depth 21', lines[0]['raw'])

    def test_the_last_complete_iteration_wins(self):
        lines, _ = self.analyse(
            _info(11, 1, ('cp', 30), 1000, 'e2e4')
            + _info(11, 2, ('cp', 20), 1000, 'd2d4')
            + _info(12, 1, ('cp', 45), 1800, 'c2c4')
            + _info(12, 2, ('cp', 40), 1900, 'e2e4'))

        self.assertEqual([(line['move'], line['eval_cp']) for line in lines],
                         [('c2c4', 45), ('e2e4', 40)])

    def test_a_mate_stop_keeps_every_exact_line(self):
        # Threads 6, MultiPV 5, 12-Nov-2026: the mate limit stopped the
        # search with lines 4-5 still at depth 21.  The mate, the two lines
        # searched with it and the two exact depth-21 lines are all sent;
        # the mate-blind depth-21 group before them is not the result.
        fen = '2r1kb2/1p4p1/p2p4/3Pp2p/2P1Pp2/8/PP3PPP/R1BQK2R w KQ - 0 1'
        engine = _engine(
            'readyok\n'
            + _info(21, 1, ('cp', 2741), 3_000_000, 'd1f3 e8d8')
            + _info(21, 2, ('cp', 3010), 3_000_000, 'd1h5 e8d8')
            + _info(21, 3, ('cp', 2950), 3_000_000, 'd1a4 b7b5')
            + _info(21, 4, ('cp', 2722), 3_000_000, 'c1d2 c8c5')
            + _info(21, 5, ('cp', 2694), 3_000_000, 'b2b4 g7g5')
            + _info(22, 1, ('mate', 6), 4_100_000, 'd1f3 e8d8')
            + _info(22, 2, ('cp', 3206), 4_100_000, 'd1h5 e8d8')
            + _info(22, 3, ('cp', 3058), 4_100_000, 'd1a4 b7b5')
            + _info(21, 4, ('cp', 2722), 4_100_000, 'c1d2 c8c5')
            + _info(21, 5, ('cp', 2694), 4_100_000, 'b2b4 g7g5')
            + 'bestmove d1f3\n')

        lines = engine.analyse(fen, 128_000_000, 5)

        self.assertEqual(
            [(line['move'], line['mate'], line['eval_cp']) for line in lines],
            [('d1f3', 6, 9994), ('d1h5', None, 3206), ('d1a4', None, 3058),
             ('c1d2', None, 2722), ('b2b4', None, 2694)])
        self.assertEqual([line['raw'].split()[2] for line in lines],
                         ['22', '22', '22', '21', '21'])
        self.assertEqual(engine.last_nodes, 4_100_000)

    def test_a_mate_stop_with_only_the_mate_re_searched(self):
        lines, _ = self.analyse(
            _info(14, 1, ('cp', 900), 1000, 'e2e4')
            + _info(14, 2, ('cp', 700), 1000, 'd2d4')
            + _info(15, 1, ('mate', 4), 1800, 'e2e4')
            + _info(14, 2, ('cp', 700), 1800, 'd2d4'))

        self.assertEqual([(line['move'], line['mate'], line['eval_cp'])
                          for line in lines],
                         [('e2e4', 4, 9996), ('d2d4', None, 700)])

    def test_a_mated_side_stops_the_same_way(self):
        lines, _ = self.analyse(
            _info(14, 1, ('cp', -900), 1000, 'e2e4')
            + _info(14, 2, ('cp', -950), 1000, 'd2d4')
            + _info(15, 1, ('mate', -5), 1800, 'e2e4')
            + _info(14, 2, ('cp', -950), 1800, 'd2d4'))

        self.assertEqual([(line['move'], line['mate'], line['eval_cp'])
                          for line in lines],
                         [('e2e4', -5, -9995), ('d2d4', None, -950)])

    def test_a_mate_stop_drops_a_bound_and_everything_after_it(self):
        lines, _ = self.analyse(
            _info(14, 1, ('cp', 900), 1000, 'e2e4')
            + _info(14, 2, ('cp', 700), 1000, 'd2d4')
            + _info(14, 3, ('cp', 600), 1000, 'c2c4')
            + _info(15, 1, ('mate', 4), 1800, 'e2e4')
            + _info(15, 2, ('cp', 720), 1800, 'd2d4', bound='upperbound')
            + _info(15, 3, ('cp', 610), 1800, 'c2c4'), multipv=3)

        self.assertEqual([line['move'] for line in lines], ['e2e4'])

    def test_a_bound_mate_falls_back_to_the_group_before(self):
        lines, _ = self.analyse(
            _info(14, 1, ('cp', 900), 1000, 'e2e4')
            + _info(14, 2, ('cp', 700), 1000, 'd2d4')
            + _info(15, 1, ('mate', 4), 1800, 'e2e4', bound='lowerbound')
            + _info(14, 2, ('cp', 700), 1800, 'd2d4'))

        self.assertEqual([(line['move'], line['eval_cp']) for line in lines],
                         [('e2e4', 900), ('d2d4', 700)])

    def test_a_mate_in_a_lower_line_is_kept_as_it_was_printed(self):
        # Line 2's mate is the previous iteration's exact score: kept, below
        # the deeper line 1, in the order the engine ranked them.
        lines, _ = self.analyse(
            _info(14, 1, ('cp', 900), 1000, 'e2e4')
            + _info(14, 2, ('mate', 7), 1000, 'd2d4')
            + _info(15, 1, ('cp', 950), 1800, 'e2e4')
            + _info(14, 2, ('mate', 7), 1800, 'd2d4'))

        self.assertEqual([(line['move'], line['mate'], line['eval_cp'])
                          for line in lines],
                         [('e2e4', None, 950), ('d2d4', 7, 9993)])

    def test_a_complete_mate_iteration_is_sent_whole(self):
        lines, _ = self.analyse(
            _info(14, 1, ('cp', 900), 1000, 'e2e4')
            + _info(14, 2, ('cp', 700), 1000, 'd2d4')
            + _info(15, 1, ('mate', 4), 1800, 'e2e4')
            + _info(15, 2, ('cp', 720), 1800, 'd2d4'))

        self.assertEqual([(line['move'], line['mate']) for line in lines],
                         [('e2e4', 4), ('d2d4', None)])

    def test_a_group_out_of_order_is_skipped(self):
        # A group that does not run 1, 2, 3... is no ranking of its own.
        lines, _ = self.analyse(
            _info(14, 1, ('cp', 900), 1000, 'e2e4')
            + _info(14, 2, ('cp', 700), 1000, 'd2d4')
            + _info(15, 2, ('cp', 720), 1800, 'd2d4'))

        self.assertEqual([(line['move'], line['eval_cp']) for line in lines],
                         [('e2e4', 900), ('d2d4', 700)])

    def test_fewer_legal_moves_than_lines_asked_for(self):
        lines, _ = self.analyse(
            _info(5, 1, ('cp', 30), 1000, 'e2e4')
            + _info(5, 2, ('cp', 20), 1000, 'd2d4'), multipv=5)

        self.assertEqual(len(lines), 2)

    def test_no_complete_iteration_means_no_lines(self):
        lines, _ = self.analyse(
            _info(1, 1, ('cp', 30), 10, 'e2e4', bound='upperbound'))

        self.assertEqual(lines, [])

    def test_black_to_move_scores_stay_white_point_of_view(self):
        fen = 'rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq - 0 1'
        engine = _engine('readyok\n' + _info(4, 1, ('cp', 25), 100, 'e7e5')
                         + _info(4, 2, ('mate', -3), 100, 'g8f6')
                         + 'bestmove e7e5\n')

        lines = engine.analyse(fen, 1000, 2)

        self.assertEqual(lines[0]['eval_cp'], -25)
        self.assertEqual(lines[1]['mate'], 3)
        self.assertEqual(set(lines[0]), {'move', 'pv', 'eval_cp', 'mate',
                                         'raw'})

    def test_a_tablebase_score_is_sent_as_before_and_shown_with_its_distance(
            self):
        # Build 2026112501 changed only the console: the lines sent still
        # carry the clamped eval_cp and the raw line, and nothing else (the
        # server reads the distance from the raw line, score_bands.py).
        fen = 'rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq - 0 1'
        tb = _info(30, 1, ('cp', 19981), 5000, 'e7e5')
        big = _info(30, 2, ('cp', -12345), 5000, 'g8f6')
        engine = _engine('readyok\n' + tb + big + 'bestmove e7e5\n')

        lines = engine.analyse(fen, 1000, 2)

        self.assertEqual([line['eval_cp'] for line in lines], [-9500, 9500])
        self.assertEqual([line['raw'] for line in lines],
                         [tb.strip(), big.strip()])
        for line in lines:
            self.assertEqual(set(line), {'move', 'pv', 'eval_cp', 'mate',
                                         'raw'})
        self.assertEqual(worker.format_eval(lines[0]), 'TB loss, 19 plies')
        self.assertEqual(worker.format_eval(lines[1]), '+123.45')


# An engine as a process: it logs what it hears, with the time it heard it,
# and searches according to its go line.
_FAKE_ENGINE = r'''
import queue, sys, threading, time

log = open(sys.argv[1], 'a')
heard = queue.Queue()

def reader():
    for line in sys.stdin:
        heard.put((time.monotonic(), line.strip()))
    heard.put((time.monotonic(), None))

threading.Thread(target=reader, daemon=True).start()
ready_at = None
position_at = None
while True:
    at, line = heard.get()
    if line is None or line == 'quit':
        break
    words = line.split()
    if not words:
        continue
    log.write(line + '\n'); log.flush()
    if words[0] == 'uci':
        print('id name Atomic-Stockfish fake', flush=True)
        print('uciok', flush=True)
    elif words[0] == 'isready':
        time.sleep(0.3)            # clearing a big hash takes a moment
        ready_at = time.monotonic()
        print('readyok', flush=True)
    elif words[0] == 'position':
        position_at = at
        log.write('position-after-readyok %s\n'
                  % (ready_at is not None and position_at >= ready_at))
        log.flush()
    elif words[0] == 'go':
        if 'mate' in words:
            # Mate found at depth 3: the completed iteration ends the search.
            for depth in (1, 2, 3):
                score = 'cp 50' if depth < 3 else 'mate 2'
                print('info depth %d seldepth %d multipv 1 score %s nodes %d '
                      'nps 1000 pv e2e4 e7e5 d1h5' % (depth, depth, score,
                                                       1000 * depth),
                      flush=True)
        else:
            for depth in range(1, 21):
                score = 'cp 50' if depth < 3 else 'mate 2'
                print('info depth %d seldepth %d multipv 1 score %s nodes %d '
                      'nps 1000 pv e2e4 e7e5 d1h5' % (depth, depth, score,
                                                       100000 * depth),
                      flush=True)
        print('bestmove e2e4', flush=True)
'''


class EngineProcessTests(unittest.TestCase):
    """The same, against a real process that answers like Stockfish."""

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.dir = pathlib.Path(temp.name)
        self.script = self.dir / 'fake_engine.py'
        self.script.write_text(_FAKE_ENGINE, encoding='utf-8')
        self.log = self.dir / 'heard.log'
        real = subprocess.Popen

        def popen(command, **kwargs):
            return real([sys.executable, str(self.script), str(self.log)],
                        **kwargs)

        patcher = mock.patch.object(worker.subprocess, 'Popen', popen)
        patcher.start()
        self.addCleanup(patcher.stop)

    def heard(self):
        return self.log.read_text(encoding='utf-8').splitlines()

    def test_the_search_starts_only_once_the_engine_is_cleared(self):
        engine = worker.Engine('engine', hash_mb=16)
        self.addCleanup(engine.close)

        engine.analyse(START_FEN, 2_000_000, 1)
        engine.analyse(START_FEN, 2_000_000, 1)

        heard = self.heard()
        self.assertEqual(heard.count('ucinewgame'), 2)
        self.assertEqual(heard.count('position-after-readyok True'), 2)
        self.assertNotIn('position-after-readyok False', heard)
        for start in [i for i, line in enumerate(heard)
                      if line == 'ucinewgame']:
            self.assertEqual(heard[start + 1:start + 3],
                             ['setoption name MultiPV value 1', 'isready'])

    def test_every_engine_is_asked_for_the_trees_eval_scale(self):
        engine = worker.Engine('engine', hash_mb=16)
        self.addCleanup(engine.close)

        heard = self.heard()

        self.assertIn('setoption name AtomicDB Eval Scale value true', heard)

    def test_a_mate_stops_the_search_and_reports_the_nodes_it_took(self):
        engine = worker.Engine('engine', hash_mb=16)
        self.addCleanup(engine.close)

        lines = engine.analyse(START_FEN, 2_000_000, 1)

        self.assertEqual(lines[0]['mate'], 2)
        self.assertEqual(lines[0]['pv'], ['e2e4', 'e7e5', 'd1h5'])
        self.assertEqual(engine.last_nodes, 3000)
        self.assertIn('go nodes 2000000 mate 250', self.heard())

    def test_without_the_stop_the_whole_budget_is_spent(self):
        engine = worker.Engine('engine', hash_mb=16)
        self.addCleanup(engine.close)

        engine.analyse(START_FEN, 2_000_000, 1, mate=0)

        self.assertEqual(engine.last_nodes, 2_000_000)

    def test_the_identity_check_accepts_an_atomic_engine(self):
        self.assertIsNone(worker.check_engine_identity('engine'))


class IdentityTests(unittest.TestCase):
    """The worker refuses to start on an engine for another game."""

    def test_atomic_stockfish_passes(self):
        self.assertIsNone(worker.engine_identity_problem(
            'id name Atomic-Stockfish dev-20261102-7f705c8f\n'
            'id author the Atomic-Stockfish developers\n'
            'option name Hash type spin default 16 min 1 max 33554432\n'
            'uciok\n'))

    def test_a_chess_engine_is_refused(self):
        problem = worker.engine_identity_problem(
            'id name Stockfish 17.1\nuciok\n')
        self.assertIn('Stockfish 17.1', problem)

    def test_fairy_stockfish_on_chess_is_refused(self):
        problem = worker.engine_identity_problem(
            'id name Fairy-Stockfish atomic build\n'
            'option name UCI_Variant type combo default chess var chess '
            'var atomic\nuciok\n')
        self.assertIn('chess', problem)

    def test_a_variant_engine_that_defaults_to_atomic_passes(self):
        self.assertIsNone(worker.engine_identity_problem(
            'id name Fairy-Stockfish atomic\n'
            'option name UCI_Variant type combo default atomic var chess '
            'var atomic\nuciok\n'))

    def test_no_answer_is_refused(self):
        self.assertIn('id name', worker.engine_identity_problem(''))


class _ScriptedEngine:
    """An ``Engine`` whose searches ``behaviour`` decides, one per call."""

    started = 0

    def __init__(self, path, threads=1, hash_mb=256, syzygy=''):
        type(self).started += 1
        self.ready = True
        self.last_nodes = 0

    def analyse(self, fen, nodes, multipv, searchmoves=None, progress=None):
        return self.behaviour(self)

    def close(self):
        pass


class SlotFailureTests(unittest.TestCase):
    """``_analysis_slot`` when a search does not produce a result."""

    def run_slot(self, behaviour, release_answer=(1, '')):
        stop = threading.Event()
        held = worker.HeldLeases()
        submitted, released = [], []
        script = [[{'id': 9, 'fen': START_FEN, 'budget_nodes': 128_000_000,
                    'multipv': 1, 'lease_token': 'tok-9'}]]

        def request_tasks(server, auth, lease_session):
            if not script:
                stop.set()
                return []
            return script.pop(0)

        def submit(server, payload, task_id):
            submitted.append(payload)
            return SimpleNamespace(status_code=200, text='',
                                   json=lambda: {'ok': True})

        def release(server, auth, leases, **kwargs):
            released.append(leases)
            return release_answer

        engine = type('Engine', (_ScriptedEngine,), {
            'started': 0, 'behaviour': staticmethod(behaviour)})
        a = SimpleNamespace(engine='engine', hash=16, syzygy='',
                            S='https://server', no_auto_update=True,
                            once=False)
        with mock.patch.object(worker, 'Engine', engine), \
                mock.patch.object(worker, '_request_tasks', request_tasks), \
                mock.patch.object(worker, '_submit_until_definitive', submit), \
                mock.patch.object(worker, '_release_leases', release), \
                mock.patch.object(worker, 'ENGINE_FAILURE_BACKOFF_SECONDS',
                                  0.01), \
                mock.patch.object(worker, '_heartbeat_loop',
                                  lambda *args: None), \
                redirect_stdout(io.StringIO()) as out:
            worker._analysis_slot(0, a, None, {'machine': 'box-atomicdb'},
                                  {}, 1, stop, False, held=held)
        return submitted, released, held, engine, out.getvalue()

    def test_a_dead_engine_hands_its_lease_back_at_once(self):
        def dies(engine):
            raise worker.EngineExited('the engine stopped in the middle of '
                                      'a search (exit code 1)', 1)

        submitted, released, held, engine, out = self.run_slot(dies)

        self.assertEqual(submitted, [])
        self.assertEqual(released, [[{
            'kind': 'analysis', 'machine': 'box-atomicdb', 'task_id': 9,
            'lease_token': 'tok-9'}]])
        self.assertEqual(held.snapshot(), [])
        self.assertEqual(engine.started, 2, 'the engine was not restarted')
        self.assertIn('handed back', out)

    def test_a_refused_hand_back_keeps_the_lease_for_the_stop(self):
        def dies(engine):
            raise worker.EngineExited('gone', 1)

        _, released, held, _, out = self.run_slot(
            dies, release_answer=(None, 'HTTP 404'))

        self.assertEqual(len(released), 1)
        self.assertEqual([lease['task_id'] for lease in held.snapshot()], [9])
        self.assertIn('when its lease expires', out)

    def test_an_empty_result_is_never_sent(self):
        submitted, released, held, _, out = self.run_slot(lambda engine: [])

        self.assertEqual(submitted, [])
        self.assertEqual([lease['task_id'] for lease in released[0]], [9])
        self.assertEqual(held.snapshot(), [])
        self.assertIn('not sent', out)

    def test_a_mate_stop_sends_the_nodes_it_really_ran(self):
        def mates_early(engine):
            engine.last_nodes = 2_432
            return [{'move': 'e2e4', 'pv': ['e2e4'], 'eval_cp': 9_997,
                     'mate': 2, 'raw': 'info depth 3 seldepth 3 multipv 1 '
                     'score mate 2 nodes 2432 pv e2e4'}]

        submitted, released, held, _, _ = self.run_slot(mates_early)

        self.assertEqual(released, [])
        payload, = submitted
        self.assertEqual(payload['nodes'], 2_432)
        self.assertEqual(json.loads(payload['lines'])[0]['mate'], 2)
        self.assertEqual(held.snapshot(), [])


class DefaultJobsTests(unittest.TestCase):
    """-T without --jobs: one engine of one thread per thread lent."""

    def test_one_job_per_thread(self):
        for total in (1, 2, 4, 8, 16, 24):
            jobs, per_slot, _ = worker.plan_threads(
                total, worker.default_jobs(total, False), False)
            self.assertEqual((jobs, set(per_slot)), (total, {1}))

    def test_the_solver_keeps_its_core(self):
        jobs, per_slot, solver = worker.plan_threads(
            8, worker.default_jobs(8, True), True)
        self.assertEqual((jobs, per_slot, solver), (7, [1] * 7, 1))
        self.assertEqual(worker.default_jobs(1, True), 1)

    def test_a_big_machine_stops_at_the_server_cap(self):
        jobs, per_slot, _ = worker.plan_threads(
            64, worker.default_jobs(64, False), False)
        self.assertEqual(jobs, worker.AUTO_JOBS_MAX)
        self.assertEqual(sum(per_slot), 64)

    def test_the_cap_matches_the_server(self):
        self.assertEqual(worker.AUTO_JOBS_MAX, server_constant(
            'av2-queue/src/consts.rs', 'LEASES_PER_MACHINE'))


class AutoHashTests(unittest.TestCase):
    """--hash not given: the free memory, shared out between the engines."""

    def test_a_roomy_machine_keeps_the_old_default(self):
        self.assertEqual(worker.auto_hash_mb(8, (65536, 48000)), 512)

    def test_the_hash_shrinks_with_the_free_memory(self):
        # 16 GB with 8 GB free, 16 engines: (8000 - 2048 - 16*128) / 16.
        self.assertEqual(worker.auto_hash_mb(16, (16384, 8000)), 128)

    def test_the_margin_is_a_quarter_of_the_ram_up_to_two_gigabytes(self):
        self.assertEqual(worker.memory_margin_mb(4096), 1024)
        self.assertEqual(worker.memory_margin_mb(8192), 2048)
        self.assertEqual(worker.memory_margin_mb(65536), 2048)

    def test_the_automatic_hash_and_the_guard_share_the_margin(self):
        for memory in ((4096, 2560), (8192, 5000), (65536, 40000)):
            total, available = memory
            self.assertEqual(worker.usable_memory_mb(memory),
                             available - worker.memory_margin_mb(total))
        # 4 GB with 2.5 GB free: 2560 - 1024 - 128 = 1408 -> 1024 -> cap 512.
        self.assertEqual(worker.auto_hash_mb(1, (4096, 2560)), 512)
        # 8 GB with 3 GB free, 4 engines: (3072 - 2048 - 4*128) / 4 = 128.
        self.assertEqual(worker.auto_hash_mb(4, (8192, 3072)), 128)
        # 64 GB with 6 GB free, 8 engines: the margin stays at 2 GB, not 8:
        # (6144 - 2048 - 8*128) / 8 = 384 -> 256.
        self.assertEqual(worker.auto_hash_mb(8, (65536, 6144)), 256)

    def test_a_full_machine_still_gets_a_minimal_table(self):
        self.assertEqual(worker.auto_hash_mb(32, (8192, 1000)),
                         worker.AUTO_HASH_MIN_MB)

    def test_unknown_memory_is_sized_as_four_gigabytes(self):
        self.assertEqual(worker.auto_hash_mb(4, (None, None)), 512)
        self.assertEqual(worker.auto_hash_mb(16, (None, None)), 128)

    def test_sizes_are_powers_of_two(self):
        for engines in range(1, 40):
            size = worker.auto_hash_mb(engines, (32768, 20000))
            self.assertEqual(size & (size - 1), 0, size)

    def test_this_machine_can_be_measured_or_says_it_cannot(self):
        total, available = worker.memory_mb()
        if total is not None:
            self.assertGreater(total, 0)
            self.assertGreaterEqual(available, 0)


class StartupTests(unittest.TestCase):
    """What main() decides before the first lease."""

    def run_main(self, *flags, identity=None):
        argv = ['atomicdb_worker.py', '-U', 'user', '-P', 'pass', '-S',
                'https://server', '--engine', 'my-engine',
                '--no-auto-update', '--no-fetch-syzygy', *flags]
        with mock.patch.object(worker.sys, 'argv', argv), \
                mock.patch.object(worker, 'check_engine_identity',
                                  return_value=identity), \
                mock.patch.object(worker, '_file_sha256', return_value=''), \
                mock.patch.object(worker, '_net_sha256', return_value=''), \
                mock.patch.object(worker, 'memory_mb',
                                  return_value=(65536, 48000)), \
                mock.patch.object(worker, '_analysis_slot') as slot, \
                redirect_stdout(io.StringIO()) as out:
            worker.main()
        return slot, out.getvalue()

    def test_a_wrong_engine_stops_the_worker_before_any_lease(self):
        with self.assertRaises(SystemExit) as caught:
            self.run_main(identity='it calls itself "Stockfish 17"')
        self.assertEqual(caught.exception.code, 2)

    def test_t_without_jobs_runs_one_engine_per_thread(self):
        slot, out = self.run_main('-T', '6')
        self.assertEqual(slot.call_count, 6)
        self.assertEqual({call.args[5] for call in slot.call_args_list}, {1})
        self.assertIn('6 jobs of 1 thread ', out)
        self.assertIn('(3072 MB hash in total)', out)

    def test_explicit_jobs_and_hash_are_kept(self):
        slot, out = self.run_main('-T', '6', '--jobs', '1', '--hash', '64')
        self.assertEqual(slot.call_count, 1)
        self.assertEqual(slot.call_args.args[5], 6)
        self.assertEqual(slot.call_args.args[1].hash, 64)


class HashGuardTests(unittest.TestCase):
    """An explicit --hash that the free memory cannot hold (build 2026111102).

    The memory in these tests: 32 GB installed, 10 GB free, so the margin is
    2 GB and 8192 MB are usable.
    """

    MEMORY = (32768, 10240)

    def test_a_hash_that_fits_is_kept(self):
        self.assertEqual(worker.fit_hash(8, 512, self.MEMORY), (8, 512))

    def test_the_old_single_engine_hash_shrinks_per_engine(self):
        # -T 8 --hash 4096 from before 2026111101: 8 x 4396 MB is too much;
        # 8192 / 8 - 300 = 724 -> 512.
        self.assertEqual(worker.fit_hash(8, 4096, self.MEMORY), (8, 512))

    def test_jobs_come_down_when_not_even_the_minimum_fits(self):
        # 8192 / (16 + 300) = 25 engines at most.
        self.assertEqual(worker.fit_hash(32, 4096, self.MEMORY), (25, 16))
        self.assertEqual(worker.fit_hash(32, 4096, (8192, 100)), (1, 16))

    def test_unknown_memory_changes_nothing(self):
        self.assertEqual(worker.fit_hash(8, 4096, (None, None)), (8, 4096))

    def run_main(self, *flags, memory=MEMORY):
        argv = ['atomicdb_worker.py', '-U', 'user', '-P', 'pass', '-S',
                'https://server', '--engine', 'my-engine',
                '--no-auto-update', '--no-fetch-syzygy', *flags]
        with mock.patch.object(worker.sys, 'argv', argv), \
                mock.patch.object(worker, 'check_engine_identity',
                                  return_value=None), \
                mock.patch.object(worker, '_file_sha256', return_value=''), \
                mock.patch.object(worker, '_net_sha256', return_value=''), \
                mock.patch.object(worker, 'memory_mb', return_value=memory), \
                mock.patch.object(worker, '_analysis_slot') as slot, \
                redirect_stdout(io.StringIO()) as out:
            worker.main()
        return slot, out.getvalue()

    def test_main_shrinks_the_hash_and_says_why(self):
        slot, out = self.run_main('-T', '8', '--hash', '4096')
        self.assertEqual(slot.call_count, 8)
        self.assertEqual(slot.call_args.args[1].hash, 512)
        self.assertIn('-T 8 without --jobs runs 8 engines since build '
                      '2026111101, and --hash is per engine.', out)
        self.assertNotIn('per engine since', out)
        self.assertIn('Each engine needs 4096 MB of hash plus 300 MB for the '
                      'net, binary and stacks: 34.3 GB for 8 engines.', out)
        self.assertIn('Free memory now: 10.0 GB; 2.0 GB stays free for the '
                      'rest of the machine, so 8.0 GB is usable.', out)
        self.assertIn('Using --hash 512 MB per engine instead.', out)
        self.assertIn('--jobs 1', out)
        self.assertEqual(out.count('warning:'), 1)

    def test_main_reduces_the_jobs_when_it_must(self):
        slot, out = self.run_main('-T', '32', '--hash', '4096')
        self.assertEqual(slot.call_count, 25)
        self.assertEqual(slot.call_args.args[1].hash, 16)
        self.assertEqual(sum(call.args[5] for call in slot.call_args_list),
                         32)
        self.assertIn('Using 25 jobs of 16 MB each, the most that fit.', out)

    def test_explicit_jobs_are_named_as_such(self):
        slot, out = self.run_main('-T', '8', '--jobs', '4', '--hash', '4096')
        self.assertEqual(slot.call_args.args[1].hash, 1024)
        self.assertIn('--jobs 4 runs 4 engines, and --hash is per engine.',
                      out)
        self.assertNotIn('since build', out)

    def test_one_engine_is_counted_as_one_and_the_margin_is_named(self):
        # 16 GB installed and 2.3 GB free: the 2 GB margin leaves 307 MB,
        # less than one engine's 300 MB plus 256 MB of hash.
        slot, out = self.run_main('-T', '4', '--jobs', '1', '--hash', '256',
                                  memory=(16384, 2355))
        self.assertEqual(slot.call_count, 1)
        self.assertEqual(slot.call_args.args[1].hash, 16)
        warning = [line for line in out.splitlines()
                   if line.startswith('warning:')]
        self.assertEqual(warning, [
            'warning: --jobs 1 runs 1 engine. Each engine needs 256 MB of '
            'hash plus 300 MB for the net, binary and stacks: 556 MB for 1 '
            'engine. Free memory now: 2.3 GB; 2.0 GB stays free for the rest '
            'of the machine, so 307 MB is usable. Using --hash 16 MB per '
            'engine instead. Pass --allow-hash-overcommit to keep --hash as '
            'given.'])
        self.assertNotIn('1 engines', out)
        self.assertNotIn('one big engine', out)

    def test_a_small_machine_keeps_a_quarter_not_two_gigabytes(self):
        # 4 GB installed, 2.5 GB free: the margin is 1 GB, so 1.5 GB is
        # usable and one engine of 256 MB (+300) fits as given.
        self.assertEqual(worker.fit_hash(1, 256, (4096, 2560)), (1, 256))
        slot, out = self.run_main('-T', '2', '--jobs', '1', '--hash', '256',
                                  memory=(4096, 2560))
        self.assertEqual(slot.call_args.args[1].hash, 256)
        self.assertNotIn('warning:', out)

    def test_the_warning_prints_the_margin_it_used(self):
        line = worker.hash_guard_warning(
            '--jobs 4 runs 4 engines', 1024, 4, 4, 64, 4, (4096, 2560),
            True)
        self.assertIn('Free memory now: 2.5 GB; 1.0 GB stays free for the '
                      'rest of the machine, so 1.5 GB is usable.', line)

    def test_the_warning_says_when_nothing_is_left_over(self):
        line = worker.hash_guard_warning(
            '--jobs 2 runs 2 engines', 1024, 2, 1, 16, 1, (16384, 1400),
            True)
        self.assertIn('Free memory now: 1.4 GB; 2.0 GB stays free for the '
                      'rest of the machine, so nothing is left over.', line)
        self.assertIn('2.6 GB for 2 engines', line)
        self.assertIn('Using 1 job of 16 MB each, the most that fit.', line)
        self.assertIn('Pass --jobs 1 for one big engine', line)

    def test_one_big_engine_that_fits_is_left_alone(self):
        slot, out = self.run_main('-T', '8', '--jobs', '1', '--hash', '4096')
        self.assertEqual(slot.call_count, 1)
        self.assertEqual(slot.call_args.args[1].hash, 4096)
        self.assertNotIn('warning:', out)

    def test_the_override_keeps_the_hash(self):
        slot, out = self.run_main('-T', '8', '--hash', '4096',
                                  '--allow-hash-overcommit')
        self.assertEqual(slot.call_count, 8)
        self.assertEqual(slot.call_args.args[1].hash, 4096)
        self.assertNotIn('warning:', out)
