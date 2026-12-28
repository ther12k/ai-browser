#!/usr/bin/env python3
"""A Browser visual benchmark harness.

Serves benchmarks/index.html on 127.0.0.1 only and aggregates
BENCH result lines (from page screenshot transcription, capture
text, or repeated runs saved to files) into p50/p95 raw numbers.

Usage:
  python3 benchmarks/harness.py serve [--port 8877]
  python3 benchmarks/harness.py aggregate run1.txt [run2.txt ...]
  python3 benchmarks/harness.py --self-test

Result line format (rendered by index.html):
  BENCH <name> p50=<ms> p95=<ms> min=<ms> max=<ms> n=<int> checksum=<int>
Aggregate uses the per-run p50 samples across runs; it never
invents numbers for runs that were not supplied.
"""
import argparse
import http.server
import math
import re
import sys
from pathlib import Path

LINE = re.compile(
    r"BENCH\s+(?P<name>[\w-]+)\s+p50=(?P<p50>\d+(?:\.\d+)?)\s+"
    r"p95=(?P<p95>\d+(?:\.\d+)?)\s+min=(?P<min>\d+(?:\.\d+)?)\s+"
    r"max=(?P<max>\d+(?:\.\d+)?)\s+n=(?P<n>\d+)\s+checksum=(?P<checksum>-?\d+)"
)


def percentile(sorted_values, p):
    if not sorted_values:
        raise ValueError("percentile of empty sample set")
    idx = math.ceil(p / 100 * len(sorted_values)) - 1
    idx = max(0, min(idx, len(sorted_values) - 1))
    return sorted_values[idx]


# Deterministic per-suite contract: exact sample count and
# checksum the page must produce for its fixed workloads.
EXPECTED = {
    "js-loop-10k": {"n": 5, "checksum": 2398020},
    "js-string-1k": {"n": 5, "checksum": 15000},
    "js-array-object-2k": {"n": 5, "checksum": 29985000},
    "dom-mutation-1k": {"n": 3, "checksum": 1498500},
    "dom-mutation-10k": {"n": 1, "checksum": 49995000},
    "style-mutation-200": {"n": 5, "checksum": 99500},
    "event-onclick-1k": {"n": 5, "checksum": 5000},
}
EXPECTED_SUITES = set(EXPECTED)


def parse_lines(text):
    """Parse one run capture; reject incomplete captures.

    A capture is complete only with BENCH DONE, no ERROR or
    INCOMPLETE lines, exactly the expected suite set, and no
    duplicate suite rows.
    """
    if "BENCH INCOMPLETE" in text or " ERROR " in text:
        raise ValueError("capture contains suite errors")
    if "BENCH DONE" not in text:
        raise ValueError("capture missing BENCH DONE")
    rows = {}
    for m in LINE.finditer(text):
        name = m.group("name")
        if name in rows:
            raise ValueError(f"duplicate suite row: {name}")
        rows[name] = {
            k: float(m.group(k)) for k in ("p50", "p95", "min", "max")
        } | {"n": int(m.group("n")), "checksum": int(m.group("checksum"))}
    if set(rows) != EXPECTED_SUITES:
        raise ValueError(
            f"suite set mismatch missing={sorted(EXPECTED_SUITES - set(rows))} "
            f"extra={sorted(set(rows) - EXPECTED_SUITES)}")
    for name, row in rows.items():
        exp = EXPECTED[name]
        if row["n"] != exp["n"]:
            raise ValueError(f"{name}: n={row['n']} expected {exp['n']}")
        if row["checksum"] != exp["checksum"]:
            raise ValueError(
                f"{name}: checksum={row['checksum']} expected {exp['checksum']}")
        if not (0 <= row["min"] <= row["p50"] <= row["p95"] <= row["max"]):
            raise ValueError(f"{name}: timing order min<=p50<=p95<=max violated {row}")
    return rows


def aggregate(texts):
    per_suite = {}
    for text in texts:
        for name, row in parse_lines(text).items():
            per_suite.setdefault(name, []).append(row)
    out = {}
    for name, rows in sorted(per_suite.items()):
        p50s = sorted(r["p50"] for r in rows)
        checksums = {r["checksum"] for r in rows}
        out[name] = {
            "runs": len(rows),
            "p50_of_p50_ms": percentile(p50s, 50),
            "p95_of_p50_ms": percentile(p50s, 95),
            "worst_p95_ms": max(r["p95"] for r in rows),
            "checksum_consistent": len(checksums) == 1,
        }
    return out


