"""A move nobody has searched does not beat the lines above it on a claim.

Live on 28-Nov (cz_eclipsia).  Below 14. h5 Qxe5 the whole line read +15.50
for White, nine plies deep, and all of it stood on 18. Ne4 h6: a move nobody
had searched, carrying the number an engine line through it had left there in
August.  At 18. Ne4 (Black to move) the own search's ...d3 had since been
proven lost, and a 128M pass over the unsolved moves, ...h6 among them, had
...Rh4 at 1625 and ...Bd2 at 1751 above three mates for White.  The claim
veto compares a claim with the node's own number, which was still the 1419
of the refuted ...d3, so the 1550 claim beat every measured move.

The certificate of the position's own lines holds against such a claim as it
holds against a floor (see ingest.is_floor).

Values are stored from White's side, so for Black to move lower is better.
"""

import hashlib

from . import ingest, views
from .models import AnalysisTask, Edge, Position
from .testing import TestCase


def _key(name):
    return hashlib.sha256(name.encode()).hexdigest()


def _pos(name, stm='w', **kw):
    return Position.objects.create(
        key=_key(name), fen=f'4k3/8/8/8/8/8/8/4K3 {stm} - - 0 1', **kw)


def _edge(parent, child, uci):
    return Edge.objects.create(parent=parent, move_uci=uci, child=child)


# The restricted pass of the report: two moves in centipawns, then a mate
# for White.  The last line is the bound: no move outside these lines is
# better for Black than it.
_SHOWCASE = [{'move': 'f4h4', 'eval_cp': 1625},
             {'move': 'b4d2', 'eval_cp': 1751},
             {'move': 'b4c3', 'eval_cp': 9985, 'mate': 15}]


def _family(name, claim=1550, claim_nodes=0, best_move='d4d3',
            showcase=_SHOWCASE, lines_informed=True):
    """18. Ne4 of the report, Black to move, and five of its moves.

    ``d4d3`` (the own search's move) is proven lost; ``h7h6`` carries a
    seeded ``claim`` outside the lines; ``f4h4`` and ``b4d2`` head the lines
    with the numbers the pass seeded on them; ``a7a6`` is unopened.
    """
    node = _pos(f'{name}-N', 'b', eval_cp=1419, best_move=best_move,
                nodes_invested=256_649_947, expanded=True,
                last_analysis=showcase)
    _edge(node, _pos(f'{name}-d3', 'w', status='WHITE_WIN'), 'd4d3')
    claimed = _pos(f'{name}-h6', 'w', eval_cp=claim,
                   nodes_invested=claim_nodes)
    _edge(node, claimed, 'h7h6')
    _edge(node, _pos(f'{name}-Rh4', 'w',
                     eval_cp=1625 if lines_informed else None), 'f4h4')
    _edge(node, _pos(f'{name}-Bd2', 'w',
                     eval_cp=1751 if lines_informed else None), 'b4d2')
    _edge(node, _pos(f'{name}-a6', 'w'), 'a7a6')
    ingest.backup_backed_evals([node.key])
    node.refresh_from_db()
    claimed.refresh_from_db()
    return node, claimed


class ClaimCertificateTests(TestCase):

    def test_a_claim_outside_the_lines_does_not_beat_them(self):
        node, claimed = _family('OUTSIDE')

        self.assertTrue(ingest.is_unsearched_claim(
            claimed.status, claimed.nodes_invested, claimed.backed_eval,
            claimed.eval_cp))
        # Before the rule: (1550, 'h7h6'), standing on nothing.
        self.assertEqual((node.backed_eval, node.backed_move), (1625, 'f4h4'))
        self.assertTrue(ingest.refuses_floor(node, claimed, 'h7h6'))

    def test_the_search_that_would_settle_it_is_bought(self):
        node, claimed = _family('BOUGHT')

        task = AnalysisTask.objects.get(position=claimed)
        self.assertEqual(task.budget_nodes, ingest.REQUEST_BUDGET_LADDER[0])
        self.assertEqual(task.source, AnalysisTask.Source.FILL)

    def test_a_claim_that_respects_the_bound_still_travels(self):
        # Worse for Black than the last line (1751 with two lines), so
        # nothing is contradicted, and with the lines' own moves not valued
        # it is Black's best row.
        node, claimed = _family('RESPECTS', claim=1800, lines_informed=False,
                                showcase=_SHOWCASE[:2])

        self.assertEqual((node.backed_eval, node.backed_move), (1800, 'h7h6'))
        self.assertFalse(ingest.refuses_floor(node, claimed, 'h7h6'))

    def test_a_claim_on_the_own_search_move_is_exempt(self):
        # The own search is the value of its move until the move is searched,
        # as the claim veto already holds.
        node, claimed = _family('OWN', best_move='h7h6')

        self.assertEqual((node.backed_eval, node.backed_move), (1550, 'h7h6'))
        self.assertFalse(ingest.refuses_floor(node, claimed, 'h7h6'))

    def test_once_the_move_is_searched_its_value_backs_up(self):
        # What is refused is the absence of a search, never its size.
        node, claimed = _family('SEARCHED', claim_nodes=128_000_000)

        self.assertEqual((node.backed_eval, node.backed_move), (1550, 'h7h6'))
        self.assertFalse(ingest.refuses_floor(node, claimed, 'h7h6'))

    def test_without_two_lines_there_is_no_certificate_to_hold(self):
        # A single line bounds nothing (see _showcase_bound), so the rules
        # of before decide alone: under partial coverage the directional
        # guard keeps the own number, which no move beats for Black.
        node, claimed = _family('SINGLE', showcase=_SHOWCASE[:1])

        self.assertEqual((node.backed_eval, node.backed_move), (1419, None))
        self.assertFalse(ingest.refuses_floor(node, claimed, 'h7h6'))

    def test_the_sweep_sees_the_old_value_as_stale(self):
        # A row written before the rule is one the backup now rewrites, so
        # sweep_stale_backed repairs it like any other stale row.
        node, claimed = _family('SWEEP')
        Position.objects.filter(key=node.key).update(
            backed_eval=1550, backed_move='h7h6', backed_plies=1,
            backed_nodes=0)

        stale = ingest.stale_backed_rows([node.key])
        self.assertEqual(stale[node.key][0], (1550, 'h7h6', 1, 0))
        self.assertEqual(stale[node.key][1][:2], (1625, 'f4h4'))
        ingest.backup_backed_evals([node.key])

        node.refresh_from_db()
        self.assertEqual((node.backed_eval, node.backed_move), (1625, 'f4h4'))


class ClaimRowTests(TestCase):
    """The table and the arrow tell the same story as the header."""

    def test_the_row_keeps_its_place_and_says_why(self):
        node, claimed = _family('ROW')
        rows = views._child_moves(node)
        by_move = {row['uci']: row for row in rows}

        self.assertEqual(rows[0]['uci'], 'h7h6')
        self.assertTrue(by_move['h7h6']['floor'])
        self.assertEqual(by_move['h7h6']['claim'], views._REFUSED_CLAIM_NOTE)
        self.assertFalse(by_move['f4h4']['floor'])

    def test_the_arrow_points_at_the_move_the_header_stands_on(self):
        node, claimed = _family('ARROW')

        self.assertEqual(
            views._arrow_move(views._child_moves(node), node), 'f4h4')
