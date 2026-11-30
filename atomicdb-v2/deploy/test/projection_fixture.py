"""v1 rows for the cut-over import test (projection_import_check.sh, CI):
Django's own models on Postgres, so the export SQL runs against v1's real
schema.

    python projection_fixture.py seed      # the "bulk era": rows backdated 1 h
    python projection_fixture.py mutate1   # between the bulk and the refresh
    python projection_fixture.py mutate2   # between the refresh and the pause
    python projection_fixture.py compare META.sqlite

Run from the repository root (DJANGO_SETTINGS_MODULE=OpenSite.settings).
"""
import hashlib
import os
import sqlite3
import sys
from datetime import timedelta

sys.path.insert(0, os.getcwd())
os.environ.setdefault("DJANGO_SETTINGS_MODULE", "OpenSite.settings")
import django  # noqa: E402

django.setup()
from django.db import connection  # noqa: E402
from django.utils import timezone  # noqa: E402

from atomicdb.models import (  # noqa: E402
    AnalysisTask, Campaign, CampaignVote, ClosureProvenance, DBEvent, Position,
    RequestLog, RequestNotification, WorkerPing)


def key(i):
    return hashlib.sha256(str(i).encode()).hexdigest()


def pos(i):
    p, _ = Position.objects.get_or_create(key=key(i), defaults={"fen": "fen %d" % i})
    return p


def close(i, source):
    """v1's closure emitter: the event, then the provenance (same order)."""
    DBEvent.objects.create(kind="NODE_CLOSED", payload={"key": key(i), "status": "WHITE_WIN", "closure": "MINIMAX", "source": source})
    ClosureProvenance.objects.update_or_create(key=key(i), defaults={"status": "WHITE_WIN", "closure": "MINIMAX", "source": source, "closed_at": timezone.now()})


def seed():
    old = timezone.now() - timedelta(hours=1)
    for i in range(1, 41):
        t = AnalysisTask.objects.create(position=pos(i), budget_nodes=1000, source="USER", requested_by="alice" if i % 2 else "bob",
                                        state="COMPLETED" if i <= 30 else "PENDING", machine="box%d" % (i % 3) if i <= 30 else "",
                                        delivered_by="carol" if i <= 30 else "", nodes_searched=1000 if i <= 30 else 0,
                                        completed=old if i <= 30 else None)
        RequestNotification.objects.create(username="alice" if i % 2 else "bob", position=t.position, task=t, seen=i % 4 == 0)
        RequestLog.objects.create(ip="10.0.0.%d" % i, position=t.position)
        close(i, "USER")
        DBEvent.objects.create(kind="DEBT_ENQUEUED", payload={"created": i})
    c = Campaign.objects.create(name="Line", root=pos(1), state="ACTIVE", votes=1)
    CampaignVote.objects.create(campaign=c, token="a")
    WorkerPing.objects.create(machine="box0", user="carol", threads=8)
    # The bulk era: everything an hour old, so that the watermarks fall
    # after these rows.
    AnalysisTask.objects.update(created=old)
    RequestNotification.objects.update(created=old)
    RequestLog.objects.update(created=old)
    DBEvent.objects.update(ts=old)
    ClosureProvenance.objects.update(closed_at=old)


def mutate1():
    # Open tasks: 31 completed, 32 cancelled, 33 deleted (withdrawn); new 41.
    now = timezone.now()
    AnalysisTask.objects.filter(id=31).update(state="COMPLETED", machine="box1", delivered_by="carol", nodes_searched=500, completed=now)
    AnalysisTask.objects.filter(id=32).update(state="CANCELLED", completed=now)
    AnalysisTask.objects.filter(id=33).delete()
    t = AnalysisTask.objects.create(position=pos(41), budget_nodes=1000, source="AUTO", state="LEASED", machine="box2")
    # alice saw 1 and 3 (below the notification watermark).
    RequestNotification.objects.filter(id__in=[1, 3]).update(seen=True)
    RequestNotification.objects.create(username="dora", position=t.position, task=t)
    RequestLog.objects.create(ip="10.1.0.1", position=pos(1))   # later: the first request stays
    RequestLog.objects.create(ip="10.1.0.2", position=pos(41))
    close(5, "AUTO")    # closed again: provenance overwritten
    close(41, "FILL")
    CampaignVote.objects.create(campaign=Campaign.objects.get(name="Line"), token="b")
    Campaign.objects.filter(name="Line").update(votes=2)


def mutate2():
    now = timezone.now()
    AnalysisTask.objects.filter(id=41).update(state="COMPLETED", delivered_by="erin", nodes_searched=700, completed=now)
    AnalysisTask.objects.filter(id=34).delete()
    AnalysisTask.objects.filter(id=32).update(state="PENDING", completed=None)   # undo of the cancel
    RequestNotification.objects.filter(username="bob", seen=False).update(seen=True)   # bob's button
    close(42, "USER")
    WorkerPing.objects.filter(machine="box0").delete()
    WorkerPing.objects.create(machine="box9", user="erin", threads=4)


def compare(meta):
    """Every projected table equals v1's rows (the columns the pages read)."""
    m = sqlite3.connect(meta)
    cur = connection.cursor()
    checks = [
        ("task", "SELECT id, state, coalesce(delivered_by, ''), nodes_searched, completed IS NULL FROM atomicdb_analysistask",
         "SELECT id, state, delivered_by, nodes_searched, completed IS NULL FROM task"),
        ("notification", "SELECT id, username, seen::int FROM atomicdb_requestnotification", "SELECT id, username, seen FROM notification"),
        ("db_event", "SELECT id, kind FROM atomicdb_dbevent", "SELECT id, kind FROM db_event"),
        ("closure_provenance", "SELECT key, source FROM atomicdb_closureprovenance", "SELECT key, source FROM closure_provenance"),
        ("request_first", "SELECT position_id, floor(extract(epoch FROM min(created)) * 1000)::bigint FROM atomicdb_requestlog GROUP BY 1",
         "SELECT key, first FROM request_first"),
        ("campaign", "SELECT id, votes FROM atomicdb_campaign", "SELECT id, votes FROM campaign"),
        ("campaign_vote", "SELECT id, token FROM atomicdb_campaignvote", "SELECT id, token FROM campaign_vote"),
        ("worker_ping", "SELECT machine, \"user\" FROM atomicdb_workerping", "SELECT machine, user FROM worker_ping"),
    ]
    bad = 0
    for name, pg, lite in checks:
        cur.execute(pg)
        a = sorted(tuple(int(x) if isinstance(x, bool) else x for x in r) for r in cur.fetchall())
        b = sorted(tuple(r) for r in m.execute(lite).fetchall())
        if a != b:
            bad += 1
            print("DIFFERS %s\n  v1:   %s\n  meta: %s" % (name, a, b))
        else:
            print("equal %-20s %d rows" % (name, len(a)))
    # The totals the pages read, recomputed from the tasks.
    tot = dict(m.execute("SELECT delivered_by, SUM(nodes) FROM contrib_total WHERE delivered_by <> '' GROUP BY delivered_by").fetchall())
    want = {"carol": 30 * 1000 + 500, "erin": 700}
    if tot != want:
        bad += 1
        print("DIFFERS contrib_total %s != %s" % (tot, want))
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    {"seed": seed, "mutate1": mutate1, "mutate2": mutate2}.get(sys.argv[1], lambda: compare(sys.argv[2]))()
