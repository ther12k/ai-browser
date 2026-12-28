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


def parse_lines(text):
    rows = {}
    for m in LINE.finditer(text):
        rows[m.group("name")] = {
            k: float(m.group(k)) for k in ("p50", "p95", "min", "max")
        } | {"n": int(m.group("n")), "checksum": int(m.group("checksum"))}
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
    sample = (
        "BENCH js-loop-200k p50=10 p95=14 min=9 max=15 n=5 checksum=42\n"
        "BENCH dom-create-1k p50=30 p95=40 min=28 max=41 n=3 checksum=7\n"
    )
    sample2 = sample.replace("p50=10", "p50=12").replace("p50=30", "p50=34")
    agg = aggregate([sample, sample2])
    assert agg["js-loop-200k"]["runs"] == 2
    assert agg["js-loop-200k"]["p50_of_p50_ms"] == 10
    assert agg["js-loop-200k"]["p95_of_p50_ms"] == 12
    assert agg["dom-create-1k"]["checksum_consistent"] is True
    assert percentile([1, 2, 3, 4, 5], 50) == 3
    assert percentile([1, 2, 3, 4, 5], 95) == 5
    page = (Path(__file__).resolve().parent / "index.html").read_text()
    for token in ("BENCH ", "dom-create-10k", "event-onclick-1k",
                  "style-repaint-200", "BENCH DONE"):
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
        agg = aggregate(texts)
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
