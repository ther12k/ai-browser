#!/usr/bin/env bash
# Format gate with clean isolation of the append-only,
# sha-pinned redteam suite.
#
# `crates/ai_bridge/tests/redteam_security.rs` must never be
# reformatted (append-only; its base bytes are pinned), and
# stable rustfmt has no usable exclusion for it: the
# `ignore` key in rustfmt.toml is an unstable nightly-only
# feature, so on the pinned stable toolchain it warns and
# still formats the file, and `cargo fmt` has no
# `--exclude`. Instead of formatting everything and
# restoring the file afterwards (the old CI hack), this
# gate never touches it: `rustfmt --check` runs over every
# tracked `.rs` file in the workspace except the redteam
# suite. Every other file is gated exactly as
# `cargo fmt --check` would gate it (one edition, 2021,
# no rustfmt.toml overrides). Run locally with
# `scripts/fmt_check.sh`; CI runs the same script.
set -euo pipefail
cd "$(dirname "$0")/.."

mapfile -t rs_files < <(
    git ls-files '*.rs' \
        ':!crates/ai_bridge/tests/redteam_security.rs'
)
rustfmt --edition 2021 --check "${rs_files[@]}"
