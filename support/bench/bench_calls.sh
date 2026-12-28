#!/usr/bin/env sh
# Replay the overview's SQL and the correlated tool-count lookup on a fresh 100k-row fixture.
# Usage: bench_calls.sh [before|after|compare] [baseline-git-ref]
set -eu
root=$(CDPATH="" cd -- "$(dirname -- "$0")/../.." && pwd)
python3 -I - "$root" "${1:-compare}" "${2:-5b5afe1}" <<'PY'
import math
import re
import sqlite3
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

root, mode, ref = Path(sys.argv[1]), sys.argv[2], sys.argv[3]
if mode not in {"before", "after", "compare"}:
    sys.exit("usage: bench_calls.sh [before|after|compare] [baseline-git-ref]")

# Run exactly the overview's SELECT statements; fail if the source layout changes.
overview_path = "server/src/store/overview.rs"
calls_path = "server/src/store/llm_calls.rs"

def tool_lookup(source):
    subquery = re.search(
        r'CASE WHEN r\.run_id IS NOT NULL THEN \(\s*(SELECT COUNT\(\*\).*?)\s*\) END AS launched_tool_count',
        source, re.S)[1]
    subquery = re.sub(r'\bl\.', 'c.', subquery)
    return f"""SELECT ({subquery}) FROM llm_calls c
               WHERE c.conversation_id = 'bench' ORDER BY c.created_at_ms DESC LIMIT 50"""
end = 1_735_689_600_000
start = end - 7 * 86_400_000
migrations = sorted((root / "server/migrations").glob("[0-9]*.sql"))
index = next((path for path in migrations if path.name.startswith("0015_")), None)

def statements(source):
    fragments = {name: re.search(r'const ' + name + r': &str = "([^"]+)";', source)[1]
                 for name in ("SPEED_SQL", "FRESH_INPUT_SQL")}
    fragments["cost"] = re.search(r'fn cost_sql\(\) -> String \{\s*format!\(\s*"([^"]+)"', source)[1].format(**fragments)
    fragments["predicate"] = "c.call_id NOT LIKE ? || '%' AND c.created_at_ms >= ? AND c.created_at_ms < ?"
    fragments["bucket_ms"] = 86_400_000
    costs = re.search(r'fn overview_cost_columns\(.*?\{\s*format!\(\s*"([^"]+)"', source)
    if costs:
        fragments["cost_columns"] = costs[1].format(**fragments)
    queries = re.findall(r'let (\w+)_sql = format!\(\s*"(SELECT\b[^"]+)"', source)
    if len(queries) not in {2, 6}:
        raise ValueError(f"unexpected overview SQL count: {len(queries)}")
    return [(name, sql.format(**fragments)) for name, sql in queries]

def seeded(path):
    db = sqlite3.connect(path)
    db.execute("PRAGMA foreign_keys = ON")
    db.execute("PRAGMA journal_mode = WAL")
    db.execute("PRAGMA temp_store = MEMORY")
    for migration in migrations:
        if int(migration.name.split("_", 1)[0]) > 14:
            break
        db.executescript(migration.read_text())
    db.executescript("""
    INSERT INTO conversations(conversation_id, updated_at_ms) VALUES ('bench', 0);
    INSERT INTO conversation_checkpoints(conversation_id, state_digest, created_at_ms)
        VALUES ('bench', zeroblob(32), 0);
    INSERT INTO runs(run_id, conversation_id, base_checkpoint_id, head_checkpoint_id,
                     run_kind, status, created_at_ms, updated_at_ms)
        VALUES ('run', 'bench', 1, 1, 'root', 'completed', 0, 0);
    WITH RECURSIVE ids(n) AS (VALUES(0) UNION ALL SELECT n+1 FROM ids WHERE n<999)
    INSERT INTO tool_rounds(round_id, run_id, base_checkpoint_id, assistant_json,
                            status, created_at_ms, updated_at_ms)
        SELECT 'round-' || n, 'run', 1, '{}', 'completed', 0, 0 FROM ids;
    INSERT INTO model_prices(provider_url, model_id, input_per_million, output_per_million, currency, updated_at_ms)
        VALUES ('https://bench.invalid', 'model-0', 2, 5, 'USD', 0),
               ('https://bench.invalid', 'model-1', 3, 7, 'CNY', 0);
    """)
    seed = "WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<100000)"
    db.execute(seed + """
        INSERT INTO llm_calls(call_id, run_id, conversation_id, provider_call_index, model_hash,
            provider_type, provider_url, request_type, request_url, model_id, display_name,
            status, created_at_ms, ttft_ms, duration_ms, input_tokens, cache_read_tokens,
            cache_write_tokens, output_tokens, message_count, tool_count, detailed)
        SELECT 'call-' || n, 'run', 'bench', n, 'hash-' || (n % 3),
               'openai-responses', 'https://bench.invalid',
               CASE WHEN n % 4 = 0 THEN 'anthropic' ELSE 'openai-responses' END,
               'https://bench.invalid/v1', 'model-' || (n % 3), 'bench',
               CASE WHEN n % 17 = 0 THEN 'running' WHEN n % 7 = 0 THEN 'error' ELSE 'completed' END,
               ? - n * 5000, 30 + n % 100, 200 + n % 50, 700 + n % 30, 320, 12, 60, 1, 1, 0
        FROM ids
    """, (end,))
    db.execute(seed + """
        INSERT INTO tool_round_calls(round_id, call_index, call_id, model_call_id, name, arguments_json, status)
        SELECT 'round-' || ((n - 1) / 100), n, 'tool-' || n, 'call-' || n,
               'Fixture', '{}', 'completed' FROM ids
    """)
    db.commit()
    db.execute("ANALYZE")
    db.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchall()
    return db

