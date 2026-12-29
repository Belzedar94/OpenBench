#!/usr/bin/env python3
"""sqlite-held.py DB COMMAND...: run COMMAND, which reads DB and DB-wal, while a
read transaction on DB stays open, then check the database.

With that transaction open SQLite writes nothing newer into DB than what DB-wal
also holds, and never starts the WAL over, so the two files read during it, in
any order, open as the database at one moment (docs/ops.md, "Backup").  The WAL
grows meanwhile (6 GB in 20 minutes on 29-Dec-2026).  Exit: COMMAND's, or 3 when
PRAGMA quick_check finds something.
"""
import sqlite3
import subprocess
import sys

db, command = sys.argv[1], sys.argv[2:]
c = sqlite3.connect(f"file:{db}?mode=ro", uri=True, isolation_level=None, timeout=60)
c.execute("BEGIN")
c.execute("SELECT count(*) FROM sqlite_schema").fetchone()
rc = subprocess.call(command)
if rc:
    sys.exit(rc)
found = c.execute("PRAGMA quick_check").fetchone()[0]
c.execute("COMMIT")
if found != "ok":
    print(f"{db} fails quick_check: {found}", file=sys.stderr)
    sys.exit(3)