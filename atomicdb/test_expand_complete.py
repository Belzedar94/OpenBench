"""A node whose move list is completed outside ``expand`` is marked expanded.

``expand`` is not the only writer of edges: a click, the move list,
``api/request-children``, the Verify PV walk and the links at birth or on
view write them one at a time, and left the node at ``expanded=False``.  The
status cascade never reads "every move loses" on such a node
(§ logic.backup_status), so a node whose every reply was already closed
stayed open until its own search landed (Eclipsia, 28-Nov: 729bde46...
stayed open 75 s).  Now the node is marked expanded as soon as it has an
edge on every legal move, and closes at once when its replies allow; with
one legal move still without an edge nothing changes.
"""

from django.core.cache import cache
from django.test import Client
from unittest import mock

from . import ingest, logic
from .models import AnalysisTask, Edge, Position
from .testing import TestCase, worker_account

CHILDREN = '/atomicdb/api/request-children'


def _after(fen, *ucis):
    for uci in ucis:
        fen = logic.apply_move(fen, uci)
    return fen


START = logic.start_fen()
# 1.e4: Black to move.  Every reply closed as a White win makes it a loss for
# the side to move, which only an expanded node can say.
AFTER_E4 = _after(START, 'e2e4')


def _close_as_white_win(keys):
    Position.objects.filter(key__in=list(keys)).update(
        status='WHITE_WIN', closure='MINIMAX',
        clock_slack=logic.CLOCK_SLACK_MAX)


class _Fixture(TestCase):

    def setUp(self):
        cache.clear()
        self.root = ingest.get_or_create_position(START)
        self.parent = ingest.get_or_create_position(AFTER_E4)
        Edge.objects.get_or_create(parent=self.root, move_uci='e2e4',
                                   defaults={'child': self.parent})
        self.legal = list(logic.legal_moves(AFTER_E4))
        self.children = {
            uci: ingest.get_or_create_position(_after(AFTER_E4, uci))
            for uci in self.legal}

    def _parent(self):
        return Position.objects.get(key=self.parent.key)

    def _link(self, ucis):
        for uci in ucis:
            Edge.objects.get_or_create(
                parent=self.parent, move_uci=uci,
                defaults={'child': self.children[uci]})


class MarkExpandedIfCompleteTests(_Fixture):

    def test_one_legal_move_without_an_edge_leaves_the_node_as_it_was(self):
        self._link(self.legal[:-1])

        self.assertFalse(ingest.mark_expanded_if_complete(self._parent()))
        self.assertFalse(self._parent().expanded)

    def test_an_edge_on_every_legal_move_marks_it_once(self):
        self._link(self.legal)
        edges_before = Edge.objects.count()
        positions_before = Position.objects.count()

        self.assertTrue(ingest.mark_expanded_if_complete(self._parent()))
        self.assertTrue(self._parent().expanded)
        # Nothing written but the mark.
        self.assertEqual(Edge.objects.count(), edges_before)
        self.assertEqual(Position.objects.count(), positions_before)
        self.assertFalse(ingest.mark_expanded_if_complete(self._parent()))

    def test_a_closed_node_is_left_alone(self):
        self._link(self.legal)
        Position.objects.filter(key=self.parent.key).update(status='DRAW')

        self.assertFalse(ingest.mark_expanded_if_complete(self._parent()))
        self.assertFalse(self._parent().expanded)

    def test_a_stale_row_does_not_mark_a_node_closed_meanwhile(self):
        self._link(self.legal)
        stale = self._parent()
        Position.objects.filter(key=self.parent.key).update(
            status='WHITE_WIN', closure='MINIMAX')

        self.assertFalse(ingest.mark_expanded_if_complete(stale))
        self.assertFalse(self._parent().expanded)

    def test_the_side_effects_of_expand_on_the_children(self):
        self._link(self.legal)
        dead, unmarked = self.children['e7e5'], self.children['d7d5']
        Position.objects.filter(key=dead.key).update(priority=ingest.DEAD)
        Position.objects.filter(key=unmarked.key).update(reachable=False)
        Position.objects.filter(key=self.parent.key).update(reachable=True)

        ingest.mark_expanded_if_complete(self._parent())

        self.assertEqual(Position.objects.get(key=dead.key).priority, 0.0)
        self.assertTrue(Position.objects.get(key=unmarked.key).reachable)


