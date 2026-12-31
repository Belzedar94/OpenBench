#!/usr/bin/env python3
"""sqlite-held.py DB COMMAND...: run COMMAND, which reads DB and DB-wal, while a
read transaction on DB stays open.

With that transaction open SQLite writes nothing newer into DB than what DB-wal
also holds, and never starts the WAL over, so the two files read during it, in
any order, open as the database at one moment (docs/ops.md, "Backup").  The WAL
grows meanwhile (1.5 to 6 GB in 20 minutes, 30-Dec-2026).  A quick_check here
would hold it for another hour; restore-drill.sh checks the copy.  Exit:
COMMAND's.
"""
import sqlite3
import subprocess
import sys

db, command = sys.argv[1], sys.argv[2:]
c = sqlite3.connect(f"file:{db}?mode=ro", uri=True, isolation_level=None, timeout=60)
c.execute("BEGIN")
c.execute("SELECT count(*) FROM sqlite_schema").fetchone()
sys.exit(subprocess.call(command))
