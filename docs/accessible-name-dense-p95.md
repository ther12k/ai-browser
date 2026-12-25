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

## Machine-readable receipts

The release example keeps its human-readable output and prints one line prefixed
with `RECEIPT_JSON `. Extract it from local output with `grep '^RECEIPT_JSON '`,
or use `grep 'RECEIPT_JSON '` on a downloaded CI log that prefixes lines with
metadata. The text after the marker is a JSON object with these fields:

- `schema_version` (`2`) and `benchmark` (`accessible_name_dense_bench`).
- `fixture`: `control_count`, `dom_node_count`, `html_bytes`, and `html_fnv1a64`
  over the generated HTML bytes.
- `result`: `batch_name_count`, `non_empty_name_count`, `total_name_bytes`,
  `batch_names_fnv1a64`, and `single_c999_name`. The batch counts and checksums
  cover all DOM nodes, not just controls. The checksum consumes each name in
  batch order as an eight-byte little-endian byte length followed by its UTF-8
  bytes, including zero-length entries. Both FNV-1a 64 checksums are lowercase
  16-digit hex fingerprints, not cryptographic hashes.
- `timing`: `batch` and `single` each record `warmup`, `samples`, and
  `min_ms`, `p50_ms`, `p95_ms`, and `max_ms`; percentiles use nearest rank.
- `profile` (`release`), `os` and `arch` (Rust target constants),
  `available_parallelism` (integer or `null`), and the provenance triple
  `commit`, `checkout_commit`, and `base_commit`. `BENCH_COMMIT` takes
  precedence over `GITHUB_SHA`; CI sets it to the exact PR head SHA on
  pull requests (where `GITHUB_SHA` is the merge commit) and to the pushed
  SHA on push. CI also sets `BENCH_CHECKOUT_SHA` to `GITHUB_SHA` (the
  checkout actually tested: the PR merge commit, or the pushed SHA) and
  `BENCH_BASE_SHA` to the PR base SHA (empty on push). Each label is
  validated independently: a missing value or one that is not 7–64 ASCII
  hex characters is recorded as `unknown`. A local override is a
  caller-supplied label, not proof of a clean checkout.

CI also runs the example's helper tests explicitly
(`cargo test --locked -p dom_css --example accessible_name_dense_bench`);
a plain workspace test run does not build example test targets. The CI
step collects receipts for a future budget decision. Before reporting
any timing, the benchmark checks that the batch has one entry per DOM node and
that batch and single agree on the expected `c999` name (`Field 999`). Failed
integrity checks fail the benchmark; latency is never a gate.
