# Dense accessible-name p95 (#133)

## Preregistered protocol

```text
PREREGISTERED PROTOCOL (fixed before any numbers; Gemini v3 P2-2 + expensive-review v3): record this protocol verbatim in the repo docs file you add, BEFORE results section.
- Fixture exact: 1000 labelable controls generated deterministically in code: 400 explicit <label for>+input[type=text], 200 implicit <label>text<input>, 200 span+input[aria-labelledby], 100 button[aria-label], 50 explicit label+select (3 options each), 50 implicit label+textarea. IDs c0..c999 in that order. No external URLs (https://example.test/ parse base like existing tests).
- Build mode: --release ONLY for recorded numbers (cargo run --release). Debug numbers must not be recorded as results.
- Paths measured: (a) batch Document::accessible_names() whole document (snapshot path), (b) single Document::accessible_name(last control c999) (renderer identity path, fresh index per call).
- Warmup 5 iterations each path, then 50 samples each, nearest-rank p50/p95, std::hint::black_box on results, HTML parse excluded from samples.
- No threshold/budget invented after observing: this PR records numbers + environment, adds NO CI p95 gate. State that explicitly; a budget needs a separate decision with CI-runner data.
- history.go(±1) DEFERRED to separate task (explicit in docs + CHANGELOG). No go() code.
```

## Results

Command: `~/.cargo/bin/cargo run --release -p dom_css --example accessible_name_dense_bench`

Fixture: 1,000 controls, 3,205 DOM nodes; 5 warmups and 50 timed samples per path.
HTML generation, parsing, the `c999` lookup, and result destruction are outside the timed samples.

| Path | p50 (ms) | p95 (ms) |
| --- | ---: | ---: |
| Batch: whole document | 1.615395 | 56.063059 |
| Single: `c999` | 0.471467 | 0.844288 |

- Base: `042fe917ccbb193960463218e9368e771f17e7ca` (`main`, merge of PR #161), plus the uncommitted measurement-only changes.
- Toolchain: `rustc 1.100.1 (20ddd0171 2026-11-25)`; Cargo release profile.
- Environment: Linux x86_64 VM, AMD EPYC 9D25 126-Core Processor, 4 logical CPUs available (`nproc`). Load averages (1/5/15 min) were 14.44/9.36/9.10 before the command and 13.53/9.25/9.06 after. This was a heavily loaded VM; the observed tail is not a CI-runner baseline.

Repeat run by Muse (same command, same tree, load averages 7.94/8.38/8.77):
batch p50 2.432712 ms / p95 24.964690 ms; single `c999` p50 0.457367 ms /
p95 1.478550 ms. The batch p95 tail varies 25–56 ms between runs on this
loaded VM while p50 stays ~1.6–2.4 ms, so the tail is scheduler noise, not
an algorithmic signal. No production change was made or is justified by
these numbers; the batch path is ~1.6–2.4 ms p50 for 1,000 controls /
3,205 nodes and the single identity path ~0.46–0.47 ms p50.

There is no latency threshold or CI p95 gate. A budget requires a separate decision informed by CI-runner data. `history.go(±1)` is deferred to a separate task.