def serve(port):
    root = Path(__file__).resolve().parent
    handler = lambda *a, **kw: http.server.SimpleHTTPRequestHandler(
        *a, directory=str(root), **kw
    )
    with http.server.HTTPServer(("127.0.0.1", port), handler) as httpd:
        print(f"benchmark page: http://127.0.0.1:{port}/index.html")
        print("headed: AI_BROWSER_ALLOWED_ORIGIN=http://127.0.0.1:%d "
              "browser_shell http://127.0.0.1:%d/index.html" % (port, port))
        httpd.serve_forever()


def self_test():
    lines = [
        "BENCH js-loop-10k p50=10 p95=14 min=9 max=15 n=5 checksum=2398020",
        "BENCH js-string-1k p50=1 p95=2 min=1 max=2 n=5 checksum=15000",
        "BENCH js-array-object-2k p50=11 p95=17 min=10 max=17 n=5 checksum=29985000",
        "BENCH dom-mutation-1k p50=30 p95=40 min=28 max=41 n=3 checksum=1498500",
        "BENCH dom-mutation-10k p50=300 p95=300 min=300 max=300 n=1 checksum=49995000",
        "BENCH style-mutation-200 p50=3 p95=5 min=2 max=5 n=5 checksum=99500",
        "BENCH event-onclick-1k p50=3 p95=7 min=2 max=7 n=5 checksum=5000",
        "BENCH DONE suites=7",
    ]
    sample = "\n".join(lines) + "\n"
    sample2 = sample.replace("p50=10 ", "p50=12 ").replace("p50=30 ", "p50=34 ")
    agg = aggregate([sample, sample2])
    assert agg["js-loop-10k"]["runs"] == 2
    assert agg["js-loop-10k"]["p50_of_p50_ms"] == 10
    assert agg["js-loop-10k"]["p95_of_p50_ms"] == 12
    assert agg["dom-mutation-1k"]["checksum_consistent"] is True
    assert percentile([1, 2, 3, 4, 5], 50) == 3
    assert percentile([1, 2, 3, 4, 5], 95) == 5
    bad_captures = [
        sample.replace("BENCH DONE suites=7", "BENCH INCOMPLETE errors=1 suites=7"),
        sample + lines[0] + "\n",  # duplicate row
        "\n".join(lines[:-2] + lines[-1:]) + "\n",  # missing suite
        sample.replace(lines[0], "BENCH js-loop-10k ERROR boom"),
        sample.replace("BENCH DONE suites=7\n", ""),  # no DONE
        sample.replace("n=5 checksum=2398020", "n=0 checksum=2398020"),
        sample.replace("n=3 checksum=1498500", "n=5 checksum=1498500"),
        sample.replace("checksum=15000", "checksum=999"),
        sample.replace("p50=10 p95=14 min=9", "p50=10 p95=14 min=11"),
        sample.replace("p50=10 p95=14", "p50=15 p95=14"),
        sample.replace("p95=14 min=9 max=15", "p95=14 min=9 max=13"),
    ]
    for bad in bad_captures:
        try:
            parse_lines(bad)
        except ValueError:
            pass
        else:
            raise AssertionError("incomplete capture accepted")
    page = (Path(__file__).resolve().parent / "index.html").read_text()
    for token in ("BENCH ", "dom-mutation-10k", "event-onclick-1k",
                  "style-mutation-200", "BENCH DONE", "BENCH INCOMPLETE",
                  "js-loop-10k"):
        assert token in page, token
    for banned in ("<canvas", "getcontext", "fetch(", "http://", "https://"):
        assert banned not in page.lower(), banned
    print("self-test OK")
    return 0


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--self-test", action="store_true")
    sub = ap.add_subparsers(dest="cmd")
    s = sub.add_parser("serve")
    s.add_argument("--port", type=int, default=8877)
    a = sub.add_parser("aggregate")
    a.add_argument("files", nargs="+")
    args = ap.parse_args(argv)
    if args.self_test:
        return self_test()
    if args.cmd == "serve":
        serve(args.port)
        return 0
    if args.cmd == "aggregate":
        texts = [Path(f).read_text() for f in args.files]
        try:
            agg = aggregate(texts)
        except ValueError as e:
            print(f"incomplete capture rejected: {e}", file=sys.stderr)
            return 1
        if not agg:
            print("no BENCH lines found", file=sys.stderr)
            return 1
        for name, row in agg.items():
            print(
                f"{name}: runs={row['runs']} "
                f"p50={row['p50_of_p50_ms']}ms "
                f"p95={row['p95_of_p50_ms']}ms "
                f"worst_p95={row['worst_p95_ms']}ms "
                f"checksum_consistent={row['checksum_consistent']}"
            )
        return 0
    ap.print_help()
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
