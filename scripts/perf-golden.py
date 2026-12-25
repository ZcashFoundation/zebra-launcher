#!/usr/bin/env python3
"""Writes launcher-core's perf golden fixture with zebra-perf-stats' own statistics.

`crates/launcher-types/src/perf/stats.rs` ports the statistics of perf.zfnd.org
(ZcashFoundation/zebra-perf-stats, `dashboard.py`, `report.py` and `workload.py`). This
script makes 3,000 seeded blocks for 2 nodes, a baseline and a comparator, with sizes and
transaction counts in every bin (and on each bin's edges), lognormal round trips, a few zero
baseline times and gaps around the 10-minute break, and asks zebra-perf-stats' functions for:

- each node's distribution, over all blocks and per size bin (`dashboard.distribution`);
- the paired figures over all blocks, per size bin and per transactions bin
  (`dashboard.glance_comparisons`, `dashboard.size_bin`, `workload.labels`);
- the rolling medians (`dashboard.rolling_medians`);
- `ratio_text`, `comparison_text` and `saving_text` over sweeps of values (as strings, which
  Rust parses exactly).

The stats tests must match it to 1e-9. It was generated once, from zebra-perf-stats
37662c3e38 with Python 3.12; the seed makes a rerun write the same file. Run from the
repository root:

    python3 -I scripts/perf-golden.py <path to zebra-perf-stats' dashboard.py> [output]
"""

import json
import math
import random
import sys
from pathlib import Path

OUTPUT = Path(__file__).resolve().parent.parent / "crates/launcher-core/tests/fixtures/perf-golden.json"
BLOCKS = 3_000
# Gaps that test the 10-minute break: equal to it (no break), just over it, and an hour.
GAPS = {500: 600_000, 1_000: 600_001, 1_800: 3_600_000, 2_400: 600_000}
SIZE_EDGES = {7: 19_999, 8: 20_000, 9: 300_000, 10: 300_001}
TX_EDGES = {20: 1, 21: 2, 22: 10, 23: 11, 24: 100, 25: 101}
ZERO_BASE = (11, 12, 13)


def blocks(rng):
    at, rows = 0, []
    for i in range(BLOCKS):
        at += GAPS.get(i, max(1, round(rng.expovariate(1 / 75_000))))
        r = rng.random()
        size = SIZE_EDGES.get(i) or (rng.randint(1_500, 19_999) if r < .7 else
                                     rng.randint(20_000, 300_000) if r < .95 else
                                     rng.randint(300_001, 2_000_000))
        r = rng.random()
        tx = TX_EDGES.get(i) or (1 if r < .3 else rng.randint(2, 10) if r < .7 else
                                 rng.randint(11, 100) if r < .93 else rng.randint(101, 1_500))
        base = 0.0 if i in ZERO_BASE else round(rng.lognormvariate(math.log(1.5 + size / 50_000), .5), 3)
        comp = round(base * rng.lognormvariate(math.log(1.3), .3), 3)
        rows.append((at, size, tx, base, comp))
    return rows


def sweeps(rng):
    """Values for the texts: edges, rounding ties at 3 significant digits, and random ones."""
    edges = [0, -0.0, .5, 1, 1 / 1.1, 1.1, 1.0999999999999999, 1.099, 1.05, .92, .8, 2.345, 2.335,
             .125, 9.99, 9.994, 9.995, 9.996, 10, 13.7, 99.94, 99.95, 99.96, 999.4, 999.5, 999.6,
             1_000, 1e-4, 9.995e-5, 9.9949e-5, 1.23456e-4, 123_456, 1e21, 1e-300, 5e-324,
             1.7976931348623157e308, .049, .05, .0499999, .12, .995, .999, 1.4, 9.95, 9.96, 113,
             112.5, .005]
    powers = [10 ** (k / 5) for k in range(-30, 41)]
    ties = [float(f"{10 ** rng.uniform(-6, 8):.{rng.randint(3, 5)}g}") for _ in range(100)]
    values = [*edges, *powers, *ties]
    return [*values, *(-v for v in values if v)]


def main():
    if len(sys.argv) not in (2, 3):
        sys.exit(__doc__)
    source = Path(sys.argv[1]).resolve()
    sys.path.insert(0, str(source.parent))
    import dashboard  # noqa: E402 (from the given checkout)
    import workload  # noqa: E402

    base_node, comp_node = dashboard.TARGETS
    rng = random.Random(20_261_215)
    rows = blocks(rng)

    def first(row):
        return {"first": {base_node: {"latency_ms": row[3]}, comp_node: {"latency_ms": row[4]}}}

    def tx_label(row):
        features = {"size_bytes": row[1], "tx_count": row[2], "transparent_inputs": 0,
                    "transparent_outputs": 0, "sprout_joinsplits": 0, "sapling_spends": 0,
                    "sapling_outputs": 0, "orchard_actions": 0, "ironwood_actions": 0}
        label = next(l for l in workload.labels(features) if l.startswith("transactions:"))
        return dashboard.CONTENT_VALUES[label.split(":")[1]]

    def figures(subset):
        paired = dashboard.glance_comparisons([first(row) for row in subset])[comp_node]
        return {"base": dashboard.distribution([row[3] for row in subset]),
                "comp": dashboard.distribution([row[4] for row in subset]),
                "paired": {**paired, "comparison_text": dashboard.comparison_text(paired["ratio"]),
                           "saving_text": dashboard.saving_text(paired["saving_ms"])}}

    by_size = {label: figures([row for row in rows if label == "All sizes" or dashboard.size_bin(row[1]) == label])
               for label in ("All sizes", *dashboard.BINS)}
    by_tx = {}
    for row in rows:
        by_tx.setdefault(tx_label(row), []).append(row)
    values = sweeps(rng)
    fixture = {
        "source": "zebra-perf-stats 37662c3e38 (dashboard.py, report.py, workload.py) via scripts/perf-golden.py",
        "blocks": {key: [row[i] for row in rows] for i, key in enumerate(("at", "size", "tx", "base", "comp"))},
        "by_size": by_size,
        "by_tx": {label: figures(subset)["paired"] for label, subset in by_tx.items()},
        "trend": dashboard.rolling_medians([[i, row[1], row[0], row[3], row[4]] for i, row in enumerate(rows)]),
        "ratio_text": [[repr(v), dashboard.ratio_text(v)] for v in values],
        "comparison_text": [[repr(v), dashboard.comparison_text(v)] for v in values],
        "saving_text": [[repr(v), dashboard.saving_text(v)] for v in values],
    }
    output = Path(sys.argv[2]) if len(sys.argv) == 3 else OUTPUT
    lines = (f"{json.dumps(key)}:{json.dumps(value, ensure_ascii=False, separators=(',', ':'))}"
             for key, value in fixture.items())
    output.write_text("{\n" + ",\n".join(lines) + "\n}\n", encoding="utf-8")


if __name__ == "__main__":
    main()
