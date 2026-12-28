# A Browser visual benchmark

Page + harness requested by Rizky 2026-12-28: show benchmark
scores in the browser itself, with raw p50/p95 numbers.

## What it measures (proven APIs only)

`index.html` auto-runs on load and renders one `BENCH ...` line
per suite: JS loop, string build, array/object, DOM mutation 1k/10k nodes (fresh container per sample,
cleanup outside the timer), `element.style` mutation, and
`onclick` property dispatch. DOM/style timers measure
synchronous mutation only; layout/paint happen after the
script yields, are not timed, and are proven visually by
the mounted rows of the last sample. It uses only
`getElementById`, `createElement`, `appendChild`, `setText`,
`onclick`, `element.style`, and `Date.now`.

Not measured / not claimed: Canvas, WebGL, CSS animation,
page `fetch`, OS input latency, real-site performance,
G-REAL/H1 qualification. Local fixture only, no external URLs.
Event suite invokes the handler directly, so it measures
handler-slot dispatch cost, not mouse-to-handler latency.

## Run headed (binary pair)

```sh
python3 benchmarks/harness.py serve --port 8877
AI_BROWSER_ALLOWED_ORIGIN=http://127.0.0.1:8877 \
  ./browser_shell http://127.0.0.1:8877/index.html
```

Wait for `BENCH DONE` (a suite error renders
`BENCH INCOMPLETE` instead), screenshot, save the rendered
BENCH lines plus the DONE line to a text file per run.
The aggregator rejects partial, duplicate, error, or
missing-DONE captures.

## Aggregate repeated runs

```sh
python3 benchmarks/harness.py aggregate run1.txt run2.txt run3.txt
python3 benchmarks/harness.py --self-test
```

Aggregate reports p50/p95 of the per-run p50 samples plus the
worst per-run p95, and flags checksum drift between runs
(checksum drift means the work itself changed, so timings are
not comparable). Same fixture can later compare Boa vs Lumen
vs Blood backends; backend choice is not changed by this page.
