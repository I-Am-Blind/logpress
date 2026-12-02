"""Can block_templates answer the question rollup_1m_template answers?

The alert-shaped question is "how many rows did template T produce in the last
five minutes". rollup_1m_template answers it exactly. block_templates knows
(block, template) -> n and the block's [ts_min, ts_max], so for a window it can
only attribute a straddling block proportionally. This measures how wrong that
is on a real store.
"""
import os
import random
import sqlite3
import sys
import time

store = sys.argv[1]
window_min = int(sys.argv[2]) if len(sys.argv) > 2 else 5
random.seed(1729)

meta = sqlite3.connect(f"file:{store}/meta.db?mode=ro", uri=True)
days = sorted(f for f in os.listdir(store) if f.startswith("logs-") and f.endswith(".db"))

# Every block, with its span and its per-template counts.
blocks = []            # (ts_min, ts_max, {template_id: n})
for name in days:
    c = sqlite3.connect(f"file:{store}/{name}?mode=ro", uri=True)
    rows = dict(c.execute("SELECT id, ts_min FROM blocks").fetchall())
    spans = dict(c.execute("SELECT id, ts_max FROM blocks").fetchall())
    per = {}
    for bid, tid, n in c.execute("SELECT block_id, template_id, n FROM block_templates"):
        per.setdefault(bid, {})[tid] = n
    for bid, lo in rows.items():
        blocks.append((lo, spans[bid], per.get(bid, {})))
    c.close()
blocks.sort()

spans_s = sorted((hi - lo) / 1e9 for lo, hi, _ in blocks)
print(f"blocks={len(blocks)} "
      f"span_seconds min={spans_s[0]:.1f} median={spans_s[len(spans_s)//2]:.1f} "
      f"max={spans_s[-1]:.1f}")

lo_all = min(b[0] for b in blocks)
hi_all = max(b[1] for b in blocks)
W = window_min * 60 * 10**9

templates = [t for (t,) in meta.execute(
    "SELECT template_id FROM rollup_1m_template GROUP BY template_id "
    "ORDER BY sum(n) DESC LIMIT 200")]

exact_matches = 0
errors = []
rel_errors = []
nonzero = 0
t_roll = t_blk = 0.0
for _ in range(200):
    tid = random.choice(templates)
    start = random.randrange(lo_all, max(lo_all + 1, hi_all - W))
    b0 = start // (60 * 10**9)
    b1 = (start + W) // (60 * 10**9)

    t0 = time.perf_counter()
    (truth,) = meta.execute(
        "SELECT coalesce(sum(n),0) FROM rollup_1m_template "
        "WHERE template_id = ?1 AND bucket_min >= ?2 AND bucket_min <= ?3",
        (tid, b0, b1)).fetchone()
    t_roll += time.perf_counter() - t0

    win_lo, win_hi = b0 * 60 * 10**9, (b1 + 1) * 60 * 10**9 - 1
    t0 = time.perf_counter()
    est = 0.0
    for lo, hi, per in blocks:
        if hi < win_lo or lo > win_hi:
            continue
        n = per.get(tid)
        if not n:
            continue
        span = max(1, hi - lo)
        overlap = min(hi, win_hi) - max(lo, win_lo) + 1
        est += n * overlap / span
    t_blk += time.perf_counter() - t0

    if truth:
        nonzero += 1
        rel_errors.append(abs(est - truth) / truth)
    if abs(est - truth) < 0.5:
        exact_matches += 1
    errors.append(abs(est - truth))

rel_errors.sort()
def pct(v, p):
    return v[min(len(v) - 1, int(len(v) * p))] if v else 0.0
print(f"questions=200 nonzero={nonzero} exact={exact_matches} "
      f"relative_error median={pct(rel_errors,0.5)*100:.1f}% "
      f"p90={pct(rel_errors,0.9)*100:.1f}% worst={pct(rel_errors,0.999)*100:.1f}%")
print(f"rollup_us_per_question={t_roll/200*1e6:.0f} "
      f"block_templates_us_per_question={t_blk/200*1e6:.0f}")