class RequestChildrenCompletesTests(_Fixture):

    def setUp(self):
        super().setUp()
        worker_account('wolfram', 'p')

    def _request(self):
        response = Client().post(CHILDREN, {
            'fen': AFTER_E4, 'username': 'wolfram', 'password': 'p'},
            REMOTE_ADDR='10.0.0.1')
        self.assertEqual(response.status_code, 200)
        return response.json()

    def test_every_reply_closed_closes_the_parent_without_its_search(self):
        _close_as_white_win(c.key for c in self.children.values())

        payload = self._request()

        self.assertEqual(payload['counts'], {'queued': 0,
                                             'closed': len(self.legal)})
        parent = self._parent()
        self.assertTrue(parent.expanded)
        self.assertEqual(parent.status, 'WHITE_WIN')
        self.assertEqual(parent.closure, 'MINIMAX')
        self.assertFalse(AnalysisTask.objects.filter(
            position_id=self.parent.key).exists())

    def test_already_linked_replies_complete_the_parent_too(self):
        self._link(self.legal)
        _close_as_white_win(c.key for c in self.children.values())

        self._request()

        self.assertEqual(self._parent().status, 'WHITE_WIN')

    @mock.patch('atomicdb.views.CHILDREN_REQUEST_CAP', 0)
    def test_one_reply_without_an_edge_keeps_the_parent_open(self):
        missing = self.legal[-1]
        self.children.pop(missing).delete()
        _close_as_white_win(c.key for c in self.children.values())

        payload = self._request()

        self.assertEqual(payload['counts']['batch-cap'], 1)
        parent = self._parent()
        self.assertFalse(Edge.objects.filter(parent=parent,
                                             move_uci=missing).exists())
        self.assertFalse(parent.expanded)
        self.assertEqual(parent.status, 'UNKNOWN')

    def test_an_open_reply_completes_the_list_but_closes_nothing(self):
        missing = self.legal[-1]
        self.children.pop(missing).delete()
        _close_as_white_win(c.key for c in self.children.values())

        payload = self._request()

        self.assertEqual(len(payload['queued']), 1)
        parent = self._parent()
        self.assertTrue(parent.expanded)
        self.assertEqual(parent.status, 'UNKNOWN')


class ClickCompletesTests(_Fixture):

    def _goto(self, parent, uci):
        response = Client().get(f'/atomicdb/goto/{parent.key}/{uci}/')
        self.assertEqual(response.status_code, 302)

    def test_the_click_on_the_last_move_closes_the_parent(self):
        _close_as_white_win(c.key for c in self.children.values())
        self._link(self.legal[:-1])
        self.assertEqual(self._parent().status, 'UNKNOWN')

        self._goto(self.parent, self.legal[-1])

        parent = self._parent()
        self.assertTrue(parent.expanded)
        self.assertEqual(parent.status, 'WHITE_WIN')

    def test_a_click_on_an_edge_that_exists_does_not_look(self):
        self._link(self.legal)
        with mock.patch.object(ingest, 'mark_expanded_if_complete',
                               wraps=ingest.mark_expanded_if_complete) as mark:
            self._goto(self.parent, self.legal[0])
        mark.assert_not_called()

    def test_a_node_born_with_every_child_closed_closes_at_birth(self):
        """The links at birth complete the new node's list (§
        link_existing_children): it closes with no search of its own."""
        _close_as_white_win(c.key for c in self.children.values())
        Edge.objects.filter(parent=self.root).delete()
        self.parent.delete()

        self._goto(self.root, 'e2e4')

        node = Position.objects.get(key=logic.key_of(AFTER_E4))
        self.assertTrue(node.expanded)
        self.assertEqual(node.status, 'WHITE_WIN')
        self.assertEqual(Edge.objects.filter(parent=node).count(),
                         len(self.legal))