def measure(fn, iterations):
    fn()
    timings = []
    for _ in range(iterations):
        t = time.perf_counter()
        fn()
        timings.append((time.perf_counter() - t) * 1000)
    return statistics.median(timings)

def canonical(db, queries):
    results = {name: [dict(row) for row in db.execute(sql, ("model-test-", start, end))]
               for name, sql in queries}
    totals = results.pop("call")[0]
    series = results.pop("series")
    series.sort(key=lambda row: row["bucket_start_ms"])
    if "token" in results:
        totals.update(results.pop("token")[0])
        totals["unpriced_calls"] = results.pop("unpriced")[0]["unpriced"]
        costs = results.pop("totals_cost")
        series_cost = results.pop("series_cost")
    else:
        def costs_in(row):
            pairs = [("CNY", row.pop("cost_cny")), ("USD", row.pop("cost_usd"))]
            return [{"currency": currency, "amount": amount}
                    for currency, amount in pairs if amount is not None]

        costs = costs_in(totals)
        series_cost = [dict(cost, bucket_start_ms=row["bucket_start_ms"])
                       for row in series for cost in costs_in(row)]
    series_cost.sort(key=lambda row: (row["bucket_start_ms"], row["currency"]))
    return dict(totals=totals, totals_cost=costs, series=series, series_cost=series_cost)

def equivalent(a, b):
    if isinstance(a, dict):
        return a.keys() == b.keys() and all(equivalent(v, b[k]) for k, v in a.items())
    if isinstance(a, list):
        return len(a) == len(b) and all(equivalent(x, y) for x, y in zip(a, b))
    if isinstance(a, float):
        return math.isclose(a, b, rel_tol=1e-12, abs_tol=1e-12)
    return a == b

def report(db, label, queries, lookup):
    db.row_factory = sqlite3.Row
    print(f"{label}: overview {len(queries)} scans, median {measure(lambda: canonical(db, queries), 7):.2f} ms")
    print(f"{label}: 50 tool counts, median {measure(lambda: db.execute(lookup).fetchall(), 5):.2f} ms")
    plan = [row[3] for row in db.execute("EXPLAIN QUERY PLAN " + lookup)]
    for step in plan:
        print("  " + step)
    assert all(row[0] == 1 for row in db.execute(lookup)), "incorrect launched-tool count"
    if label == "After":
        assert any("idx_tool_round_calls_model_call_id" in step for step in plan), plan
        assert not any(step.startswith(("SCAN tc", "SCAN tr")) for step in plan), plan
    return canonical(db, queries)

bench_root = Path(tempfile.gettempdir()) / "cursor-byok" / "bench"
bench_root.mkdir(parents=True, exist_ok=True)
with tempfile.TemporaryDirectory(prefix="byok-calls-bench-", dir=bench_root) as temp:
    path = Path(temp) / "bench.db"
    db = seeded(path)
    print(f"SQLite {sqlite3.sqlite_version}: 100000 calls and 100000 tool calls, seven-day window")
    before = None
    if mode != "after":
        overview, calls = (subprocess.check_output(
            ["git", "-C", root, "show", f"{ref}:{source}"], text=True)
            for source in (overview_path, calls_path))
        before = report(db, "Before", statements(overview), tool_lookup(calls))
        print(f"Before: {path.stat().st_size:,} database bytes")
    if mode != "before":
        if not index:
            sys.exit("index migration 0015 has not been added")
        db.executescript(index.read_text())
        db.execute("ANALYZE")
        db.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchall()
        after = report(db, "After", statements((root / overview_path).read_text()),
                       tool_lookup((root / calls_path).read_text()))
        print(f"After: {path.stat().st_size:,} database bytes")
        if before is not None:
            assert equivalent(before, after), "overview SQL results changed"
            print("Overview totals, prices, and buckets are equivalent within float tolerance.")
    db.close()
PY
