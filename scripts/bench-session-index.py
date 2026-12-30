"""Compare synthetic session summaries only. No production files or dependencies."""
import json
import math
import os
import sqlite3
import tempfile
import time
from contextlib import closing
from pathlib import Path

SAMPLES = 21
ROWS = [
    (i, f"session {i} {'needle' if i % 40 == 0 else 'other'}", "offline", i)
    for i in range(1000)
]


def measure(label, operation):
    samples = []
    for i in range(SAMPLES + 1):
        start = time.perf_counter_ns()
        operation(i)
        if i:
            samples.append((time.perf_counter_ns() - start) // 1000)
    samples.sort()
    print(label, SAMPLES, samples[SAMPLES // 2], samples[math.ceil(.95 * SAMPLES) - 1], sep=",")


def main(root):
    index = root / "index.json"
    database = root / "index.db"

    def write_json(rows):
        temp = index.with_suffix(".tmp")
        with temp.open("w") as out:
            out.write(json.dumps(rows, separators=(",", ":")))
            out.flush()
            os.fsync(out.fileno())
        os.replace(temp, index)
        fd = os.open(root, os.O_RDONLY)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)

    def connect():
        conn = sqlite3.connect(database)
        conn.execute("PRAGMA synchronous=FULL")
        return conn

    def rebuild_sql(_):
        with closing(connect()) as conn, conn:
            conn.execute("BEGIN")
            conn.execute("DROP TABLE IF EXISTS sessions")
            conn.execute("CREATE TABLE sessions(id INTEGER PRIMARY KEY, title TEXT, model TEXT, updated INTEGER)")
            conn.executemany("INSERT INTO sessions VALUES (?,?,?,?)", ROWS)
            conn.execute("CREATE INDEX recent ON sessions(updated DESC)")

    def read_json(query):
        rows = json.loads(index.read_bytes())
        return sorted((row for row in rows if query in row[1]), key=lambda row: -row[3])[:20]

    def read_sql(query):
        with closing(connect()) as conn:
            sql = "SELECT * FROM sessions"
            if query:
                sql += " WHERE instr(title, ?)"
            return conn.execute(sql + " ORDER BY updated DESC LIMIT 20", (query,) if query else ()).fetchall()

    def update_json(i):
        rows = json.loads(index.read_bytes())
        rows[0][3] = len(rows) + i
        write_json(rows)

    def update_sql(i):
        with closing(connect()) as conn, conn:
            conn.execute("UPDATE sessions SET updated=? WHERE id=0", (len(ROWS) + i,))

    print("operation,samples,p50_us,p95_us")
    measure("json_rebuild", lambda _: write_json(ROWS))
    measure("sqlite_rebuild", rebuild_sql)
    for label, query in (("open_recent", ""), ("open_search", "needle")):
        measure("json_" + label, lambda _: read_json(query))
        measure("sqlite_" + label, lambda _: read_sql(query))
        assert read_json(query) == list(map(list, read_sql(query)))
    measure("json_update", update_json)
    measure("sqlite_update", update_sql)
    assert read_json("") == list(map(list, read_sql("")))


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        main(Path(directory))
