#!/usr/bin/env python3
"""Headed proof harness for A Browser issues #135/#143.

Serves a synthetic loopback fixture, launches browser_shell in
--headed-proof mode, captures OS-level screenshots, guides the
operator through real mouse/keyboard/scroll/submit checkpoints,
repeats the run, and writes an evidence manifest.

This harness cannot cryptographically prove a display is real.
`--display-kind` is therefore required and recorded as an
operator declaration beside the environment probe. A virtual
run can pass as `virtual_pass_not_real_proof`, never as H1/H2
real-display proof.
"""

from __future__ import annotations

import argparse
import hashlib
import html
import json
import os
import platform
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import zlib
import zipfile
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from collections.abc import Iterator
from pathlib import Path
from urllib.parse import parse_qs, urlparse

ROOT = Path(__file__).resolve().parents[1]
PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"
ISOLATED_TEST_ONLY_BUILD_KIND = "isolated_headed_proof_test_only"
ISOLATED_TEST_ONLY_FEATURE = "isolated-headed-proof-test-only"
ISOLATED_TEST_ONLY_SANDBOX_MODE = "isolated_test_only_no_os_sandbox"

FIXTURE_HTML = """<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Headed Proof Fixture</title>
<style>
  body { font-family: sans-serif; margin: 32px; color: #111; }
  h1 { font-size: 36px; }
  #status { font-size: 24px; padding: 16px; background: #dff3ff; }
  button, input { font-size: 24px; padding: 18px; margin: 8px 0; width: 420px; display: block; }
  #scroller { height: 220px; overflow-y: scroll; border: 3px solid #333; padding: 12px; }
  .tall { height: 900px; background: linear-gradient(#fff, #9fd); }
</style>
</head>
<body>
<h1>Headed Proof #135 #143</h1>
<div id="status">status: ready</div>
<button id="proof-button" type="button">Click proof button</button>
<div id="counter">clicks: 0</div>
<form action="/submitted" method="get">
  <label for="q">Type proof</label><br>
  <input id="q" name="q" value="" autocomplete="off">
  <input id="observed-clicks" name="clicks" type="hidden" value="0" style="display:none">
  <button id="submit" type="submit">Submit proof</button>
</form>
<div id="scroller"><div class="tall">Scroll inside this box</div></div>
<div style="height:900px;background:linear-gradient(#fff,#fc9)"></div>
<script>
  let clicks = 0;
  const status = document.getElementById('status');
  document.getElementById('proof-button').addEventListener('click', () => {
    clicks += 1;
    document.getElementById('counter').textContent = 'clicks: ' + clicks;
    document.getElementById('observed-clicks').value = '' + clicks;
    status.textContent = 'status: clicked';
  });
  document.getElementById('q').addEventListener('input', (event) => {
    status.textContent = 'status: typed ' + event.target.value;
  });
  document.getElementById('scroller').addEventListener('scroll', (event) => {
    status.textContent = 'status: scrolled ' + Math.round(event.target.scrollTop);
  });
</script>
</body>
</html>
"""

def write_manifest(path: Path, manifest: dict) -> None:
    """Write evidence manifest + guest isolation response.

    The response (outbox, beside the manifest) binds the
    host challenge nonce/config/bundle hashes to the exact
    manifest bytes. It proves nothing by itself: only host
    completion consuming the one-time nonce against
    host-owned state may call the evidence verified.
    """
    write_json(path, manifest)
    launcher = (
        manifest.get("environment", {})
        .get("isolation", {})
        .get("launcher", {})
    )
    if launcher.get("challenge_verified") is True:
        write_json(path.parent / "isolation-response.json", {
            "launch_id": launcher.get("launch_id"),
            "challenge_nonce_sha256": launcher.get(
                "challenge_nonce_sha256"),
            "config_sha256": launcher.get("config_sha256"),
            "bundle_sha256": launcher.get("bundle_sha256"),
            "manifest_sha256": hashlib.sha256(
                path.read_bytes()).hexdigest(),
            "host_completion_verified": False,
        })


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def sha256_file_or_error(path: Path) -> tuple[str | None, str | None]:
    """Hash, or a stored reason instead of a traceback.

    A file that vanishes or locks mid-hash is blocker
    evidence: callers record the error in the manifest and
    fail closed (digest None never matches), rather than
    crashing and losing the whole proof record.
    """
    if not path.exists():
        return None, f"missing: {path}"
    try:
        return sha256_file(path), None
    except OSError as err:
        return None, f"{type(err).__name__}: {err}"


def write_json(path: Path, value: object) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + ".tmp")
    tmp.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    tmp.replace(path)


class FixtureServer:
    def __init__(self) -> None:
        self.requests: list[dict[str, object]] = []
        outer = self

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self) -> None:  # noqa: N802 - stdlib name
                parsed = urlparse(self.path)
                query = parse_qs(parsed.query)
                outer.requests.append(
                    {"method": "GET", "path": parsed.path, "query": query}
                )
                if parsed.path == "/":
                    body = FIXTURE_HTML.encode()
                    status = 200
                elif parsed.path == "/submitted":
                    value = html.escape(query.get("q", [""])[0])
                    body = (
                        "<!doctype html><title>Submitted</title>"
                        "<h1>Submitted proof</h1>"
                        f"<div id=status>submitted: {value}</div>"
                    ).encode()
                    status = 200
                else:
                    body = b"not found"
                    status = 404
                self.send_response(status)
                self.send_header("Content-Type", "text/html; charset=utf-8")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_args: object) -> None:
                return

        self.httpd = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = int(self.httpd.server_address[1])
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self.port}/"

    def __enter__(self) -> "FixtureServer":
        self.thread.start()
        return self

    def __exit__(self, *_exc: object) -> None:
        self.httpd.shutdown()
        self.httpd.server_close()
        self.thread.join(timeout=5)


def read_events(path: Path) -> list[dict[str, object]]:
    if not path.exists():
        return []
    events = []
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        try:
            value = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(value, dict):
            events.append(value)
    return events


def wait_for_events(
    path: Path,
    required: set[str],
    process: subprocess.Popen[bytes],
    timeout: float = 30.0,
) -> list[dict[str, object]]:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        events = read_events(path)
        names = {str(event.get("event")) for event in events}
        if required <= names:
            return events
        if "gpu_failed" in names or "navigation_failed" in names:
            break
        if process.poll() is not None:
            break
        time.sleep(0.1)
    events = read_events(path)
    names = {str(event.get("event")) for event in events}
    raise RuntimeError(
        f"missing shell evidence events {sorted(required - names)}; saw {sorted(names)}"
    )


def screenshot_command(tool: str, output: Path) -> list[str] | None:
    if tool == "none":
        return None
    if tool == "auto":
        if platform.system() == "Windows":
            tool = "powershell"
        else:
            for candidate in ("grim", "scrot", "import", "gnome-screenshot"):
                if shutil.which(candidate):
                    tool = candidate
                    break
            else:
                return None
    if tool == "grim":
        return ["grim", str(output)]
    if tool == "scrot":
        return ["scrot", str(output)]
    if tool == "import":
        return ["import", "-window", "root", str(output)]
    if tool == "gnome-screenshot":
        return ["gnome-screenshot", "-f", str(output)]
    if tool == "powershell":
        escaped = str(output).replace("'", "''")
        script = (
            "Add-Type -AssemblyName System.Windows.Forms; "
            "Add-Type -AssemblyName System.Drawing; "
            "$b=[System.Windows.Forms.SystemInformation]::VirtualScreen; "
            "$bmp=New-Object System.Drawing.Bitmap $b.Width,$b.Height; "
            "$g=[System.Drawing.Graphics]::FromImage($bmp); "
            "$g.CopyFromScreen($b.Left,$b.Top,0,0,$bmp.Size); "
            f"$bmp.Save('{escaped}',[System.Drawing.Imaging.ImageFormat]::Png); "
            "$g.Dispose(); $bmp.Dispose()"
        )
        return ["powershell", "-NoProfile", "-Command", script]
    raise ValueError(f"unknown screenshot tool: {tool}")


def capture_screenshot(tool: str, output: Path) -> dict[str, object]:
    output.parent.mkdir(parents=True, exist_ok=True)
    command = screenshot_command(tool, output)
    if command is None:
        return {"path": str(output), "status": "unavailable", "tool": tool}
    try:
        completed = subprocess.run(
            command,
            check=False,
            capture_output=True,
            text=True,
            timeout=15,
        )
    except subprocess.TimeoutExpired:
        return {
            "path": str(output),
            "status": "failed",
            "tool": command[0],
            "error": "screenshot_timeout_15s",
        }
    if completed.returncode != 0:
        return {
            "path": str(output),
            "status": "failed",
            "tool": command[0],
            "stderr": completed.stderr.strip()[-500:],
        }
    if not output.exists() or output.read_bytes()[: len(PNG_SIGNATURE)] != PNG_SIGNATURE:
        return {"path": str(output), "status": "invalid_png", "tool": command[0]}
    return {
        "path": str(output),
        "status": "captured",
        "tool": command[0],
        "bytes": output.stat().st_size,
        "sha256": sha256_file(output),
    }


def _decode_png_rgb(path: Path) -> tuple[int, int, bytes] | None:
    """Minimal 8-bit RGB/RGBA PNG decoder (stdlib only).

    Returns (width, height, rgb_bytes) or None for anything
    unsupported/corrupt: callers fail closed on None.
    """
    try:
        data = path.read_bytes()
    except OSError:
        return None
    if not data.startswith(PNG_SIGNATURE):
        return None
    pos = len(PNG_SIGNATURE)
    width = height = 0
    color_type = -1
    bit_depth = 0
    interlace = 1
    idat = bytearray()
    while pos + 8 <= len(data):
        length = int.from_bytes(data[pos:pos + 4], "big")
        kind = data[pos + 4:pos + 8]
        chunk = data[pos + 8:pos + 8 + length]
        if len(chunk) != length:
            return None
        if kind == b"IHDR" and length == 13:
            width = int.from_bytes(chunk[0:4], "big")
            height = int.from_bytes(chunk[4:8], "big")
            bit_depth, color_type = chunk[8], chunk[9]
            interlace = chunk[12]
        elif kind == b"IDAT":
            idat.extend(chunk)
        elif kind == b"IEND":
            break
        pos += 12 + length
    channels = {2: 3, 6: 4}.get(color_type)
    if (
        not width or not height or channels is None
        or bit_depth != 8 or interlace != 0
    ):
        return None
    try:
        raw = zlib.decompress(bytes(idat))
    except zlib.error:
        return None
    stride = width * channels
    if len(raw) < height * (stride + 1):
        return None
    out = bytearray(height * stride)
    prev = bytearray(stride)
    for y in range(height):
        row_start = y * (stride + 1)
        filter_type = raw[row_start]
        row = bytearray(raw[row_start + 1:row_start + 1 + stride])
        if filter_type == 1:
            for i in range(channels, stride):
                row[i] = (row[i] + row[i - channels]) & 0xFF
        elif filter_type == 2:
            for i in range(stride):
                row[i] = (row[i] + prev[i]) & 0xFF
        elif filter_type == 3:
            for i in range(stride):
                left = row[i - channels] if i >= channels else 0
                row[i] = (row[i] + (left + prev[i]) // 2) & 0xFF
        elif filter_type == 4:
            for i in range(stride):
                a = row[i - channels] if i >= channels else 0
                b = prev[i]
                c = prev[i - channels] if i >= channels else 0
                pa, pb, pc = abs(b - c), abs(a - c), abs(a + b - 2 * c)
                pred = a if pa <= pb and pa <= pc else (b if pb <= pc else c)
                row[i] = (row[i] + pred) & 0xFF
        elif filter_type != 0:
            return None
        out[y * stride:(y + 1) * stride] = row
        prev = row
    if channels == 3:
        return width, height, bytes(out)
    rgb = bytearray(width * height * 3)
    for i in range(width * height):
        rgb[i * 3:i * 3 + 3] = out[i * 4:i * 4 + 3]
    return width, height, bytes(rgb)


def screenshot_moved_pixels(
    before: Path, after: Path, max_x: int = 1000
) -> int:
    """Changed pixels in the page region between two shots.

    The engine's scroll is paint-only (no JS scroll event /
    scrollTop), so fixture-observed scroll movement is the
    page content visibly shifting between the typed and
    scrolled checkpoints. Undecodable/mismatched shots
    count as zero movement (fail closed).
    """
    a = _decode_png_rgb(before)
    b = _decode_png_rgb(after)
    if a is None or b is None or a[0] != b[0] or a[1] != b[1]:
        return 0
    width, height, pa = a
    pb = b[2]
    limit_x = min(width, max_x)
    moved = 0
    for y in range(height):
        row = y * width * 3
        for x in range(limit_x):
            i = row + x * 3
            if (
                abs(pa[i] - pb[i]) > 16
                or abs(pa[i + 1] - pb[i + 1]) > 16
                or abs(pa[i + 2] - pb[i + 2]) > 16
            ):
                moved += 1
    return moved


def validate_run(
    events: list[dict[str, object]],
    requests: list[dict[str, object]],
    screenshots: list[dict[str, object]],
    exit_code: int | None,
    interactive: bool,
) -> dict[str, object]:
    names = [str(event.get("event")) for event in events]
    input_kinds = [
        str(event.get("kind"))
        for event in events
        if event.get("event") == "human_input_forwarded"
    ]
    captured = [shot for shot in screenshots if shot.get("status") == "captured"]
    # Fixture-observed effects, not just forwarded counts:
    # the click handler writes the live counter into a
    # hidden form field, so the submitted request the
    # fixture server records proves the button handler ran
    # (clicks incremented from 0). Scroll is paint-only in
    # this engine (no JS scroll event/scrollTop), so its
    # fixture-observed effect is page content visibly
    # shifting between the typed (03) and scrolled (04)
    # checkpoint screenshots. Forwarded-but-ignored
    # click/wheel input leaves clicks at 0 and the two
    # screenshots pixel-identical (CI run 50741140824).
    def observed_int(query: object, key: str) -> int:
        if not isinstance(query, dict):
            return 0
        values = query.get(key)
        if not isinstance(values, list) or len(values) != 1:
            return 0
        try:
            return int(str(values[0]))
        except ValueError:
            return 0

    submitted_queries = [
        request.get("query")
        for request in requests
        if request.get("path") == "/submitted"
        and isinstance(request.get("query"), dict)
        and request["query"].get("q") == ["proof"]  # type: ignore[union-attr]
    ]
    submitted = bool(submitted_queries)
    by_name = {
        Path(str(shot.get("path", ""))).name: shot
        for shot in captured
    }
    typed_shot = by_name.get("03-typed.png")
    scrolled_shot = by_name.get("04-scrolled.png")
    scroll_moved_pixels = (
        screenshot_moved_pixels(
            Path(str(typed_shot["path"])),
            Path(str(scrolled_shot["path"])),
        )
        if typed_shot is not None and scrolled_shot is not None
        else 0
    )
    fixture_observed = {
        "clicks": max(
            (observed_int(q, "clicks") for q in submitted_queries),
            default=0,
        ),
        "scroll_moved_pixels": scroll_moved_pixels,
    }
    # Terminal events are singular: a duplicate (clean or
    # conflicting, in either order) is ambiguous evidence,
    # so validate all of them, never just the first.
    # ADR-0123: exactly one proof_started recording build
    # and sandbox mode, consistent with the OS: Linux applies
    # the real OS sandbox; non-Linux proof is only the
    # isolated test-only build and must never claim sandboxed
    # confinement. A shipped non-Linux build is fail-closed.
    proof_started = [
        event for event in events if event.get("event") == "proof_started"
    ]
    sandbox_mode = (
        proof_started[0].get("sandbox_mode")
        if len(proof_started) == 1
        else None
    )
    sandbox_os = (
        proof_started[0].get("os") if len(proof_started) == 1 else None
    )
    build_kind = (
        proof_started[0].get("build_kind")
        if len(proof_started) == 1
        else None
    )
    sandbox_mode_recorded = (
        (
            sandbox_os == "linux"
            and sandbox_mode == "os_sandbox"
            and build_kind in ("shipped", ISOLATED_TEST_ONLY_BUILD_KIND)
        )
        or (
            isinstance(sandbox_os, str)
            and sandbox_os != "linux"
            and sandbox_mode == ISOLATED_TEST_ONLY_SANDBOX_MODE
            and build_kind == ISOLATED_TEST_ONLY_BUILD_KIND
        )
    )
    renderer_exited = [
        event for event in events if event.get("event") == "renderer_exited"
    ]
    proof_finished = [
        event for event in events if event.get("event") == "proof_finished"
    ]
    checks = {
        "window_created": "window_created" in names,
        "gpu_initialized": "gpu_initialized" in names,
        "navigation_committed": "navigation_committed" in names,
        "renderer_frame_received": "renderer_frame_received" in names,
        "first_surface_presented": "first_surface_presented" in names,
        "close_requested": "close_requested" in names,
        "renderer_exited_clean": len(renderer_exited) == 1
        and renderer_exited[0].get("success") is True,
        "proof_finished_bridge_done": len(proof_finished) == 1
        and proof_finished[0].get("bridge_done") is True,
        "sandbox_mode_recorded": sandbox_mode_recorded,
        "no_failure_events": not {"gpu_failed", "navigation_failed"} & set(names),
        "shell_exit_zero": exit_code == 0,
        "screenshots_captured": len(captured) >= (5 if interactive else 1),
        "screenshot_changed": (
            len({shot.get("sha256") for shot in captured}) > 1 if interactive else True
        ),
        # Button + input clicks are required; submit may be
        # either a third click or Enter in the focused input.
        "click_forwarded": input_kinds.count("click") >= 2 if interactive else True,
        "key_forwarded": input_kinds.count("key") >= 5 if interactive else True,
        "scroll_forwarded": input_kinds.count("scroll") >= 1 if interactive else True,
        "click_observed_by_fixture": (
            fixture_observed["clicks"] >= 1 if interactive else True
        ),
        "scroll_observed_by_fixture": (
            fixture_observed["scroll_moved_pixels"] >= 1000
            if interactive else True
        ),
        "form_submitted": submitted if interactive else True,
    }
    return {
        "checks": checks,
        "input_counts": {
            kind: input_kinds.count(kind) for kind in ("click", "key", "scroll")
        },
        "fixture_observed": fixture_observed,
        "sandbox": {
            "mode": sandbox_mode,
            "os": sandbox_os,
            "build_kind": build_kind,
            "isolation_reason": (
                proof_started[0].get("sandbox_isolation_reason")
                if len(proof_started) == 1
                else None
            ),
            "sandbox_evidence_claimed": False,
        },
        "terminal_event_counts": {
            "renderer_exited": len(renderer_exited),
            "proof_finished": len(proof_finished),
        },
        "verdict": "pass" if all(checks.values()) else "fail",
    }


def format_log_error(reason: object) -> str:
    text = str(reason)
    preview = text if len(text) <= 1024 else text[:1024] + "..."
    # Keep exception text on one line, escaping controls before writing to CI.
    return json.dumps(preview)


def print_run_failure(index: int, result: dict[str, object]) -> None:
    if result.get("verdict") != "fail":
        return
    reason = result.get("error")
    if not reason:
        checks = result.get("checks")
        failed_checks = (
            [name for name, passed in checks.items() if passed is False]
            if isinstance(checks, dict)
            else []
        )
        reason = ", ".join(failed_checks) or f"see run-{index}/result.json"
    print(f"Run {index} failed: {format_log_error(reason)}", flush=True)


def aggregate_verdict(
    runs: list[dict[str, object]],
    runs_requested: int,
    display_kind: str,
    interactive: bool,
) -> str:
    # A detected staged identity change is a failure even when
    # non-interactive runs could not have supplied display proof.
    if any(
        record["matches_stage"] is False
        for run in runs
        for record in run.get("staged_identity", [])
    ):
        return "fail"
    if not interactive:
        return "incomplete_non_interactive"
    all_pass = len(runs) == runs_requested and all(
        run.get("verdict") == "pass" for run in runs
    )
    if not all_pass:
        return "fail"
    if display_kind == "virtual":
        return "virtual_pass_not_real_proof"
    if runs_requested < 2:
        return "incomplete_single_run"
    return "pass_pending_visual_review"


def final_verdict(
    verdict: str,
    source_identity_value: str,
    isolation_gate: str = "not_required",
) -> str:
    """Identity + isolation gates at the final verdict seam.

    A real interactive pass is only pass_pending_visual_review
    with confirmed executable identity and, on non-Linux, an
    attested disposable isolated environment running the
    test-only build (ADR-0123). Omitting --expected-git-sha
    makes it explicitly incomplete, and a supplied-but-
    mismatched identity fails it; neither may exit 0 described
    as needing only visual review. Virtual runs stay labeled
    preparation evidence without provenance, but a non-Linux
    virtual pass still needs isolation attestation.
    """
    if verdict == "virtual_pass_not_real_proof":
        # A supplied-but-mismatched identity fails even a
        # virtual preparation run; only missing provenance
        # keeps the preparation label.
        if source_identity_value.startswith("mismatch_"):
            return "fail_identity_unconfirmed"
        if isolation_gate == "missing":
            return "incomplete_isolation_unattested"
        if isolation_gate.startswith("mismatch_"):
            return "fail_isolation_unattested"
        return verdict
    if verdict != "pass_pending_visual_review":
        return verdict
    if isolation_gate == "missing":
        return "incomplete_isolation_unattested"
    if isolation_gate.startswith("mismatch_"):
        return "fail_isolation_unattested"
    if source_identity_value.startswith("confirmed_"):
        return verdict
    if source_identity_value == "pending_provenance_verification":
        return "incomplete_pending_provenance_verification"
    if source_identity_value in (
        "unverified_no_expected_sha",
        "source_only_checkout",
        "self_consistent_artifact_unprovenanced",
    ):
        return "incomplete_identity_unconfirmed"
    return "fail_identity_unconfirmed"


WINDOWS_SANDBOX_SIGNALS = (
    "token_username_wdag",
    "profile_dir_wdag",
    "hyperv_guest_parameters",
    "virtual_bios",
    "only_sandbox_profiles",
)


def windows_sandbox_signals() -> dict[str, bool]:
    """Independent OS signals for a Windows Sandbox guest.

    An account name alone is not isolation proof: a host
    operator can create/rename an account or set environment
    variables. Every signal below must agree, probed from OS
    state (token, registry, profile store), never from
    operator-supplied flags or environment variables. Any
    probe error is a failed signal (fail closed).
    """
    signals = {name: False for name in WINDOWS_SANDBOX_SIGNALS}
    if platform.system() != "Windows":
        return signals
    try:
        import ctypes

        size = ctypes.c_ulong(256)
        buffer = ctypes.create_unicode_buffer(size.value)
        if ctypes.windll.advapi32.GetUserNameW(
            buffer, ctypes.byref(size)
        ):
            signals["token_username_wdag"] = (
                buffer.value == "WDAGUtilityAccount"
            )
    except Exception:
        pass
    try:
        signals["profile_dir_wdag"] = (
            Path.home().name == "WDAGUtilityAccount"
        )
    except Exception:
        pass
    try:
        import winreg

        with winreg.OpenKey(
            winreg.HKEY_LOCAL_MACHINE,
            r"SOFTWARE\Microsoft\Virtual Machine\Guest\Parameters",
        ):
            signals["hyperv_guest_parameters"] = True
    except Exception:
        pass
    try:
        import winreg

        with winreg.OpenKey(
            winreg.HKEY_LOCAL_MACHINE,
            r"HARDWARE\DESCRIPTION\System\BIOS",
        ) as key:
            manufacturer = str(
                winreg.QueryValueEx(key, "SystemManufacturer")[0]
            )
            product = str(
                winreg.QueryValueEx(key, "SystemProductName")[0]
            )
        signals["virtual_bios"] = (
            "microsoft" in manufacturer.lower()
            and "virtual" in product.lower()
        )
    except Exception:
        pass
    try:
        allowed = {
            "wdagutilityaccount",
            "default",
            "default user",
            "public",
            "all users",
            "desktop.ini",
        }
        profiles = {
            entry.name.lower()
            for entry in Path("C:/Users").iterdir()
        }
        signals["only_sandbox_profiles"] = bool(profiles) and (
            profiles <= allowed
            and "wdagutilityaccount" in profiles
        )
    except Exception:
        pass
    return signals


def _launcher_profile_safe(profile: object) -> bool:
    """Access-boundary profile fields from a launcher record.

    Guest-type signals say what the guest looks like; they say
    nothing about networking or mapped-folder configuration.
    Only a host launcher record describing the profile it
    actually launched can carry those claims, and only when
    the profile is the restricted one: networking and
    clipboard disabled, exactly one read-only bundle mapping
    and one writable evidence-outbox mapping.
    """
    if not isinstance(profile, dict):
        return False
    if profile.get("networking") != "Disable":
        return False
    if profile.get("clipboard_redirection") != "Disable":
        return False
    folders = profile.get("mapped_folders")
    if not isinstance(folders, list) or len(folders) != 2:
        return False
    read_only = [f for f in folders if isinstance(f, dict)
                 and f.get("read_only") is True]
    writable = [f for f in folders if isinstance(f, dict)
                and f.get("read_only") is False]
    if len(read_only) != 1 or len(writable) != 1:
        return False
    sandbox_folders = []
    for folder in folders:
        target = folder.get("sandbox_folder")
        if not isinstance(target, str) or len(target) < 4:
            return False
        # Absolute Windows path, not a drive root or profile.
        if target[1:3] not in (":\\", ":/"):
            return False
        lowered = target.lower().replace("/", "\\")
        if lowered.rstrip("\\") in ("c:",) or "\\users\\" in lowered:
            return False
        sandbox_folders.append(lowered.rstrip("\\"))
    return len(set(sandbox_folders)) == 2


def bundle_sha256(bundle_dir: Path) -> str | None:
    """Canonical bundle hash, challenge record excluded.

    Must match scripts/windows_sandbox_launcher.py: sorted
    relative POSIX paths framed path NUL size NUL bytes.
    Symlinks or unreadable files fail closed (None).
    """
    try:
        digest = hashlib.sha256()
        for path in sorted(bundle_dir.rglob("*")):
            rel = path.relative_to(bundle_dir).as_posix()
            if rel == "launcher-record.json":
                continue
            if path.is_symlink():
                return None
            if not path.is_file():
                continue
            data = path.read_bytes()
            digest.update(rel.encode())
            digest.update(b"\0")
            digest.update(str(len(data)).encode())
            digest.update(b"\0")
            digest.update(data)
        return digest.hexdigest()
    except Exception:
        return None


def _is_hex(value: object, length: int) -> bool:
    return (
        isinstance(value, str)
        and len(value) == length
        and all(c in "0123456789abcdef" for c in value)
    )


def verify_launcher_record(
    record: object,
    kind: str | None,
    record_readonly: bool,
    bundle_dir: Path | None = None,
    now: datetime | None = None,
) -> dict[str, object]:
    """Verify a host launcher challenge from inside the guest.

    Guest-side checks only establish that a well-formed,
    fresh, non-dry-run challenge sits in the read-only
    bundle and binds this exact bundle by hash. They do
    NOT authenticate the host launch: anyone can prepare a
    challenge-shaped record. Evidence is verified only by
    host completion after the run (one-time nonce consumed
    against host-owned state outside the mapped folders,
    see windows_sandbox_launcher.py), so `verified` and
    `host_completion_verified` stay False in the guest
    manifest (Dot R4 P2). Prepared/dry-run/stale challenges
    do not even reach challenge_verified.
    """
    result: dict[str, object] = {
        "present": isinstance(record, dict),
        "record_readonly": record_readonly is True,
        "profile_safe": False,
        "challenge_verified": False,
        "host_completion_verified": False,
        "verified": False,
        "launch_id": None,
        "config_sha256": None,
        "bundle_sha256": None,
        "challenge_nonce_sha256": None,
        "dry_run": None,
        "fresh": False,
    }
    if not isinstance(record, dict):
        return result
    if _is_hex(record.get("launch_id"), 32):
        result["launch_id"] = record["launch_id"]
    if _is_hex(record.get("config_sha256"), 64):
        result["config_sha256"] = record["config_sha256"]
    if _is_hex(record.get("bundle_sha256"), 64):
        result["bundle_sha256"] = record["bundle_sha256"]
    nonce = record.get("challenge_nonce")
    if isinstance(nonce, str) and len(nonce) >= 32:
        result["challenge_nonce_sha256"] = hashlib.sha256(
            nonce.encode()
        ).hexdigest()
    result["dry_run"] = record.get("dry_run") is True
    now = now or datetime.now(timezone.utc)
    try:
        issued = datetime.fromisoformat(str(record["issued_at"]))
        expires = datetime.fromisoformat(str(record["expires_at"]))
        result["fresh"] = bool(
            issued.timestamp() - 600 <= now.timestamp()
            <= expires.timestamp()
        )
    except Exception:
        result["fresh"] = False
    bundle_matches = bool(
        bundle_dir is not None
        and result["bundle_sha256"]
        and bundle_sha256(bundle_dir) == result["bundle_sha256"]
    )
    result["bundle_matches"] = bundle_matches
    result["profile_safe"] = _launcher_profile_safe(
        record.get("profile")
    )
    result["challenge_verified"] = bool(
        record.get("record_version") == 2
        and record.get("kind") == kind
        and record_readonly is True
        and result["profile_safe"]
        and result["launch_id"]
        and result["config_sha256"]
        and result["challenge_nonce_sha256"]
        and result["dry_run"] is False
        and result["fresh"]
        and bundle_matches
    )
    return result


def load_launcher_record(
    path: Path | None,
) -> tuple[object, bool, str | None]:
    """Load launcher record + probe its directory read-only."""
    if path is None:
        return None, False, None
    try:
        raw = path.read_bytes()
        record = json.loads(raw.decode("utf-8"))
    except Exception:
        return None, False, None
    record_sha = hashlib.sha256(raw).hexdigest()
    probe = path.parent / f".headed-proof-ro-probe-{os.getpid()}"
    readonly = False
    try:
        probe.write_bytes(b"probe")
        probe.unlink(missing_ok=True)
    except Exception:
        readonly = True
    return record, readonly, record_sha


def isolation_attestation(
    args: argparse.Namespace,
    system_name: str | None = None,
    sandbox_signals: dict[str, bool] | None = None,
    launcher_record: object = None,
    launcher_record_readonly: bool | None = None,
) -> dict[str, object]:
    """Disposable-isolation attestation for non-Linux proof.

    Linux uses the real renderer OS sandbox, so isolation is
    not required there. On non-Linux the shipped renderer is
    fail-closed and only the test-only build may run, inside
    a disposable isolated environment (ADR-0123).

    Guest signals prove guest type only (`guest_detected`);
    they do not prove the access boundary (networking,
    mapped folders), and operator declaration flags prove
    nothing. Launch additionally requires a fresh non-dry-run
    host launcher challenge in the read-only bundle bound to
    this bundle's hash; declared-only or guest-only runs fail
    closed (no launch). Guest attestation is pending host
    completion: `access_boundary_verified` and independent
    isolation stay False until the host consumes the
    one-time nonce (Dot R4 P2). `disposable-vm`
    stays operator-recorded, `independent_isolation_proof:
    false`, distinct from verified Windows Sandbox.
    """
    system = system_name or platform.system()
    required = system != "Linux"
    kind = getattr(args, "isolation_kind", None)
    boundary = getattr(args, "isolation_boundary", None)
    boundary = boundary.strip() if isinstance(boundary, str) else None
    no_user_files = bool(getattr(args, "isolation_no_user_files", False))
    no_credentials = bool(
        getattr(args, "isolation_no_credentials", False)
    )
    synthetic_loopback_only = bool(
        getattr(args, "isolation_synthetic_loopback_only", False)
    )
    if sandbox_signals is None:
        sandbox_signals = (
            windows_sandbox_signals()
            if system == "Windows"
            else {name: False for name in WINDOWS_SANDBOX_SIGNALS}
        )
    signals = {
        name: sandbox_signals.get(name) is True
        for name in WINDOWS_SANDBOX_SIGNALS
    }
    guest_detected = bool(
        system == "Windows" and all(signals.values())
    )
    declared_complete = bool(
        kind in ("windows-sandbox", "disposable-vm")
        and boundary
        and no_user_files
        and no_credentials
        and synthetic_loopback_only
    )
    record_sha = None
    if launcher_record is None and launcher_record_readonly is None:
        record_path = getattr(args, "isolation_launcher_record", None)
        if record_path is not None:
            launcher_record, launcher_record_readonly, record_sha = (
                load_launcher_record(Path(record_path))
            )
    bundle_dir = getattr(args, "isolation_bundle_dir", None)
    record_path = getattr(args, "isolation_launcher_record", None)
    if record_path is not None:
        bundle_dir = Path(record_path).parent
    launcher = verify_launcher_record(
        launcher_record, kind, launcher_record_readonly is True,
        bundle_dir=bundle_dir,
    )
    launcher["record_sha256"] = record_sha
    challenge_verified = launcher["challenge_verified"] is True
    # Guest cannot verify the access boundary or the host
    # launch; only host completion after the run can.
    access_boundary_verified = False
    # Declared flags alone never attest and never launch the
    # test-only binary (Dot R3 P2): guest signals prove guest
    # type only, declarations prove nothing, and the access
    # boundary claims stay pending host completion.
    if kind == "windows-sandbox":
        attested = bool(
            required
            and declared_complete
            and guest_detected
            and challenge_verified
        )
        verification_level = (
            "launcher_challenge_pending_host_completion"
            if attested else "unverified"
        )
        independent = False
    elif kind == "disposable-vm":
        attested = bool(
            required and declared_complete and challenge_verified
        )
        verification_level = (
            "operator_launcher_record" if attested else "unverified"
        )
        independent = False
    else:
        attested = False
        verification_level = "unverified"
        independent = False
    if not required:
        status = "not_required_linux_os_sandbox"
        verification_level = "linux_os_sandbox"
        independent = True
    elif attested and kind == "windows-sandbox":
        status = "attested_pending_host_completion"
    elif attested:
        status = "attested_operator_launcher_record"
    elif declared_complete and kind == "windows-sandbox" and guest_detected:
        status = "guest_detected_access_boundary_unverified"
    elif declared_complete and kind == "windows-sandbox":
        status = "unverified_windows_sandbox_environment"
    elif declared_complete:
        status = "declared_only_access_boundary_unverified"
    elif kind or boundary or no_user_files or no_credentials:
        status = "incomplete"
    else:
        status = "missing"
    return {
        "required": required,
        "status": status,
        "attested": attested,
        "kind": kind,
        "guest_detected": guest_detected,
        "access_boundary_verified": access_boundary_verified,
        "access_boundary_challenge_verified": challenge_verified,
        "host_completion_verified": False,
        "declared": {
            "boundary": boundary,
            "no_user_files": no_user_files,
            "no_credentials": no_credentials,
            "synthetic_loopback_only": synthetic_loopback_only,
        },
        "verified": {
            "no_user_files": False,
            "no_credentials": False,
            "synthetic_loopback_only": False,
        },
        "challenge_claims_pending_host_completion": {
            "no_user_files": challenge_verified,
            "no_credentials": challenge_verified,
            "synthetic_loopback_only": challenge_verified,
        },
        "launcher": launcher,
        "windows_sandbox_signals": signals,
        "verification_level": verification_level,
        "independent_isolation_proof": independent,
        "sandbox_evidence_claimed": False,
    }

def isolation_gate(environment: dict[str, object]) -> str:
    """Final-verdict isolation gate from the probed environment."""
    isolation = environment.get("isolation")
    if not isinstance(isolation, dict) or not isolation.get("required"):
        return "not_required"
    if isolation.get("attested") is not True:
        return "missing"
    artifact = environment.get("artifact_manifest")
    if not isinstance(artifact, dict):
        return "mismatch_test_only_artifact"
    features = artifact.get("cargo_features")
    if not (
        artifact.get("build_kind") == ISOLATED_TEST_ONLY_BUILD_KIND
        and artifact.get("shipped") is False
        and isinstance(features, list)
        and ISOLATED_TEST_ONLY_FEATURE in features
    ):
        return "mismatch_test_only_artifact"
    return "attested"


def valid_git_sha(value: object) -> bool:
    return (
        isinstance(value, str)
        and len(value) == 40
        and all(c in "0123456789abcdef" for c in value)
    )


def artifact_identity(
    shell_bin: Path,
    renderer_bin: Path,
    shell_sha256: str | None,
    renderer_sha256: str | None,
) -> dict[str, object] | None:
    """Identity claim from a CI artifact manifest beside the exes.

    The proof PC may have neither Git nor a checkout; the
    downloaded artifact's manifest.json (placed beside the
    exes) then carries the claimed source identity.
    `bytes_match` only proves the adjacent metadata agrees
    with the actual exe bytes; it does not by itself confirm
    the claimed commit (see source_identity in the probe).
    Malformed metadata is an evidence result, never an
    exception: this runs after the interactive runs, when
    losing the final manifest would waste the whole proof.
    """
    manifest_path = shell_bin.parent / "manifest.json"
    if not manifest_path.exists():
        return None
    invalid = {
        "path": str(manifest_path),
        "valid": False,
        "git_sha": None,
        "git_sha_valid": False,
        "ref": None,
        "profile": None,
        "workflow_run_id": None,
        "repository": None,
        "build_kind": None,
        "shipped": None,
        "cargo_features": None,
        "bytes_match": False,
    }
    try:
        data = json.loads(manifest_path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return invalid
    if not isinstance(data, dict):
        return invalid
    recorded: dict[str, str] = {}
    files = data.get("files")
    if isinstance(files, list):
        for entry in files:
            if not isinstance(entry, dict):
                continue
            name = entry.get("name")
            sha = entry.get("sha256")
            if isinstance(name, str) and isinstance(sha, str):
                recorded[name] = sha
    bytes_match = (
        shell_sha256 is not None
        and renderer_sha256 is not None
        and recorded.get(shell_bin.name) == shell_sha256
        and recorded.get(renderer_bin.name) == renderer_sha256
    )
    git_sha = data.get("git_sha")
    ref = data.get("ref")
    profile = data.get("profile")
    run_id = data.get("workflow_run_id")
    repository = data.get("repository")
    build_kind = data.get("build_kind")
    shipped = data.get("shipped")
    cargo_features = data.get("cargo_features")
    return {
        "path": str(manifest_path),
        "valid": True,
        "git_sha": git_sha if isinstance(git_sha, str) else None,
        "git_sha_valid": valid_git_sha(git_sha),
        "ref": ref if isinstance(ref, str) else None,
        "profile": profile if isinstance(profile, str) else None,
        "workflow_run_id": (
            str(run_id)
            if isinstance(run_id, (str, int))
            and str(run_id).isdigit()
            else None
        ),
        "repository": repository if isinstance(repository, str) else None,
        "build_kind": build_kind if isinstance(build_kind, str) else None,
        "shipped": shipped if isinstance(shipped, bool) else None,
        "cargo_features": (
            [item for item in cargo_features if isinstance(item, str)]
            if isinstance(cargo_features, list)
            else None
        ),
        "bytes_match": bytes_match,
    }


def valid_artifact_digest(value: object) -> bool:
    if not isinstance(value, str):
        return False
    digest = value.removeprefix("sha256:")
    return len(digest) == 64 and all(
        c in "0123456789abcdef" for c in digest
    )


def trusted_artifact_verification(
    archive_path: Path | None,
    digest: object,
    shell_name: str,
    renderer_name: str,
    shell_sha256: str | None,
    renderer_sha256: str | None,
    expected_git_sha: str | None,
    trusted_run_id: object,
) -> dict[str, object]:
    """Bind the executed pair to the selected workflow artifact.

    A digest string alone proves nothing about the local
    bytes: an operator mix-up could pair correct GitHub
    metadata with an extracted pair from another package.
    Verification therefore hashes the actual downloaded
    archive against the independently supplied digest, then
    reads the pair and manifest from inside that archive and
    compares them with the executed pair. Any missing or
    mismatched piece fails closed (verified=False); the
    caller decides pending vs mismatch from `supplied`.
    """
    result: dict[str, object] = {
        "supplied": archive_path is not None,
        "path": str(archive_path) if archive_path else None,
        "archive_sha256": None,
        "digest_match": False,
        "pair_match": False,
        "manifest_match": False,
        "verified": False,
        "reason": "archive_not_supplied",
        "single_open_handle": False,
    }
    if archive_path is None:
        return result
    if not valid_artifact_digest(digest):
        result["reason"] = "digest_malformed"
        return result
    # One stable open handle for both steps: hash from the
    # open file, then read zip entries from the same handle.
    # Reopening by path would let a swapped archive make the
    # digest describe different bytes than the pair read back.
    try:
        handle = archive_path.open("rb")
    except OSError:
        result["reason"] = "archive_unreadable"
        return result
    with handle:
        result["single_open_handle"] = True
        digest_hash = hashlib.sha256()
        try:
            for chunk in iter(lambda: handle.read(1024 * 1024), b""):
                digest_hash.update(chunk)
        except OSError:
            result["reason"] = "archive_unreadable"
            return result
        archive_sha256 = digest_hash.hexdigest()
        result["archive_sha256"] = archive_sha256
        expected_digest = str(digest).removeprefix("sha256:")
        if archive_sha256 != expected_digest:
            result["reason"] = "archive_digest_mismatch"
            return result
        result["digest_match"] = True
        try:
            # Rewind inside the I/O catch: a seek failure is a
            # stored unreadable/malformed reason, never a
            # traceback that loses the manifest.
            handle.seek(0)
            with zipfile.ZipFile(handle) as archive:
                entries: dict[str, list[str]] = {}
                for name in archive.namelist():
                    if name.endswith("/"):
                        continue
                    entries.setdefault(Path(name).name, []).append(name)
                wanted = (shell_name, renderer_name, "manifest.json")
                if any(len(entries.get(name, [])) != 1 for name in wanted):
                    result["reason"] = "archive_entries_missing_or_ambiguous"
                    return result
                archived_hashes = {
                    name: hashlib.sha256(
                        archive.read(entries[name][0])
                    ).hexdigest()
                    for name in (shell_name, renderer_name)
                }
                manifest_data = json.loads(
                    archive.read(entries["manifest.json"][0]).decode("utf-8")
                )
        except (OSError, ValueError, zipfile.BadZipFile, KeyError):
            result["reason"] = "archive_unreadable_or_malformed"
            return result
    if (
        archived_hashes[shell_name] != shell_sha256
        or archived_hashes[renderer_name] != renderer_sha256
    ):
        result["reason"] = "executed_pair_not_in_archive"
        return result
    result["pair_match"] = True
    if not isinstance(manifest_data, dict):
        result["reason"] = "archive_manifest_malformed"
        return result
    recorded: dict[str, str] = {}
    files = manifest_data.get("files")
    if isinstance(files, list):
        for entry in files:
            if isinstance(entry, dict):
                name, sha = entry.get("name"), entry.get("sha256")
                if isinstance(name, str) and isinstance(sha, str):
                    recorded[name] = sha
    run_id = manifest_data.get("workflow_run_id")
    if (
        manifest_data.get("git_sha") != expected_git_sha
        or str(run_id) != str(trusted_run_id)
        or recorded.get(shell_name) != shell_sha256
        or recorded.get(renderer_name) != renderer_sha256
    ):
        result["reason"] = "archive_manifest_mismatch"
        return result
    result["manifest_match"] = True
    result["verified"] = True
    result["reason"] = "verified"
    return result


def source_identity(
    git_sha: str | None,
    git_status: str,
    artifact: dict[str, object] | None,
    expected_git_sha: str | None,
    trusted: dict[str, object] | None = None,
) -> str:
    """Provenance verdict, distinct from mere bytes agreement.

    Confirmed only when an independently supplied expected
    SHA (e.g. the merged main SHA read from GitHub, never
    copied from the artifact itself) matches the binaries
    actually run. When artifact evidence is present beside
    the exe pair it is authoritative for the pair: a matching
    checkout HEAD proves the source tree, not stale binaries
    left in target/debug, so it never overrides a discordant
    artifact manifest. A bare matching checkout is
    source-only preparation, never confirmed executable
    identity: stale binaries left in target/debug from a
    previous build are not linked to the checkout bytes by
    HEAD alone. Confirmation requires a build-produced
    record tying the exact pair to the SHA (the manifest
    beside the pair, bytes verified) checked against the
    independently supplied expected SHA. Anything else is
    explicitly unverified or a mismatch, never silently
    accepted.
    """
    if expected_git_sha is None:
        return "unverified_no_expected_sha"
    if artifact is not None:
        if not (
            artifact.get("bytes_match") is True
            and artifact.get("git_sha_valid") is True
            and artifact.get("git_sha") == expected_git_sha
        ):
            return "mismatch_expected_sha"
        if not trusted:
            return "self_consistent_artifact_unprovenanced"
        run_id = trusted.get("run_id")
        digest = trusted.get("artifact_digest")
        if not (
            isinstance(run_id, str)
            and run_id.isdigit()
            and artifact.get("workflow_run_id") == run_id
            and valid_artifact_digest(digest)
        ):
            return "mismatch_trusted_provenance"
        # Run id + digest strings are metadata claims, not
        # proof about these bytes. Confirmation additionally
        # requires the downloaded archive itself, hashed
        # against the digest, with the executed pair and
        # manifest read back from inside it. Metadata without
        # the archive is pending verification, never
        # confirmed and never merely pending visual review;
        # a supplied archive that does not bind fails closed.
        verification = trusted.get("archive_verification")
        if isinstance(verification, dict) and verification.get(
            "verified"
        ) is True:
            return "confirmed_artifact"
        if isinstance(verification, dict) and verification.get(
            "supplied"
        ) is True:
            return "mismatch_trusted_provenance"
        return "pending_provenance_verification"
    if git_status == "ok" and git_sha == expected_git_sha:
        return "source_only_checkout"
    return "mismatch_expected_sha"


def environment_probe(
    shell_bin: Path,
    screenshot_tool: str,
    expected_git_sha: str | None = None,
    trusted: dict[str, object] | None = None,
    trusted_archive: Path | None = None,
    isolation: dict[str, object] | None = None,
) -> dict[str, object]:
    # Git is optional evidence, never a prerequisite: the
    # proof PC may run from a CI artifact with no Git and no
    # checkout. A missing git binary must not crash manifest
    # formation after the interactive runs complete.
    git_sha = None
    git_status = "unavailable"
    try:
        completed = subprocess.run(
            ["git", "-C", str(ROOT), "rev-parse", "HEAD"],
            check=False,
            capture_output=True,
            text=True,
        )
    except OSError:
        completed = None
    if completed is not None:
        if completed.returncode == 0:
            git_sha = completed.stdout.strip()
            git_status = "ok"
        else:
            git_status = "error"
    suffix = ".exe" if platform.system() == "Windows" else ""
    renderer_bin = shell_bin.parent / f"tab_renderer{suffix}"
    shell_sha256, shell_sha256_error = sha256_file_or_error(shell_bin)
    renderer_sha256, renderer_sha256_error = sha256_file_or_error(
        renderer_bin
    )
    artifact = artifact_identity(
        shell_bin, renderer_bin, shell_sha256, renderer_sha256
    )
    if trusted is not None or trusted_archive is not None:
        trusted = dict(trusted or {})
        trusted["archive_verification"] = trusted_artifact_verification(
            trusted_archive,
            trusted.get("artifact_digest"),
            shell_bin.name,
            renderer_bin.name,
            shell_sha256,
            renderer_sha256,
            expected_git_sha,
            trusted.get("run_id"),
        )
    return {
        "platform": platform.platform(),
        "system": platform.system(),
        "machine": platform.machine(),
        "python": platform.python_version(),
        "display_env": {
            key: os.environ.get(key)
            for key in ("DISPLAY", "WAYLAND_DISPLAY", "XDG_SESSION_TYPE")
        },
        "git_sha": git_sha,
        "git_status": git_status,
        "artifact_manifest": artifact,
        "isolation": isolation,
        "expected_git_sha": expected_git_sha,
        "trusted_provenance": trusted,
        "source_identity": source_identity(
            git_sha, git_status, artifact, expected_git_sha, trusted
        ),
        "shell_bin": str(shell_bin),
        "shell_sha256": shell_sha256,
        "shell_sha256_error": shell_sha256_error,
        "renderer_bin": str(renderer_bin),
        "renderer_sha256": renderer_sha256,
        "renderer_sha256_error": renderer_sha256_error,
        "screenshot_tool_requested": screenshot_tool,
        "screenshot_tools_available": {
            tool: bool(shutil.which(tool))
            for tool in ("grim", "scrot", "import", "gnome-screenshot", "powershell")
        },
    }


def default_shell_bin() -> Path:
    suffix = ".exe" if platform.system() == "Windows" else ""
    return ROOT / "target" / "debug" / f"browser_shell{suffix}"


def stage_pair(
    shell_bin: Path, renderer_bin: Path, stage_dir: Path
) -> dict[str, object]:
    """Copy the pair into a private run directory pre-launch.

    Hashing the operator's paths after the runs would let a
    rebuild or re-extract between attempts (or after them)
    make provenance describe a different pair than the one
    that produced the evidence. Both attempts therefore
    execute the same staged copies, hashed when staged and
    re-hashed before and after every attempt.
    """
    stage_dir.mkdir(parents=True, exist_ok=False)
    try:
        stage_dir.chmod(0o700)
    except OSError:
        pass
    staged: dict[str, object] = {"stage_dir": str(stage_dir)}
    errors: list[str] = []
    for key, source in (("shell", shell_bin), ("renderer", renderer_bin)):
        target = stage_dir / source.name
        staged[f"{key}_bin"] = str(target)
        staged[f"{key}_source"] = str(source)
        try:
            shutil.copyfile(source, target)
        except OSError as err:
            # Missing/locked source is a stored fail, never a
            # traceback before any manifest exists.
            staged[f"{key}_sha256"] = None
            staged[f"{key}_error"] = f"{type(err).__name__}: {err}"
            errors.append(f"{key}: {staged[f'{key}_error']}")
            continue
        try:
            target.chmod(0o555)
        except OSError:
            pass
        digest, error = sha256_file_or_error(target)
        staged[f"{key}_sha256"] = digest
        staged[f"{key}_error"] = error
        if error is not None:
            errors.append(f"{key}: {error}")
    manifest_source = shell_bin.parent / "manifest.json"
    staged_manifest = stage_dir / "manifest.json"
    try:
        manifest_present = manifest_source.exists()
    except OSError as err:
        # Path probe failure is a stored fail, not a crash.
        staged["manifest_copied"] = False
        staged["manifest_sha256"] = None
        staged["manifest_error"] = f"{type(err).__name__}: {err}"
        errors.append(f"manifest: {staged['manifest_error']}")
        staged["errors"] = errors
        return staged
    if manifest_present:
        try:
            shutil.copyfile(manifest_source, staged_manifest)
        except OSError as err:
            staged["manifest_copied"] = False
            staged["manifest_sha256"] = None
            staged["manifest_error"] = f"{type(err).__name__}: {err}"
            errors.append(f"manifest: {staged['manifest_error']}")
        else:
            try:
                staged_manifest.chmod(0o444)
            except OSError:
                pass
            staged["manifest_copied"] = True
            digest, error = sha256_file_or_error(staged_manifest)
            staged["manifest_sha256"] = digest
            staged["manifest_error"] = error
            if error is not None:
                errors.append(f"manifest: {error}")
    else:
        staged["manifest_copied"] = False
        staged["manifest_sha256"] = None
        staged["manifest_error"] = None
    staged["errors"] = errors
    return staged


def staged_identity_record(
    staged: dict[str, object], attempt: int, phase: str
) -> dict[str, object]:
    """Explicit per-attempt identity of the staged pair."""
    record: dict[str, object] = {"attempt": attempt, "phase": phase}
    matches = True
    for key in ("shell", "renderer"):
        path = Path(str(staged[f"{key}_bin"]))
        current, error = sha256_file_or_error(path)
        record[f"{key}_sha256"] = current
        record[f"{key}_sha256_error"] = error
        # An unreadable staged file never matches, even if
        # staging also failed to hash it (None == None).
        record[f"{key}_matches_stage"] = (
            error is None and current == staged[f"{key}_sha256"]
        )
        matches = matches and record[f"{key}_matches_stage"] is True
    manifest = Path(str(staged["stage_dir"])) / "manifest.json"
    if staged.get("manifest_copied") is True:
        record["manifest_present"] = True
        current_manifest, manifest_error = sha256_file_or_error(manifest)
        record["manifest_matches_stage"] = (
            manifest_error is None
            and current_manifest == staged.get("manifest_sha256")
        )
    else:
        # No manifest was staged: a manifest appearing in the
        # stage dir afterwards (absent -> present) is a
        # mismatch, never a silent match. Presence + digest
        # are compared, and a probe/hash error also fails.
        try:
            manifest_present = manifest.exists()
        except OSError as err:
            manifest_present = True
            current_manifest = None
            manifest_error = f"{type(err).__name__}: {err}"
        else:
            if manifest_present:
                current_manifest, manifest_error = (
                    sha256_file_or_error(manifest)
                )
            else:
                current_manifest, manifest_error = None, None
        record["manifest_present"] = manifest_present
        record["manifest_matches_stage"] = (
            not manifest_present
            and manifest_error is None
            and staged.get("manifest_sha256") is None
            and staged.get("manifest_error") is None
        )
    record["manifest_sha256"] = current_manifest
    record["manifest_sha256_error"] = manifest_error
    matches = matches and record["manifest_matches_stage"] is True
    record["matches_stage"] = matches
    return record


# --- Automated OS input driver (Linux virtual display only) ---
# xdotool injects real X11 pointer/key events into the headed
# window from outside the shell process. This is automated
# input on a virtual display: preparation evidence only, it
# can never be real-display H1/H2 proof, so parse_args
# restricts it to --display-kind virtual on Linux.
# Coordinates are renderer-space (920x760 viewport) targets
# for the fixture controls; they are mapped through the
# shell layout (1320x840 window, 360px right side panel, so
# the viewport occupies the left 960x840) and the actual
# window geometry reported by xdotool.
# Calibrated from the first Xvfb CI screenshot (run
# 50737474639): control boxes are large (420px wide), so
# these centers have wide margins.
XDOTOOL_TARGETS = {
    "proof_button": (230, 181),
    "type_input": (230, 305),
    "submit_button": (230, 380),
    "scroller": (700, 400),
}
SHELL_WINDOW = (1320, 840)
SHELL_SIDE_PANEL = 360
RENDERER_VIEWPORT = (920, 760)


def xdotool_screen_point(
    target: tuple[int, int],
    window: tuple[int, int, int, int],
) -> tuple[int, int]:
    """Map a renderer-space point to screen coordinates.

    window is (x, y, width, height) from xdotool geometry.
    The egui viewport is the window minus the right side
    panel, stretched over the renderer viewport.
    """
    win_x, win_y, win_w, win_h = window
    viewport_w = win_w * (SHELL_WINDOW[0] - SHELL_SIDE_PANEL) / SHELL_WINDOW[0]
    return (
        round(win_x + target[0] * viewport_w / RENDERER_VIEWPORT[0]),
        round(win_y + target[1] * win_h / RENDERER_VIEWPORT[1]),
    )


def xdotool_viewport_bounds(window: tuple[int, int, int, int]) -> tuple[int, int, int, int]:
    left, top, _, _ = window
    right, bottom = xdotool_screen_point(RENDERER_VIEWPORT, window)
    return left, top, right, bottom


def xdotool_jiggle_candidates(
    target: tuple[int, int], bounds: tuple[int, int, int, int],
) -> Iterator[tuple[int, int]]:
    """Yield up to four distinct root-coordinate offsets inside the viewport."""
    left, top, right, bottom = bounds
    x, y = target
    seen = {target}
    for dx, dy in ((12, 0), (-12, 0), (0, 12), (0, -12)):
        point = (min(max(x + dx, left), right - 1), min(max(y + dy, top), bottom - 1))
        if point not in seen:
            seen.add(point)
            yield point


def _xdotool(*args: str, timeout: float = 15.0) -> str:
    completed = subprocess.run(
        ["xdotool", *args],
        check=False, capture_output=True, text=True, timeout=timeout,
    )
    if completed.returncode != 0:
        raise RuntimeError(
            f"xdotool {' '.join(args)} failed rc={completed.returncode}: "
            f"{completed.stderr.strip()[-300:]}"
        )
    return completed.stdout.strip()


def _xdotool_shell_values(output: str) -> dict[str, str]:
    return dict(line.split("=", 1) for line in output.splitlines() if "=" in line)


def _xdotool_pointer() -> tuple[int, int]:
    values = _xdotool_shell_values(_xdotool("getmouselocation", "--shell", timeout=2.0))
    try:
        return int(values["X"]), int(values["Y"])
    except (KeyError, ValueError) as err:
        raise RuntimeError(f"invalid xdotool pointer location: {err}") from err


def _xdotool_click(
    target_name: str, window: tuple[int, int, int, int], button: str,
) -> None:
    target = xdotool_screen_point(XDOTOOL_TARGETS[target_name], window)
    bounds = xdotool_viewport_bounds(window)
    left, top, right, bottom = bounds
    if not (left <= target[0] < right and top <= target[1] < bottom):
        raise RuntimeError(f"xdotool {target_name} target {target} outside mapped viewport: {window=}")

    def move(point: tuple[int, int]) -> tuple[int, int]:
        _xdotool("mousemove", "--sync", "--", str(point[0]), str(point[1]), timeout=2.0)
        pointer = _xdotool_pointer()
        # X11 sync does not guarantee the shell has processed CursorMoved.
        time.sleep(0.1)
        return pointer

    # getdisplaygeometry can describe one monitor; window, mousemove and
    # pointer coordinates are relative to the X11 root. Trust the observed
    # pointer instead, since X11 can clamp a requested position.
    pointer = _xdotool_pointer()
    last_error: subprocess.TimeoutExpired | None = None
    for candidate in xdotool_jiggle_candidates(target, bounds):
        if candidate == pointer:
            continue  # Older xdotool waits even for a same-position move.
        before = pointer
        try:
            pointer = move(candidate)
        except subprocess.TimeoutExpired as err:
            last_error = err
            pointer = _xdotool_pointer()
            continue
        if (
            pointer not in (before, target)
            and left <= pointer[0] < right and top <= pointer[1] < bottom
        ):
            break
    else:
        raise RuntimeError(
            f"xdotool {target_name}: no distinct jiggle reached; {target=}, {pointer=}, {window=}"
        ) from last_error

    try:
        pointer = move(target)
    except subprocess.TimeoutExpired as err:
        raise RuntimeError(
            f"xdotool {target_name}: target move timed out; {target=}, last_{pointer=}, {window=}"
        ) from err
    if pointer != target:
        raise RuntimeError(
            f"xdotool {target_name}: target not reached; {target=}, {pointer=}, {window=}"
        )
    _xdotool("click", button, timeout=2.0)
    time.sleep(0.5)


def _xdotool_geometry(window_id: str) -> tuple[int, int, int, int]:
    values = _xdotool_shell_values(_xdotool("getwindowgeometry", "--shell", window_id))
    try:
        return (
            int(values["X"]), int(values["Y"]),
            int(values["WIDTH"]), int(values["HEIGHT"]),
        )
    except (KeyError, ValueError) as err:
        raise RuntimeError(f"invalid xdotool geometry for {window_id}: {err}") from err


def xdotool_window_geometry(timeout: float = 30.0) -> tuple[str, tuple[int, int, int, int]]:
    deadline = time.monotonic() + timeout
    last_error: Exception | None = None
    while time.monotonic() < deadline:
        try:
            window_id = _xdotool(
                "search", "--name", "AI Browser Headed Proof"
            ).splitlines()[0]
            return window_id, _xdotool_geometry(window_id)
        except Exception as err:  # window may not be mapped yet
            last_error = err
            time.sleep(0.25)
    raise RuntimeError(f"headed window not found via xdotool: {last_error}")


def _xdotool_diagnostic(*args: str) -> str:
    try:
        return repr(_xdotool(*args, timeout=2.0)[:300])
    except Exception as err:  # diagnostics must not replace the click failure
        return f"unavailable ({type(err).__name__}: {str(err)[:200]!r})"


def wait_for_input(
    shell_log: Path, kind: str, count: int,
    process: subprocess.Popen[bytes], timeout: float = 20.0,
) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        seen = sum(
            1 for event in read_events(shell_log)
            if event.get("event") == "human_input_forwarded"
            and event.get("kind") == kind
        )
        if seen >= count:
            return
        if process.poll() is not None:
            break
        time.sleep(0.1)
    raise RuntimeError(f"xdotool {kind} input not forwarded (wanted {count})")


def xdotool_checkpoints(
    args: argparse.Namespace,
    run_dir: Path,
    shell_log: Path,
    process: subprocess.Popen[bytes],
    server: FixtureServer,
    screenshots: list[dict[str, object]],
) -> dict[str, object]:
    """Drive click/type/scroll/submit/close via X11 events."""
    if not shutil.which("xdotool"):
        raise RuntimeError("xdotool not installed")
    window_id, window = xdotool_window_geometry()
    record: dict[str, object] = {
        "driver": "xdotool",
        "window_id": window_id,
        "window_geometry": window,
        "targets_renderer_space": XDOTOOL_TARGETS,
    }

    def click(target_name: str, button: str = "1") -> None:
        _xdotool_click(target_name, window, button)

    def click_until_forwarded(
        target_name: str, kind: str, count: int
    ) -> None:
        nonlocal window
        # X11 synthetic input under software GL can be dropped
        # or delayed; retry the OS-level click a bounded number
        # of times, each time requiring the shell's forwarded
        # evidence event. Exhaustion is a hard failure with a
        # debug screenshot, never a silent pass.
        last_error: Exception | None = None
        for _ in range(4):
            # Activation needs a window manager (openbox in CI).
            # Try both independently; only forwarded evidence counts.
            for command in ("windowactivate", "windowfocus"):
                try:
                    _xdotool(command, "--sync", window_id, timeout=2.0)
                except (RuntimeError, OSError, subprocess.TimeoutExpired):
                    pass
            time.sleep(0.5)
            try:
                # The window manager may have moved the window during activation.
                window = _xdotool_geometry(window_id)
                record["window_geometry"] = window
                click(target_name)
                wait_for_input(shell_log, kind, count, process, timeout=5.0)
                return
            except (RuntimeError, OSError, subprocess.TimeoutExpired) as err:
                last_error = err
        mouse = _xdotool_diagnostic("getmouselocation", "--shell")
        focus = _xdotool_diagnostic("getwindowfocus", "-f")
        debug_path = run_dir / f"debug-{target_name}.png"
        try:
            screenshot = capture_screenshot(args.screenshot_tool, debug_path)["status"]
        except Exception as err:  # keep the original failure if capture fails
            screenshot = f"failed ({type(err).__name__})"
        raise RuntimeError(
            f"xdotool {kind} on {target_name} not forwarded "
            f"after 4 attempts: {last_error}; window_id={window_id}, "
            f"last_geometry={window}, getmouselocation={mouse}, "
            f"getwindowfocus={focus}, {debug_path.name}={screenshot}"
        ) from last_error

    def shot(filename: str) -> None:
        screenshots.append(
            capture_screenshot(args.screenshot_tool, run_dir / filename)
        )

    click_until_forwarded("proof_button", "click", 1)
    shot("02-clicked.png")

    click_until_forwarded("type_input", "click", 2)
    _xdotool("type", "--delay", "120", "proof")
    wait_for_input(shell_log, "key", 5, process)
    time.sleep(0.5)
    shot("03-typed.png")

    # Wheel-down over page background (X11 button 5): the
    # document scrolls (tall spacer), shifting page content
    # visibly between 03/04 screenshots. Wheel over the
    # inner scroller would move only its paint, which this
    # engine does not expose to JS or screenshots reliably.
    for _ in range(3):
        click("scroller", button="5")
    wait_for_input(shell_log, "scroll", 1, process)
    shot("04-scrolled.png")
    # Restore scroll position so submit coordinates hold.
    for _ in range(3):
        click("scroller", button="4")
    time.sleep(0.5)

    click("submit_button")
    deadline = time.monotonic() + 20.0
    while time.monotonic() < deadline:
        if any(
            request.get("path") == "/submitted"
            and isinstance(request.get("query"), dict)
            and request["query"].get("q") == ["proof"]
            for request in server.requests
        ):
            break
        if process.poll() is not None:
            break
        time.sleep(0.1)
    else:
        raise RuntimeError("form submit not observed by fixture server")
    # The submitted hidden fields are the fixture's own
    # record of the click counter / scroller position;
    # forwarded-but-ignored input fails here, not silently.
    submitted_query = next(
        request["query"]
        for request in server.requests
        if request.get("path") == "/submitted"
        and isinstance(request.get("query"), dict)
        and request["query"].get("q") == ["proof"]
    )
    record["fixture_observed"] = {
        "clicks": submitted_query.get("clicks"),
    }
    time.sleep(0.5)
    shot("05-submitted.png")

    # Close via the window manager (Alt+F4), falling back to
    # WM_DELETE (windowclose). Either must produce the
    # shell's close_requested + clean renderer exit; the
    # harness wait afterwards enforces exit code 0.
    _xdotool("key", "alt+F4")
    deadline = time.monotonic() + 10.0
    while time.monotonic() < deadline and process.poll() is None:
        time.sleep(0.25)
    if process.poll() is None:
        _xdotool("windowclose", window_id)
    return record



def run_once(args: argparse.Namespace, run_dir: Path) -> dict[str, object]:
    run_dir.mkdir(parents=True, exist_ok=False)
    (run_dir / "fixture.html").write_text(FIXTURE_HTML, encoding="utf-8")
    shell_log = run_dir / "shell.jsonl"
    stdout_path = run_dir / "shell.stdout.log"
    stderr_path = run_dir / "shell.stderr.log"
    screenshots: list[dict[str, object]] = []

    with FixtureServer() as server:
        with stdout_path.open("wb") as stdout, stderr_path.open("wb") as stderr:
            process = subprocess.Popen(
                [
                    str(args.shell_bin),
                    "--headed-proof",
                    "--url",
                    server.url,
                    "--evidence-log",
                    str(shell_log),
                ],
                cwd=ROOT,
                stdout=stdout,
                stderr=stderr,
            )
            try:
                wait_for_events(
                    shell_log,
                    {
                        "proof_started",
                        "window_created",
                        "gpu_initialized",
                        "navigation_committed",
                        "renderer_frame_received",
                        "first_surface_presented",
                    },
                    process,
                )
                screenshots.append(
                    capture_screenshot(args.screenshot_tool, run_dir / "01-initial.png")
                )
                input_record = None
                if getattr(args, "input_driver", "operator") == "xdotool":
                    input_record = xdotool_checkpoints(
                        args, run_dir, shell_log, process, server, screenshots
                    )
                elif not args.non_interactive:
                    checkpoints = [
                        (
                            "02-clicked.png",
                            "Click 'Click proof button' once in the headed window, "
                            "then press Enter here.",
                        ),
                        (
                            "03-typed.png",
                            "Click the 'Type proof' input, type exactly: proof, "
                            "then press Enter here.",
                        ),
                        (
                            "04-scrolled.png",
                            "Scroll inside the bordered scroll box, then press Enter here.",
                        ),
                        (
                            "05-submitted.png",
                            "Click 'Submit proof' (or press Enter in the input), "
                            "wait for 'Submitted proof', then press Enter here.",
                        ),
                    ]
                    for filename, prompt in checkpoints:
                        input(prompt + " ")
                        time.sleep(0.5)
                        screenshots.append(
                            capture_screenshot(args.screenshot_tool, run_dir / filename)
                        )
                    input("Close the headed proof window, then press Enter here. ")
                else:
                    print(
                        "Non-interactive run: close the headed proof window to finish.",
                        flush=True,
                    )
                exit_code = process.wait(timeout=30)
            except BaseException:
                if process.poll() is None:
                    process.terminate()
                    try:
                        process.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait(timeout=5)
                raise

        events = read_events(shell_log)
        result = validate_run(
            events,
            server.requests,
            screenshots,
            exit_code,
            interactive=not args.non_interactive,
        )
        fixture_sha256, fixture_sha256_error = sha256_file_or_error(
            run_dir / "fixture.html"
        )
        shell_log_sha256, shell_log_sha256_error = sha256_file_or_error(
            shell_log
        )
        if fixture_sha256_error or shell_log_sha256_error:
            result["verdict"] = "fail"
        result.update(
            {
                "fixture_url": server.url,
                "fixture_sha256": fixture_sha256,
                "fixture_sha256_error": fixture_sha256_error,
                "shell_log": str(shell_log),
                "shell_log_sha256": shell_log_sha256,
                "shell_log_sha256_error": shell_log_sha256_error,
                "requests": server.requests,
                "screenshots": screenshots,
                "exit_code": exit_code,
                "input_driver": getattr(args, "input_driver", "operator"),
                "input_record": input_record,
            }
        )
        # main() persists the result only after the post-run identity check.
        return result


def self_test_xdotool_checkpoints() -> None:
    """Exercise the actual checkpoint wiring without X11 or wall-clock waits."""
    from unittest.mock import Mock, patch

    process = Mock(spec=subprocess.Popen)
    process.poll.return_value = None
    server = Mock(spec=FixtureServer, requests=[])
    trace: list[tuple[object, ...]] = []
    left_presses = 0
    # Start on the preferred jiggle point for the visible left-edge target.
    # Skipping it exercises the negative candidate and X11 clamping.
    pointer = (17, 257)
    stall_moves = False
    root = (1400, 900)

    def fake_xdotool(*args: str, timeout: float = 15.0) -> str:
        nonlocal left_presses, pointer
        trace.append(args)
        match args:
            case ("search", "--name", "AI Browser Headed Proof"):
                return "123"
            case ("getwindowgeometry", "--shell", "123"):
                # Move the window after the dropped click, independent of reads.
                x, y = (-235, 57) if left_presses == 0 else (669, 57)
                return f"X={x}\nY={y}\nWIDTH=1320\nHEIGHT=840"
            case ("windowactivate" | "windowfocus", "--sync", "123"):
                pass
            case ("getdisplaygeometry",):
                # Xinerama can report only the first monitor despite a larger root.
                return "800 900" if root[0] == 2120 else f"{root[0]} {root[1]}"
            case ("getmouselocation", "--shell"):
                assert 0 < timeout <= 2.0, timeout
                return f"X={pointer[0]}\nY={pointer[1]}"
            case ("mousemove", "--sync", "--", x, y):
                assert 0 < timeout <= 2.0, timeout
                # Model X11 clamping and older xdotool's same-position wait.
                point = (
                    min(max(0, int(x)), root[0] - 1),
                    min(max(0, int(y)), root[1] - 1),
                )
                if stall_moves or point == pointer:
                    raise subprocess.TimeoutExpired(args, timeout)
                pointer = point
            case ("click", "1" | "4" | "5"):
                assert 0 < timeout <= 2.0, timeout
                if args[1] == "1":
                    left_presses += 1
                    if left_presses == 4:
                        server.requests.append(
                            {"path": "/submitted", "query": {"q": ["proof"], "clicks": ["1"]}}
                        )
                elif args[1] == "4" and trace.count(("click", "4")) == 3:
                    pointer = (909, 477)  # Simulate arriving at submit before its click.
            case ("type", "--delay", "120", "proof"):
                pass
            case ("getwindowfocus", "-f"):
                return "123"
            case ("key", "alt+F4"):
                process.poll.return_value = 0
            case _:
                raise AssertionError(f"unexpected xdotool command: {args}")
        return ""

    def fake_wait(
        _log: Path, kind: str, count: int, _process: object, **_kwargs: object,
    ) -> None:
        # Only the first left press is dropped. The trace checks its target
        # independently, so dropping it here cannot mask a stale coordinate.
        if kind == "click" and left_presses - 1 < count:
            raise RuntimeError("click not forwarded")

    def fake_capture(_tool: str, path: Path) -> dict[str, object]:
        trace.append(("capture", path.name))
        return {"path": str(path), "status": "captured"}

    with (
        patch.dict(globals(), {
            "_xdotool": fake_xdotool,
            "wait_for_input": fake_wait,
            "capture_screenshot": fake_capture,
        }),
        patch.object(shutil, "which", return_value="xdotool"),
        patch.object(time, "sleep", side_effect=lambda seconds: trace.append(("sleep", seconds))),
    ):
        args = argparse.Namespace(screenshot_tool="scrot")
        screenshots: list[dict[str, object]] = []
        record = xdotool_checkpoints(
            args, Path("mock-run"), Path("mock-shell.jsonl"), process, server, screenshots,
        )
        first_run_trace = trace[:]
        trace.clear()
        left_presses = 0
        pointer = (5, 257)
        stall_moves = True
        try:
            xdotool_checkpoints(
                args, Path("mock-run"), Path("mock-shell.jsonl"), process, server, [],
            )
        except RuntimeError as err:
            assert isinstance(err.__cause__, RuntimeError)
            assert isinstance(err.__cause__.__cause__, subprocess.TimeoutExpired)
            assert "after 4 attempts" in str(err)
            for detail in (
                "window_id=123", "last_geometry=", "getmouselocation=",
                "getwindowfocus='123'", "debug-proof_button.png=captured",
            ):
                assert detail in str(err), str(err)
        else:
            raise AssertionError("timed-out moves did not fail the proof")
        assert sum(entry[0] == "mousemove" for entry in trace) == 16, trace
        assert not any(entry[0] == "click" for entry in trace), trace
        assert ("capture", "debug-proof_button.png") in trace, trace

        trace.clear()
        stall_moves = False
        root = (2120, 900)
        pointer = (1040, 230)
        _xdotool_click("proof_button", (800, 30, 1320, 840), "1")
        assert pointer == (1040, 230)
        assert ("mousemove", "--sync", "--", "1040", "230") in trace
        assert trace.count(("click", "1")) == 1, trace

        trace.clear()
        root = (1400, 900)
        pointer = (1399, 499)
        # The target is two pixels beyond the root. The first candidate
        # clamps to the current pointer and times out; the second moves.
        # The target move then succeeds at the X11
        # level yet lands at (1399, 499); it must not trigger a press.
        try:
            _xdotool_click("scroller", (671, 57, 1320, 840), "5")
        except RuntimeError as err:
            assert "target not reached" in str(err), str(err)
            assert "target=(1401, 499), pointer=(1399, 499)" in str(err), str(err)
        else:
            raise AssertionError("clamped target did not abort the click")
        assert trace[-3:] == [
            ("mousemove", "--sync", "--", "1401", "499"),
            ("getmouselocation", "--shell"), ("sleep", 0.1),
        ], trace
        assert not any(entry[0] == "click" for entry in trace), trace

    trace = first_run_trace
    # Verify the production path, not just the pure command planner: both
    # moves must be separate and followed by a settle before every press.
    presses = [index for index, entry in enumerate(trace) if entry[0] == "click"]
    assert len(presses) == 10, trace
    target_coordinates = []
    for index in presses:
        away, read_away, settle_away, target, read_target, settle_target = trace[index - 6:index]
        target_coordinates.append(target[3:])
        assert away[:3] == target[:3] == ("mousemove", "--sync", "--"), trace
        assert away != target, trace
        assert read_away == read_target == ("getmouselocation", "--shell"), trace
        for settle in (settle_away, settle_target):
            assert settle[0] == "sleep" and 0 < settle[1] <= 0.5, trace
    # Skip the first jiggle (the initial pointer); the negative fallback
    # must be passed as a coordinate. At the right edge the first move
    # gets clamped to the target, so use the second candidate.
    assert [entry for entry in trace[:presses[0]] if entry[0] == "mousemove"] == [
        ("mousemove", "--sync", "--", "-7", "257"),
        ("mousemove", "--sync", "--", "5", "257"),
    ], trace
    assert [entry for entry in trace[presses[2] + 1:presses[3]] if entry[0] == "mousemove"] == [
        ("mousemove", "--sync", "--", "1411", "499"),
        ("mousemove", "--sync", "--", "1387", "499"),
        ("mousemove", "--sync", "--", "1399", "499"),
    ], trace
    expected_targets = (
        [("5", "257"), ("909", "257"), ("909", "394")]
        + [("1399", "499")] * 6
        + [("909", "477")]
    )
    assert target_coordinates == expected_targets, trace
    refresh = ("getwindowgeometry", "--shell", "123")
    assert trace[presses[0] + 1:presses[1]].count(refresh) == 1, trace
    assert record["window_geometry"] == (669, 57, 1320, 840)
    assert record["fixture_observed"] == {"clicks": ["1"]}


def self_test() -> int:
    assert "Headed Proof #135 #143" in FIXTURE_HTML
    assert 'id="proof-button"' in FIXTURE_HTML
    assert 'id="scroller"' in FIXTURE_HTML
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        def write_png(path: Path, rect_y: int) -> None:
            width = height = 100
            raw = bytearray()
            for y in range(height):
                raw.append(0)
                for x in range(width):
                    inside = 10 <= x < 90 and rect_y <= y < rect_y + 30
                    raw.extend((0, 0, 0) if inside else (255, 255, 255))
            def chunk(kind: bytes, payload: bytes) -> bytes:
                crc = zlib.crc32(kind + payload) & 0xFFFFFFFF
                return (
                    len(payload).to_bytes(4, "big") + kind + payload
                    + crc.to_bytes(4, "big")
                )
            ihdr = (
                width.to_bytes(4, "big") + height.to_bytes(4, "big")
                + bytes([8, 2, 0, 0, 0])
            )
            path.write_bytes(
                PNG_SIGNATURE + chunk(b"IHDR", ihdr)
                + chunk(b"IDAT", zlib.compress(bytes(raw)))
                + chunk(b"IEND", b"")
            )

        screenshots = []
        shot_names = [
            "01-initial.png", "02-clicked.png", "03-typed.png",
            "04-scrolled.png", "05-submitted.png",
        ]
        for index, name in enumerate(shot_names):
            path = root / name
            # 04 content shifted down vs 03: scroll movement.
            write_png(path, 40 if name == "04-scrolled.png" else 10 + index)
            screenshots.append(
                {
                    "path": str(path),
                    "status": "captured",
                    "sha256": sha256_file(path),
                }
            )
        events = [
            {"event": name}
            for name in (
                "window_created",
                "gpu_initialized",
                "navigation_committed",
                "renderer_frame_received",
                "first_surface_presented",
                "close_requested",
            )
        ]
        events = [
            {
                "event": "proof_started",
                "os": "linux",
                "build_kind": "shipped",
                "sandbox_mode": "os_sandbox",
                "sandbox_isolation_reason": None,
            }
        ] + events
        events += [
            {"event": "renderer_exited", "success": True, "code": 0},
            {"event": "proof_finished", "bridge_done": True},
        ]
        events += [{"event": "human_input_forwarded", "kind": "click"}] * 3
        events += [{"event": "human_input_forwarded", "kind": "key"}] * 5
        events += [{"event": "human_input_forwarded", "kind": "scroll"}]
        observed_query = {"q": ["proof"], "clicks": ["2"]}
        result = validate_run(
            events,
            [{"path": "/submitted", "query": observed_query}],
            screenshots,
            0,
            interactive=True,
        )
        assert result["verdict"] == "pass", result
        assert result["fixture_observed"]["clicks"] == 2, result
        assert result["fixture_observed"]["scroll_moved_pixels"] >= 1000, result

        # Forwarded-but-ignored input: every forwarded count
        # is present, but the fixture never observed the
        # click increment or scroller movement (hidden
        # fields absent, then explicitly zero) -> fail.
        for ignored_query in (
            {"q": ["proof"]},
            {"q": ["proof"], "clicks": ["0"]},
        ):
            ignored = validate_run(
                events,
                [{"path": "/submitted", "query": ignored_query}],
                screenshots,
                0,
                interactive=True,
            )
            assert ignored["verdict"] == "fail", ignored
            assert ignored["checks"]["click_forwarded"] is True
            assert ignored["checks"]["scroll_forwarded"] is True
        # Wheel forwarded but page did not move: 04 identical
        # to 03 -> scroll check fails despite forwarded count.
        # Path name must stay 04 for lookup; copy bytes instead.
        still_path = root / "still" / "04-scrolled.png"
        still_path.parent.mkdir()
        still_path.write_bytes((root / "03-typed.png").read_bytes())
        still_shots = [
            {**shot, "path": str(still_path)}
            if Path(str(shot["path"])).name == "04-scrolled.png"
            else shot
            for shot in screenshots
        ]
        still = validate_run(
            events,
            [{"path": "/submitted", "query": observed_query}],
            still_shots, 0, interactive=True,
        )
        assert still["verdict"] == "fail", still
        assert still["checks"]["scroll_forwarded"] is True
        assert still["checks"]["scroll_observed_by_fixture"] is False

        dirty_events = [
            {**event, "success": False}
            if event.get("event") == "renderer_exited"
            else event
            for event in events
        ]
        dirty = validate_run(
            dirty_events,
            [{"path": "/submitted", "query": observed_query}],
            screenshots,
            0,
            interactive=True,
        )
        assert dirty["verdict"] == "fail", dirty
        assert dirty["checks"]["renderer_exited_clean"] is False

        # Duplicate/conflicting terminal events fail closed
        # in either order; first-event-only validation
        # would pass the clean-first variants.
        clean_exit = {"event": "renderer_exited", "success": True, "code": 0}
        dirty_exit = {"event": "renderer_exited", "success": False, "code": 1}
        done = {"event": "proof_finished", "bridge_done": True}
        not_done = {"event": "proof_finished", "bridge_done": False}
        for extra, check in (
            (clean_exit, "renderer_exited_clean"),
            (dirty_exit, "renderer_exited_clean"),
            (done, "proof_finished_bridge_done"),
            (not_done, "proof_finished_bridge_done"),
        ):
            dup = validate_run(
                events + [extra],
                [{"path": "/submitted", "query": observed_query}],
                screenshots,
                0,
                interactive=True,
            )
            assert dup["verdict"] == "fail", dup
            assert dup["checks"][check] is False, dup
        # Conflicting pair with the dirty event first must
        # not be rescued by the later clean one.
        conflict_first = [
            dirty_exit if event.get("event") == "renderer_exited" else event
            for event in events
        ] + [clean_exit]
        conflict = validate_run(
            conflict_first,
            [{"path": "/submitted", "query": observed_query}],
            screenshots,
            0,
            interactive=True,
        )
        assert conflict["verdict"] == "fail", conflict
        assert conflict["terminal_event_counts"]["renderer_exited"] == 2

        # ADR-0123 sandbox record: non-Linux passes only as
        # the isolated test-only build; shipped fail-closed,
        # claiming os_sandbox, or omitting the record fails.
        def with_started(os_name, mode, build_kind):  # type: ignore[no-untyped-def]
            return [
                {
                    "event": "proof_started",
                    "os": os_name,
                    "build_kind": build_kind,
                    "sandbox_mode": mode,
                    "sandbox_isolation_reason": "test",
                }
                if event.get("event") == "proof_started"
                else event
                for event in events
            ]

        exc = validate_run(
            with_started(
                "windows",
                ISOLATED_TEST_ONLY_SANDBOX_MODE,
                ISOLATED_TEST_ONLY_BUILD_KIND,
            ),
            [{"path": "/submitted", "query": observed_query}],
            screenshots,
            0,
            interactive=True,
        )
        assert exc["verdict"] == "pass", exc
        assert exc["sandbox"]["mode"] == (
            ISOLATED_TEST_ONLY_SANDBOX_MODE
        ), exc
        assert exc["sandbox"]["sandbox_evidence_claimed"] is False
        for os_name, mode, build_kind in (
            ("windows", "os_sandbox", ISOLATED_TEST_ONLY_BUILD_KIND),
            (
                "windows",
                "shipped_fail_closed_no_os_sandbox",
                "shipped",
            ),
            (
                "windows",
                ISOLATED_TEST_ONLY_SANDBOX_MODE,
                "shipped",
            ),
            ("linux", ISOLATED_TEST_ONLY_SANDBOX_MODE, "shipped"),
            ("windows", None, None),
        ):
            bad_sandbox = validate_run(
                with_started(os_name, mode, build_kind),
                [{"path": "/submitted", "query": observed_query}],
                screenshots,
                0,
                interactive=True,
            )
            assert bad_sandbox["verdict"] == "fail", bad_sandbox
            assert (
                bad_sandbox["checks"]["sandbox_mode_recorded"] is False
            ), bad_sandbox

        failed_events = events + [{"event": "gpu_failed", "error": "no adapter"}]
        failed = validate_run(
            failed_events,
            [{"path": "/submitted", "query": observed_query}],
            screenshots,
            0,
            interactive=True,
        )
        assert failed["verdict"] == "fail", failed

    # Git-less artifact mode: no git binary on the proof PC
    # must not crash the environment probe, and the artifact
    # manifest beside the exe pair is the source identity,
    # trusted only when both hashes match the actual bytes.
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        suffix = ".exe" if platform.system() == "Windows" else ""
        shell_bin = root / f"browser_shell{suffix}"
        renderer_bin = root / f"tab_renderer{suffix}"
        shell_bin.write_bytes(b"shell-bytes")
        renderer_bin.write_bytes(b"renderer-bytes")
        manifest = {
            "git_sha": "a" * 40,
            "ref": "refs/heads/main",
            "profile": "debug",
            "workflow_run_id": "12345",
            "repository": "ther12k/ai-browser",
            "build_kind": ISOLATED_TEST_ONLY_BUILD_KIND,
            "shipped": False,
            "cargo_features": [ISOLATED_TEST_ONLY_FEATURE],
            "files": [
                {"name": shell_bin.name, "sha256": sha256_file(shell_bin)},
                {
                    "name": renderer_bin.name,
                    "sha256": sha256_file(renderer_bin),
                },
            ],
        }
        (root / "manifest.json").write_text(
            json.dumps(manifest), encoding="utf-8"
        )
        real_run = subprocess.run

        def no_git(*_args: object, **_kwargs: object) -> object:
            raise FileNotFoundError("git")

        # Real archive bytes: the downloaded workflow
        # artifact zip containing the pair + manifest. Its
        # sha256 is the trusted digest; a placeholder digest
        # with no archive bytes must never confirm.
        archive_path = root / "windows-headed-proof-exe.zip"
        with zipfile.ZipFile(archive_path, "w") as archive:
            archive.write(shell_bin, shell_bin.name)
            archive.write(renderer_bin, renderer_bin.name)
            archive.write(root / "manifest.json", "manifest.json")
        archive_digest = "sha256:" + sha256_file(archive_path)
        subprocess.run = no_git  # type: ignore[assignment]
        try:
            trusted = {
                "run_id": "12345",
                "artifact_digest": archive_digest,
            }
            probe = environment_probe(
                shell_bin, "auto", "a" * 40, trusted, archive_path
            )
            pending = environment_probe(
                shell_bin, "auto", "a" * 40, trusted
            )
            wrong_digest = environment_probe(
                shell_bin,
                "auto",
                "a" * 40,
                {"run_id": "12345", "artifact_digest": "sha256:" + "d" * 64},
                archive_path,
            )
            unprovenanced = environment_probe(
                shell_bin, "auto", "a" * 40
            )
            wrong_run = environment_probe(
                shell_bin,
                "auto",
                "a" * 40,
                {"run_id": "99999", "artifact_digest": "sha256:" + "d" * 64},
            )
            bad_digest = environment_probe(
                shell_bin,
                "auto",
                "a" * 40,
                {"run_id": "12345", "artifact_digest": "sha256:nope"},
            )
            no_expected = environment_probe(shell_bin, "auto")
            wrong_expected = environment_probe(shell_bin, "auto", "b" * 40)
        finally:
            subprocess.run = real_run  # type: ignore[assignment]
        assert probe["git_status"] == "unavailable", probe
        assert probe["git_sha"] is None, probe
        artifact = probe["artifact_manifest"]
        assert isinstance(artifact, dict), probe
        assert artifact["git_sha"] == "a" * 40, artifact
        assert artifact["bytes_match"] is True, artifact
        # Bytes agreement alone is not provenance: a local
        # manifest (even rewritten around repackaged old
        # exes with recalculated checksums) is only
        # self-consistent. Confirmed requires the actual
        # downloaded archive hashed against the trusted
        # digest with the executed pair read back from it.
        assert probe["source_identity"] == "confirmed_artifact", probe
        verification = probe["trusted_provenance"]["archive_verification"]
        assert verification["verified"] is True, verification
        assert verification["digest_match"] is True, verification
        assert verification["pair_match"] is True, verification
        # Correct metadata without the archive bytes is
        # pending provenance verification, never confirmed
        # and never merely pending visual review.
        assert (
            pending["source_identity"] == "pending_provenance_verification"
        ), pending
        assert (
            final_verdict(
                "pass_pending_visual_review",
                "pending_provenance_verification",
            )
            == "incomplete_pending_provenance_verification"
        )
        # Supplied archive whose bytes do not hash to the
        # trusted digest fails closed.
        assert (
            wrong_digest["source_identity"]
            == "mismatch_trusted_provenance"
        ), wrong_digest
        assert (
            unprovenanced["source_identity"]
            == "self_consistent_artifact_unprovenanced"
        ), unprovenanced
        assert (
            final_verdict(
                "pass_pending_visual_review",
                "self_consistent_artifact_unprovenanced",
            )
            == "incomplete_identity_unconfirmed"
        )
        assert (
            wrong_run["source_identity"] == "mismatch_trusted_provenance"
        ), wrong_run
        assert (
            bad_digest["source_identity"] == "mismatch_trusted_provenance"
        ), bad_digest
        assert (
            no_expected["source_identity"] == "unverified_no_expected_sha"
        ), no_expected
        assert (
            wrong_expected["source_identity"] == "mismatch_expected_sha"
        ), wrong_expected

        # Operator mix-up: correct GitHub metadata and the
        # genuine archive, but the executed pair came from
        # another local package with its manifest rewritten
        # to agree. The pair is not inside the trusted
        # archive, so this must fail closed, not confirm.
        other = root / "other-package"
        other.mkdir()
        other_shell = other / shell_bin.name
        other_renderer = other / renderer_bin.name
        other_shell.write_bytes(b"other-shell-bytes")
        other_renderer.write_bytes(b"other-renderer-bytes")
        other_manifest = {
            **manifest,
            "files": [
                {"name": shell_bin.name, "sha256": sha256_file(other_shell)},
                {
                    "name": renderer_bin.name,
                    "sha256": sha256_file(other_renderer),
                },
            ],
        }
        (other / "manifest.json").write_text(
            json.dumps(other_manifest), encoding="utf-8"
        )
        mixup = environment_probe(
            other_shell, "auto", "a" * 40, trusted, archive_path
        )
        assert (
            mixup["source_identity"] == "mismatch_trusted_provenance"
        ), mixup
        mixup_verification = mixup["trusted_provenance"][
            "archive_verification"
        ]
        assert (
            mixup_verification["reason"] == "executed_pair_not_in_archive"
        ), mixup_verification

        # TOCTOU staging: pair staged+verified before launch;
        # swapping operator paths between attempts cannot
        # change staged bytes, and tampering the staged copy
        # is detected by the per-attempt identity record.
        staged = stage_pair(shell_bin, renderer_bin, root / "staged-pair")
        pre1 = staged_identity_record(staged, 1, "before_launch")
        assert pre1["matches_stage"] is True, pre1
        original_shell = shell_bin.read_bytes()
        shell_bin.write_bytes(b"rebuilt-between-attempts")
        pre2 = staged_identity_record(staged, 2, "before_launch")
        assert pre2["matches_stage"] is True, pre2
        assert pre2["shell_sha256"] == pre1["shell_sha256"]
        shell_bin.write_bytes(original_shell)
        staged_shell = Path(str(staged["shell_bin"]))
        staged_shell.chmod(0o755)
        staged_shell.write_bytes(b"tampered-staged")
        tampered_stage = staged_identity_record(staged, 2, "before_launch")
        assert tampered_stage["matches_stage"] is False, tampered_stage
        # P3: no manifest staged, then one appears in the
        # stage dir (absent -> present) must mismatch, with
        # presence + digest recorded; removing it matches
        # again only if staging recorded no manifest error.
        no_manifest_stage = stage_pair(
            shell_bin, renderer_bin, root / "staged-no-manifest"
        )
        # root/manifest.json exists in this fixture, so build
        # the absent record explicitly from the staged shape.
        no_manifest_stage["manifest_copied"] = False
        no_manifest_stage["manifest_sha256"] = None
        no_manifest_stage["manifest_error"] = None
        staged_manifest_path = (
            Path(str(no_manifest_stage["stage_dir"])) / "manifest.json"
        )
        if staged_manifest_path.exists():
            staged_manifest_path.chmod(0o644)
            staged_manifest_path.unlink()
        absent_record = staged_identity_record(
            no_manifest_stage, 1, "before_launch"
        )
        assert absent_record["manifest_present"] is False, absent_record
        assert absent_record["matches_stage"] is True, absent_record
        staged_manifest_path.write_text("{}", encoding="utf-8")
        present_record = staged_identity_record(
            no_manifest_stage, 1, "before_launch"
        )
        assert present_record["manifest_present"] is True, present_record
        assert present_record["manifest_sha256"] is not None
        assert present_record["manifest_matches_stage"] is False
        assert present_record["matches_stage"] is False, present_record
        # Archive swap between hashing and reading: verifier
        # hashes and reads one stable open handle, so
        # replacing the path mid-verification cannot change
        # the bytes the digest describes.
        real_zipfile = zipfile.ZipFile
        swapped = root / "swapped.zip"
        with real_zipfile(swapped, "w") as archive:
            archive.writestr(shell_bin.name, b"swapped-shell")
            archive.writestr(renderer_bin.name, b"swapped-renderer")
            archive.writestr("manifest.json", "{}")

        def swapping_zipfile(file, *a, **kw):  # type: ignore[no-untyped-def]
            os.replace(swapped, archive_path)
            return real_zipfile(file, *a, **kw)

        zipfile.ZipFile = swapping_zipfile  # type: ignore[assignment]
        try:
            stable = trusted_artifact_verification(
                archive_path,
                archive_digest,
                shell_bin.name,
                renderer_bin.name,
                sha256_file(shell_bin),
                sha256_file(renderer_bin),
                "a" * 40,
                "12345",
            )
        finally:
            zipfile.ZipFile = real_zipfile  # type: ignore[assignment]
        assert stable["verified"] is True, stable
        assert stable["single_open_handle"] is True, stable

        manifest["files"][0]["sha256"] = "0" * 64
        (root / "manifest.json").write_text(
            json.dumps(manifest), encoding="utf-8"
        )
        tampered = artifact_identity(
            shell_bin,
            renderer_bin,
            sha256_file(shell_bin),
            sha256_file(renderer_bin),
        )
        assert tampered is not None and tampered["bytes_match"] is False

        # Malformed metadata is an evidence result, never an
        # exception that loses the final manifest: unhashable
        # name, non-string hash, non-list files, non-dict root,
        # and a bytes-matching pair with no git_sha at all.
        for bad in (
            {"git_sha": "a" * 40, "files": [{"name": ["x"], "sha256": "y"}]},
            {"git_sha": "a" * 40, "files": [{"name": shell_bin.name, "sha256": 7}]},
            {"git_sha": "a" * 40, "files": "nope"},
            ["not", "a", "dict"],
            {
                "files": [
                    {"name": shell_bin.name, "sha256": sha256_file(shell_bin)},
                    {
                        "name": renderer_bin.name,
                        "sha256": sha256_file(renderer_bin),
                    },
                ]
            },
        ):
            (root / "manifest.json").write_text(
                json.dumps(bad), encoding="utf-8"
            )
            result = artifact_identity(
                shell_bin,
                renderer_bin,
                sha256_file(shell_bin),
                sha256_file(renderer_bin),
            )
            assert result is not None, bad
            assert (
                source_identity(None, "unavailable", result, "a" * 40)
                == "mismatch_expected_sha"
            ), (bad, result)
        # Matching checkout must not override discordant
        # artifact evidence: stale pair from an older commit,
        # and a bytes-mismatched pair, both stay mismatch
        # even when checkout HEAD equals the expected SHA.
        older = {
            "valid": True,
            "git_sha": "c" * 40,
            "git_sha_valid": True,
            "bytes_match": True,
        }
        assert (
            source_identity("a" * 40, "ok", older, "a" * 40)
            == "mismatch_expected_sha"
        )
        stale_bytes = {**older, "git_sha": "a" * 40, "bytes_match": False}
        assert (
            source_identity("a" * 40, "ok", stale_bytes, "a" * 40)
            == "mismatch_expected_sha"
        )
        # Stale-pair path: matching checkout, no manifest
        # beside the pair. HEAD proves the source tree, not
        # that stale target/debug binaries were built from
        # it, so this is source-only preparation and a real
        # pass stays incomplete, never confirmed.
        assert (
            source_identity("a" * 40, "ok", None, "a" * 40)
            == "source_only_checkout"
        )
        assert (
            final_verdict("pass_pending_visual_review", "source_only_checkout")
            == "incomplete_identity_unconfirmed"
        )
        (root / "manifest.json").write_text("{not json", encoding="utf-8")
        broken = artifact_identity(
            shell_bin,
            renderer_bin,
            sha256_file(shell_bin),
            sha256_file(renderer_bin),
        )
        assert broken is not None and broken["valid"] is False, broken

    one_pass = [{"verdict": "pass"}]
    two_pass = [{"verdict": "pass"}, {"verdict": "pass"}]
    assert aggregate_verdict(one_pass, 1, "real", True) == "incomplete_single_run"
    assert (
        aggregate_verdict(two_pass, 2, "real", True)
        == "pass_pending_visual_review"
    )
    assert (
        aggregate_verdict(two_pass, 2, "virtual", True)
        == "virtual_pass_not_real_proof"
    )
    assert (
        aggregate_verdict(two_pass, 2, "real", False)
        == "incomplete_non_interactive"
    )
    # Final verdict seam: functional real pass without
    # provenance is incomplete, never pass/exit-0; mismatch
    # fails; confirmed identity passes; virtual preparation
    # label is preserved without provenance.
    assert (
        final_verdict(
            "pass_pending_visual_review", "unverified_no_expected_sha"
        )
        == "incomplete_identity_unconfirmed"
    )
    assert (
        final_verdict("pass_pending_visual_review", "mismatch_expected_sha")
        == "fail_identity_unconfirmed"
    )
    assert (
        final_verdict("pass_pending_visual_review", "confirmed_artifact")
        == "pass_pending_visual_review"
    )
    assert (
        final_verdict("pass_pending_visual_review", "source_only_checkout")
        == "incomplete_identity_unconfirmed"
    )
    assert (
        final_verdict(
            "virtual_pass_not_real_proof", "unverified_no_expected_sha"
        )
        == "virtual_pass_not_real_proof"
    )
    # Supplied-but-mismatched identity fails even virtual.
    assert (
        final_verdict(
            "virtual_pass_not_real_proof", "mismatch_expected_sha"
        )
        == "fail_identity_unconfirmed"
    )
    assert (
        final_verdict(
            "virtual_pass_not_real_proof", "mismatch_trusted_provenance"
        )
        == "fail_identity_unconfirmed"
    )
    assert final_verdict("fail", "unverified_no_expected_sha") == "fail"
    # ADR-0123 isolation gate: non-Linux real/virtual pass
    # claims need attested disposable isolation + test-only
    # artifact; Windows Sandbox needs every OS signal, an
    # account name alone never attests (Dot R2 P2).
    iso_args = argparse.Namespace(
        isolation_kind="windows-sandbox",
        isolation_boundary="disposable sandbox; read-only proof bundle; dedicated evidence outbox only",
        isolation_no_user_files=True,
        isolation_no_credentials=True,
        isolation_synthetic_loopback_only=True,
    )
    full_signals = {name: True for name in WINDOWS_SANDBOX_SIGNALS}
    # Host challenge v2 bound to a real bundle dir hash.
    import tempfile as _tf
    _bundle = Path(_tf.mkdtemp(prefix="headed-proof-bundle-"))
    (_bundle / "proof.txt").write_text("bundle")
    _now = datetime.now(timezone.utc)
    from datetime import timedelta as _td
    launcher_record = {
        "record_version": 2,
        "kind": "windows-sandbox",
        "launch_id": "c" * 32,
        "issued_at": _now.isoformat(),
        "expires_at": (_now + _td(hours=6)).isoformat(),
        "dry_run": False,
        "config_sha256": "a" * 64,
        "bundle_sha256": bundle_sha256(_bundle),
        "challenge_nonce": "b" * 64,
        "profile": {
            "networking": "Disable",
            "clipboard_redirection": "Disable",
            "mapped_folders": [
                {"sandbox_folder": r"C:\proof-bundle",
                 "read_only": True},
                {"sandbox_folder": r"C:\proof-outbox",
                 "read_only": False},
            ],
        },
    }
    iso_args.isolation_bundle_dir = _bundle
    iso = isolation_attestation(
        iso_args, system_name="Windows", sandbox_signals=full_signals,
        launcher_record=launcher_record,
        launcher_record_readonly=True,
    )
    assert iso["attested"] is True, iso
    assert iso["status"] == "attested_pending_host_completion", iso
    assert iso["guest_detected"] is True, iso
    # Guest never verifies boundary/host launch (Dot R4 P2):
    # prepared challenge-shaped records cannot qualify as
    # verified evidence; host completion decides later.
    assert iso["access_boundary_verified"] is False, iso
    assert iso["access_boundary_challenge_verified"] is True, iso
    assert iso["host_completion_verified"] is False, iso
    assert iso["launcher"]["verified"] is False, iso
    assert iso["independent_isolation_proof"] is False, iso
    # Dry-run, stale, bundle-mismatch, and v1 prepared
    # records do not even reach challenge attestation.
    for bad in (
        {**launcher_record, "dry_run": True},
        {**launcher_record,
         "expires_at": (_now - _td(minutes=1)).isoformat()},
        {**launcher_record, "bundle_sha256": "d" * 64},
        {**launcher_record, "record_version": 1},
    ):
        bad_iso = isolation_attestation(
            iso_args, system_name="Windows",
            sandbox_signals=full_signals,
            launcher_record=bad, launcher_record_readonly=True,
        )
        assert bad_iso["attested"] is False, bad_iso
    # Declared-only + full guest signals: guest type is not
    # an access boundary (Dot R3 P2), never attests/launches.
    declared_only = isolation_attestation(
        iso_args, system_name="Windows", sandbox_signals=full_signals
    )
    assert declared_only["attested"] is False, declared_only
    assert declared_only["guest_detected"] is True, declared_only
    assert declared_only["access_boundary_verified"] is False
    assert declared_only["access_boundary_challenge_verified"] is False
    assert declared_only["independent_isolation_proof"] is False
    assert (
        declared_only["status"]
        == "guest_detected_access_boundary_unverified"
    ), declared_only
    # Writable record dir: guest could mint it, rejected.
    writable = isolation_attestation(
        iso_args, system_name="Windows", sandbox_signals=full_signals,
        launcher_record=launcher_record,
        launcher_record_readonly=False,
    )
    assert writable["attested"] is False, writable
    # Unsafe profile (networking enabled) rejected.
    unsafe = {
        **launcher_record,
        "profile": {**launcher_record["profile"],
                    "networking": "Enable"},
    }
    unsafe_iso = isolation_attestation(
        iso_args, system_name="Windows", sandbox_signals=full_signals,
        launcher_record=unsafe, launcher_record_readonly=True,
    )
    assert unsafe_iso["attested"] is False, unsafe_iso
    # Account-name-only host spoof: every other signal absent.
    name_only = {name: False for name in WINDOWS_SANDBOX_SIGNALS}
    name_only["token_username_wdag"] = True
    host_iso = isolation_attestation(
        iso_args, system_name="Windows", sandbox_signals=name_only
    )
    assert host_iso["attested"] is False, host_iso
    assert (
        host_iso["status"]
        == "unverified_windows_sandbox_environment"
    ), host_iso
    # Each single missing signal fails closed.
    for missing in WINDOWS_SANDBOX_SIGNALS:
        partial = {**full_signals, missing: False}
        partial_iso = isolation_attestation(
            iso_args, system_name="Windows", sandbox_signals=partial
        )
        assert partial_iso["attested"] is False, (missing, partial_iso)
    vm_args = argparse.Namespace(
        **{**vars(iso_args), "isolation_kind": "disposable-vm"}
    )
    vm_declared = isolation_attestation(
        vm_args, system_name="Windows", sandbox_signals=name_only
    )
    assert vm_declared["attested"] is False, vm_declared
    vm_record = {**launcher_record, "kind": "disposable-vm"}
    vm_iso = isolation_attestation(
        vm_args, system_name="Windows", sandbox_signals=name_only,
        launcher_record=vm_record, launcher_record_readonly=True,
    )
    assert vm_iso["attested"] is True, vm_iso
    assert vm_iso["status"] == "attested_operator_launcher_record"
    assert vm_iso["verification_level"] == "operator_launcher_record"
    assert vm_iso["independent_isolation_proof"] is False, vm_iso
    linux_iso = isolation_attestation(
        argparse.Namespace(), system_name="Linux"
    )
    assert linux_iso["required"] is False, linux_iso
    test_env = {
        "isolation": iso,
        "artifact_manifest": {
            "build_kind": ISOLATED_TEST_ONLY_BUILD_KIND,
            "shipped": False,
            "cargo_features": [ISOLATED_TEST_ONLY_FEATURE],
        },
    }
    assert isolation_gate(test_env) == "attested"
    shipped_env = {
        "isolation": iso,
        "artifact_manifest": {
            "build_kind": "shipped",
            "shipped": True,
            "cargo_features": [],
        },
    }
    assert isolation_gate(shipped_env).startswith("mismatch_")
    assert (
        final_verdict(
            "pass_pending_visual_review", "confirmed_artifact", "missing"
        )
        == "incomplete_isolation_unattested"
    )
    assert (
        final_verdict(
            "pass_pending_visual_review",
            "confirmed_artifact",
            "mismatch_test_only_artifact",
        )
        == "fail_isolation_unattested"
    )
    assert (
        final_verdict(
            "virtual_pass_not_real_proof",
            "unverified_no_expected_sha",
            "missing",
        )
        == "incomplete_isolation_unattested"
    )

    # Entry-point wiring, synthetic only (no real display
    # claim): parse_args validation plus main() driving a
    # fake shell through run_once into a stored manifest.
    # A wiring regression (argument dropped, run not
    # launched, manifest not written) fails here in CI
    # instead of on the proof PC.
    import contextlib
    import io
    from unittest.mock import Mock, patch

    parsed = parse_args(["--display-kind", "virtual"])
    assert parsed.runs == 2 and parsed.display_kind == "virtual"
    for bad_argv in (
        [],
        ["--display-kind", "hologram"],
        ["--display-kind", "virtual", "--runs", "0"],
        ["--display-kind", "virtual", "--expected-git-sha", "xyz"],
        [
            "--display-kind",
            "real",
            "--isolation-kind",
            "windows-sandbox",
        ],
    ):
        with contextlib.redirect_stderr(io.StringIO()):
            try:
                parse_args(bad_argv)
            except SystemExit:
                pass
            else:
                raise AssertionError(f"parse_args accepted {bad_argv}")
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        suffix = ".exe" if platform.system() == "Windows" else ""
        fake_shell = root / f"browser_shell{suffix}"
        fake_renderer = root / f"tab_renderer{suffix}"
        fake_shell.write_text(
            "#!/usr/bin/env python3\n"
            "import json, sys\n"
            "log = sys.argv[sys.argv.index('--evidence-log') + 1]\n"
            "events = ['window_created',"
            " 'gpu_initialized', 'navigation_committed',"
            " 'renderer_frame_received', 'first_surface_presented',"
            " 'close_requested']\n"
            "with open(log, 'w', encoding='utf-8') as handle:\n"
            "    handle.write(json.dumps({'event': 'proof_started',"
            " 'os': 'linux', 'build_kind': 'shipped',"
            " 'sandbox_mode': 'os_sandbox',"
            " 'sandbox_isolation_reason': None}) + '\\n')\n"
            "    for name in events:\n"
            "        handle.write(json.dumps({'event': name}) + '\\n')\n"
            "    handle.write(json.dumps({'event': 'renderer_exited',"
            " 'success': True, 'code': 0}) + '\\n')\n"
            "    handle.write(json.dumps({'event': 'proof_finished',"
            " 'bridge_done': True}) + '\\n')\n",
            encoding="utf-8",
        )
        fake_shell.chmod(0o755)
        fake_renderer.write_bytes(b"fake-renderer")
        out_dir = root / "evidence"
        writer = Mock(wraps=write_json)
        with (
            patch.dict(globals(), {"write_json": writer}),
            contextlib.redirect_stdout(io.StringIO()),
        ):
            rc = main(
                [
                    "--shell-bin",
                    str(fake_shell),
                    "--out-dir",
                    str(out_dir),
                    "--runs",
                    "1",
                    "--display-kind",
                    "virtual",
                    "--screenshot-tool",
                    "none",
                    "--non-interactive",
                ]
            )
        # Non-interactive synthetic wiring is preparation
        # evidence only: incomplete verdict, exit 1, but the
        # argument -> run -> manifest chain must be intact.
        assert rc == 1, rc
        manifest = json.loads(
            (out_dir / "manifest.json").read_text(encoding="utf-8")
        )
        assert manifest["display_kind_operator_declared"] == "virtual"
        assert manifest["runs_requested"] == 1
        assert manifest["interactive"] is False
        assert manifest["verdict"] == "incomplete_non_interactive", manifest
        assert len(manifest["runs"]) == 1, manifest
        run = manifest["runs"][0]
        assert str(run["fixture_url"]).startswith("http://127.0.0.1"), run
        assert run["exit_code"] == 0, run
        assert run["shell_log_sha256_error"] is None, run
        assert all(
            record["matches_stage"] is True
            for record in run["staged_identity"]
        ), run
        result_path = out_dir / "run-1" / "result.json"
        result_writes = [call for call in writer.call_args_list if call.args[0] == result_path]
        assert len(result_writes) == 1, result_writes
        stored = json.loads(result_path.read_text(encoding="utf-8"))
        assert stored == run, stored
        environment = manifest["environment"]
        assert environment["shell_sha256_error"] is None, environment
        assert environment["source_identity"] == (
            "unverified_no_expected_sha"
        ), environment
        if platform.system() == "Linux":
            assert environment["isolation"]["required"] is False

        # Drive the full batch orchestration, with only the display attempt
        # stubbed. Even two functional passes cannot override staged drift;
        # rebuilding the original pair must not invalidate the pinned runs.
        originals = {path: path.read_bytes() for path in (fake_shell, fake_renderer)}
        shell_hash = sha256_file(fake_shell)
        renderer_hash = sha256_file(fake_renderer)
        input_error = "xdotool click on proof_button not forwarded\n" + ("x" * 2048)
        for change in (
            "input-failure", "source-rebuild", "staged-shell", "missing-staged-renderer"
        ):
            batch_dir = root / change
            stage_dir = batch_dir / "staged-pair"
            launches = []

            def fake_attempt(args: argparse.Namespace, run_dir: Path) -> dict:
                assert args.shell_bin == stage_dir / fake_shell.name
                assert sha256_file(args.shell_bin) == shell_hash
                staged_renderer = args.shell_bin.with_name(fake_renderer.name)
                assert sha256_file(staged_renderer) == renderer_hash
                launches.append(run_dir.name)
                run_dir.mkdir()
                if run_dir.name == "run-1":
                    if change == "source-rebuild":
                        for source in originals:
                            source.write_bytes(b"rebuilt in operator directory")
                    elif change == "staged-shell":
                        args.shell_bin.chmod(0o755)
                        args.shell_bin.write_bytes(b"changed staged shell")
                    elif change == "missing-staged-renderer":
                        staged_renderer.chmod(0o755)
                        staged_renderer.unlink()
                    else:
                        raise RuntimeError(input_error)
                return {"verdict": "pass"}

            argv = [
                "--shell-bin", str(fake_shell),
                "--out-dir", str(batch_dir),
                "--display-kind", "virtual",
                "--screenshot-tool", "none",
            ]
            if change == "missing-staged-renderer":
                argv.append("--non-interactive")
            with (
                patch.dict(globals(), {"run_once": fake_attempt}),
                contextlib.redirect_stdout(io.StringIO()) as run_stdout,
            ):
                batch_rc = main(argv)
            batch = json.loads((batch_dir / "manifest.json").read_text(encoding="utf-8"))
            assert batch["runs_requested"] == len(batch["runs"]) == 2, batch
            assert batch["environment"]["shell_sha256"] == shell_hash, batch
            assert batch["environment"]["renderer_sha256"] == renderer_hash, batch
            for index, result in enumerate(batch["runs"], 1):
                stored = batch_dir / f"run-{index}" / "result.json"
                assert json.loads(stored.read_text(encoding="utf-8")) == result
            first, second = batch["runs"]
            failure_lines = [
                line for line in run_stdout.getvalue().splitlines() if " failed: " in line
            ]
            before, after = first["staged_identity"]
            assert before["phase"] == "before_launch" and before["matches_stage"] is True
            assert after["phase"] == "after_run"
            if change == "input-failure":
                assert batch_rc == 1 and batch["verdict"] == "fail", batch
                assert first["verdict"] == "fail" and second["verdict"] == "pass"
                assert launches == ["run-1", "run-2"]
                assert after["matches_stage"] is True, after
                assert first["error"] == f"RuntimeError: {input_error}"
                assert len(failure_lines) == 1, failure_lines
                line = failure_lines[0]
                prefix = "Run 1 failed: "
                assert line.startswith(prefix), line
                assert json.loads(line[len(prefix):]) == first["error"][:1024] + "..."
            elif change == "source-rebuild":
                assert batch_rc == 0 and batch["verdict"] == "virtual_pass_not_real_proof"
                assert not failure_lines, failure_lines
                assert launches == ["run-1", "run-2"]
                assert first["verdict"] == second["verdict"] == "pass"
                for record in first["staged_identity"] + second["staged_identity"]:
                    assert record["matches_stage"] is True, record
                    assert record["shell_sha256"] == shell_hash, record
                    assert record["renderer_sha256"] == renderer_hash, record
                for source, original in originals.items():
                    source.write_bytes(original)
            else:
                assert batch_rc == 1 and batch["verdict"] == "fail", batch
                assert launches == ["run-1"]
                assert first["verdict"] == second["verdict"] == "fail"
                assert first["error"] == "staged pair changed during run"
                assert failure_lines == [
                    'Run 1 failed: "staged pair changed during run"',
                    'Run 2 failed: "staged pair changed before launch; not launched"',
                ], failure_lines
                assert after["matches_stage"] is False, after
                if change == "staged-shell":
                    assert after["shell_matches_stage"] is False, after
                    assert after["shell_sha256"] not in (None, shell_hash), after
                else:
                    assert after["renderer_matches_stage"] is False, after
                    assert after["renderer_sha256"] is None, after
                    assert "missing" in after["renderer_sha256_error"], after
                blocked, = second["staged_identity"]
                assert blocked["phase"] == "before_launch", blocked
                assert blocked["matches_stage"] is False, blocked

        # I/O error shapes are stored fails, never tracebacks
        # and never a match: missing staged source, staged
        # file deleted before launch, and a locked/unreadable
        # file mid-hash (simulated OSError from the hasher).
        missing_stage = stage_pair(
            fake_shell, root / f"absent_renderer{suffix}", root / "stage-a"
        )
        assert missing_stage["errors"], missing_stage
        assert missing_stage["renderer_sha256"] is None
        assert "renderer" in str(missing_stage["errors"][0])
        missing_record = staged_identity_record(missing_stage, 1, "before")
        assert missing_record["matches_stage"] is False, missing_record
        assert missing_record["renderer_matches_stage"] is False

        ok_stage = stage_pair(fake_shell, fake_renderer, root / "stage-b")
        assert ok_stage["errors"] == [], ok_stage
        Path(str(ok_stage["renderer_bin"])).unlink()
        deleted_record = staged_identity_record(ok_stage, 1, "before")
        assert deleted_record["matches_stage"] is False, deleted_record
        assert "missing" in str(deleted_record["renderer_sha256_error"])

        real_sha256_file = sha256_file

        def locked_sha256_file(path: Path) -> str:
            if path.name == fake_shell.name:
                raise PermissionError("locked by another process")
            return real_sha256_file(path)

        globals()["sha256_file"] = locked_sha256_file
        try:
            locked_record = staged_identity_record(
                stage_pair(fake_shell, fake_renderer, root / "stage-c"),
                1,
                "before",
            )
            locked_probe = environment_probe(
                fake_shell, "none", "a" * 40
            )
            locked_out = root / "evidence-locked"
            with contextlib.redirect_stdout(io.StringIO()):
                locked_rc = main(
                    [
                        "--shell-bin",
                        str(fake_shell),
                        "--out-dir",
                        str(locked_out),
                        "--runs",
                        "1",
                        "--display-kind",
                        "virtual",
                        "--screenshot-tool",
                        "none",
                        "--non-interactive",
                    ]
                )
        finally:
            globals()["sha256_file"] = real_sha256_file
        assert locked_record["matches_stage"] is False, locked_record
        assert "PermissionError" in str(
            locked_record["shell_sha256_error"]
        ), locked_record
        assert locked_probe["shell_sha256"] is None, locked_probe
        assert "PermissionError" in str(
            locked_probe["shell_sha256_error"]
        ), locked_probe
        assert locked_probe["source_identity"] == (
            "mismatch_expected_sha"
        ), locked_probe
        assert locked_rc == 1, locked_rc
        locked_manifest = json.loads(
            (locked_out / "manifest.json").read_text(encoding="utf-8")
        )
        assert locked_manifest["verdict"] == "fail", locked_manifest
        assert locked_manifest["runs"] == [], locked_manifest
        assert "staged pair I/O error" in locked_manifest["error"]
    # xdotool mapping: window at origin, full shell size ->
    # viewport is left 960px stretched over 920 renderer px.
    assert xdotool_screen_point((0, 0), (0, 0, 1320, 840)) == (0, 0)
    assert xdotool_screen_point((920, 760), (0, 0, 1320, 840)) == (960, 840)
    assert xdotool_screen_point((460, 380), (10, 20, 1320, 840)) == (490, 440)
    for window in ((41, 57, 1320, 840), (17, 29, 660, 420), (-20, 5, 110, 70)):
        bounds = xdotool_viewport_bounds(window)
        left, top, right, bottom = bounds
        for point in (
            *(xdotool_screen_point(target, window) for target in XDOTOOL_TARGETS.values()),
            (left, top), (right - 1, bottom - 1), (right - 2, top),
        ):
            candidates = list(xdotool_jiggle_candidates(point, bounds))
            assert 2 <= len(candidates) == len(set(candidates)) <= 4
            assert point not in candidates
            assert all(left <= x < right and top <= y < bottom for x, y in candidates)
    self_test_xdotool_checkpoints()
    with contextlib.redirect_stdout(io.StringIO()) as run_stdout:
        print_run_failure(1, {"verdict": "fail", "checks": {"click_forwarded": False}})
    assert run_stdout.getvalue() == 'Run 1 failed: "click_forwarded"\n'
    print("headed_proof self-test: pass")
    return 0


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--shell-bin", type=Path, default=default_shell_bin())
    parser.add_argument("--out-dir", type=Path)
    parser.add_argument("--runs", type=int, default=2)
    parser.add_argument("--display-kind", choices=("real", "virtual"))
    parser.add_argument(
        "--screenshot-tool",
        choices=("auto", "none", "grim", "scrot", "import", "gnome-screenshot", "powershell"),
        default="auto",
    )
    parser.add_argument(
        "--expected-git-sha",
        help=(
            "independently obtained commit SHA the exe pair must "
            "come from (e.g. merged main read from GitHub, never "
            "copied from the artifact); a mismatch fails the run"
        ),
    )
    parser.add_argument(
        "--trusted-run-id",
        help=(
            "GitHub Actions run id read independently from "
            "GitHub metadata for the downloaded artifact; "
            "required with --trusted-artifact-digest for "
            "confirmed identity"
        ),
    )
    parser.add_argument(
        "--trusted-artifact-digest",
        help=(
            "GitHub artifact digest (sha256:...) read "
            "independently from GitHub metadata; the "
            "downloaded archive is hashed against it, "
            "required with --trusted-run-id and "
            "--trusted-artifact-archive for confirmed identity"
        ),
    )
    parser.add_argument(
        "--trusted-artifact-archive",
        type=Path,
        help=(
            "downloaded GitHub artifact zip for the selected "
            "run; the harness hashes it against "
            "--trusted-artifact-digest and reads the pair and "
            "manifest back from inside it. Required for "
            "confirmed identity; metadata alone is pending "
            "provenance verification"
        ),
    )
    parser.add_argument(
        "--isolation-kind",
        choices=("windows-sandbox", "disposable-vm"),
        help=(
            "non-Linux proof only: disposable isolated "
            "environment kind (ADR-0123); required with the "
            "other --isolation-* attestations"
        ),
    )
    parser.add_argument(
        "--isolation-boundary",
        help=(
            "generic isolation boundary description (no user "
            "paths/secrets), e.g. mapped folders and disposal"
        ),
    )
    parser.add_argument(
        "--isolation-no-user-files",
        action="store_true",
        help="attest no host user files are accessible",
    )
    parser.add_argument(
        "--isolation-no-credentials",
        action="store_true",
        help="attest no credentials/accounts are accessible",
    )
    parser.add_argument(
        "--isolation-synthetic-loopback-only",
        action="store_true",
        help="attest only the synthetic loopback fixture is loaded",
    )
    parser.add_argument(
        "--isolation-launcher-record",
        type=Path,
        help=(
            "host launcher record JSON inside the read-only "
            "proof bundle (scripts/windows_sandbox_launcher.py); "
            "declared isolation flags alone never attest"
        ),
    )
    parser.add_argument(
        "--input-driver",
        choices=("operator", "xdotool"),
        default="operator",
        help=(
            "xdotool injects automated X11 input (Linux virtual "
            "display only, preparation evidence, never H1/H2)"
        ),
    )
    parser.add_argument("--non-interactive", action="store_true")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args(argv)
    if args.self_test:
        return args
    if args.display_kind is None:
        parser.error("--display-kind real|virtual is required")
    if args.input_driver == "xdotool" and (
        args.display_kind != "virtual"
        or platform.system() != "Linux"
        or args.non_interactive
    ):
        parser.error(
            "--input-driver xdotool requires Linux, "
            "--display-kind virtual, and interactive checkpoints"
        )
    if not 1 <= args.runs <= 10:
        parser.error("--runs must be in 1..=10")
    if args.expected_git_sha is not None:
        args.expected_git_sha = args.expected_git_sha.strip().lower()
        if not valid_git_sha(args.expected_git_sha):
            parser.error("--expected-git-sha must be a full 40-hex SHA")
    if args.trusted_run_id is not None:
        args.trusted_run_id = args.trusted_run_id.strip()
        if not args.trusted_run_id.isdigit():
            parser.error("--trusted-run-id must be numeric")
    if args.trusted_artifact_digest is not None:
        args.trusted_artifact_digest = (
            args.trusted_artifact_digest.strip().lower()
        )
        if not valid_artifact_digest(args.trusted_artifact_digest):
            parser.error(
                "--trusted-artifact-digest must be sha256:<64-hex>"
            )
    isolation_values = (
        args.isolation_kind,
        args.isolation_boundary,
        args.isolation_no_user_files,
        args.isolation_no_credentials,
        args.isolation_synthetic_loopback_only,
        args.isolation_launcher_record,
    )
    if any(isolation_values) and not all(isolation_values):
        parser.error(
            "--isolation-kind, --isolation-boundary, "
            "--isolation-no-user-files, "
            "--isolation-no-credentials and "
            "--isolation-synthetic-loopback-only and "
            "--isolation-launcher-record are required together"
        )
    if args.isolation_boundary is not None:
        args.isolation_boundary = args.isolation_boundary.strip()
        if not args.isolation_boundary or len(
            args.isolation_boundary
        ) > 500:
            parser.error(
                "--isolation-boundary must be 1..=500 characters"
            )
    return args


def main(argv: list[str]) -> int:
    args = parse_args(argv)
    if args.self_test:
        return self_test()

    shell_bin = args.shell_bin.expanduser().resolve()
    args.shell_bin = shell_bin
    renderer_bin = shell_bin.with_name(
        "tab_renderer.exe" if platform.system() == "Windows" else "tab_renderer"
    )
    if not shell_bin.exists() or not renderer_bin.exists():
        print(
            "Build both binaries first:\n"
            "  cargo build --locked -p browser_shell -p tab_renderer\n"
            f"Missing: {shell_bin} or {renderer_bin}",
            file=sys.stderr,
        )
        return 2

    out_dir = args.out_dir or (
        ROOT
        / "target"
        / "headed-proof"
        / datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    )
    out_dir = out_dir.expanduser().resolve()
    out_dir.mkdir(parents=True, exist_ok=False)

    print(
        "Headed proof captures full-screen OS screenshots. "
        "Close or hide private windows; fixture is synthetic loopback only."
    )
    # Stage and verify the pair BEFORE any launch: both
    # attempts execute the same private staged copies, so a
    # rebuild/re-extract at the operator paths between or
    # after attempts cannot change what provenance describes.
    staged = stage_pair(shell_bin, renderer_bin, out_dir / "staged-pair")
    args.shell_bin = Path(str(staged["shell_bin"]))
    trusted = None
    if (
        args.trusted_run_id
        or args.trusted_artifact_digest
        or args.trusted_artifact_archive
    ):
        trusted = {
            "run_id": args.trusted_run_id,
            "artifact_digest": args.trusted_artifact_digest,
            "source": "operator_supplied_from_github_metadata",
        }
    trusted_archive = (
        args.trusted_artifact_archive.expanduser().resolve()
        if args.trusted_artifact_archive
        else None
    )
    # Identity is probed on the staged pair before launch,
    # never hashed from operator paths after the runs.
    isolation = isolation_attestation(args)
    environment = environment_probe(
        args.shell_bin,
        args.screenshot_tool,
        args.expected_git_sha,
        trusted,
        trusted_archive,
        isolation,
    )
    environment["staged_pair"] = staged
    if staged.get("errors"):
        # Staging I/O failure (missing/locked pair or
        # manifest) is stored blocker evidence with a fail
        # verdict, never a traceback and never a launch.
        manifest = {
            "harness": "headed_proof",
            "issues": [135, 143],
            "display_kind_operator_declared": args.display_kind,
            "interactive": not args.non_interactive,
            "input_driver": args.input_driver,
            "runs_requested": args.runs,
            "environment": environment,
            "runs": [],
            "verdict": "fail",
            "error": "staged pair I/O error; not launched: "
            + "; ".join(str(error) for error in staged["errors"]),
        }
        write_manifest(out_dir / "manifest.json", manifest)
        print(f"manifest: {out_dir / 'manifest.json'}")
        print("verdict: fail")
        return 1
    gate = isolation_gate(environment)
    if gate not in ("not_required", "attested"):
        # ADR-0123: never launch a non-Linux proof on the
        # host or with a shipped/unattested pair. The shipped
        # renderer is fail-closed; the test-only build may
        # run only inside attested disposable isolation.
        manifest = {
            "harness": "headed_proof",
            "issues": [135, 143],
            "display_kind_operator_declared": args.display_kind,
            "interactive": not args.non_interactive,
            "input_driver": args.input_driver,
            "runs_requested": args.runs,
            "environment": environment,
            "runs": [],
            "verdict": "fail",
            "error": (
                "isolation gate not satisfied; not launched: "
                f"{gate} (status={isolation.get('status')})"
            ),
        }
        write_manifest(out_dir / "manifest.json", manifest)
        print(f"manifest: {out_dir / 'manifest.json'}")
        print("verdict: fail")
        return 1
    runs = []
    for index in range(1, args.runs + 1):
        run_dir = out_dir / f"run-{index}"
        print(f"Run {index}/{args.runs}: {run_dir}")
        pre = staged_identity_record(staged, index, "before_launch")
        if pre["matches_stage"] is not True:
            failure = {
                "verdict": "fail",
                "error": "staged pair changed before launch; not launched",
                "staged_identity": [pre],
            }
            run_dir.mkdir(parents=True, exist_ok=True)
            write_json(run_dir / "result.json", failure)
            runs.append(failure)
            print_run_failure(index, failure)
            continue
        try:
            result = run_once(args, run_dir)
        except Exception as err:  # keep blocker evidence in the manifest
            result = {
                "verdict": "fail",
                "error": f"{type(err).__name__}: {err}",
                "shell_log": str(run_dir / "shell.jsonl"),
            }
            run_dir.mkdir(parents=True, exist_ok=True)
        post = staged_identity_record(staged, index, "after_run")
        result["staged_identity"] = [pre, post]
        if post["matches_stage"] is not True:
            result["verdict"] = "fail"
            result["error"] = "staged pair changed during run"
        write_json(run_dir / "result.json", result)
        runs.append(result)
        print_run_failure(index, result)
    verdict = aggregate_verdict(
        runs,
        args.runs,
        args.display_kind,
        interactive=not args.non_interactive,
    )
    verdict = final_verdict(
        verdict,
        str(environment["source_identity"]),
        isolation_gate(environment),
    )
    manifest = {
        "harness": "headed_proof",
        "issues": [135, 143],
        "display_kind_operator_declared": args.display_kind,
        "interactive": not args.non_interactive,
            "input_driver": args.input_driver,
        "runs_requested": args.runs,
        "environment": environment,
        "runs": runs,
        "verdict": verdict,
        "claim_boundary": (
            "Real-display H1/H2 proof only when display_kind_operator_declared=real, "
            "interactive=true, every run passes, executable identity is confirmed "
            "(environment.source_identity confirmed_artifact: manifest bytes "
            "verified against an independently supplied --expected-git-sha "
            "plus trusted GitHub provenance --trusted-run-id matching the "
            "manifest workflow_run_id and the downloaded "
            "--trusted-artifact-archive hashed against "
            "--trusted-artifact-digest with the executed pair and manifest "
            "read back from inside that archive; metadata without the "
            "archive is pending_provenance_verification, never pending "
            "visual review; local manifest self-agreement alone "
            "is self_consistent_artifact_unprovenanced preparation; a bare "
            "matching checkout is "
            "source_only_checkout preparation), and screenshots "
            "are visually reviewed. A real run without confirmed identity is "
            "incomplete_identity_unconfirmed or fail_identity_unconfirmed, never "
            "pass_pending_visual_review. On non-Linux, proof additionally "
            "requires attested disposable isolation "
            "(environment.isolation attested) and the isolated test-only "
            "artifact (build_kind isolated_headed_proof_test_only, "
            "shipped=false); it is display/input evidence only, never "
            "sandbox/S1 confinement evidence. Virtual or non-interactive "
            "runs are preparation evidence only. Automated xdotool "
            "input (input_driver=xdotool) is virtual-display "
            "preparation evidence only, never human H1/H2 proof."
        ),
    }
    write_manifest(out_dir / "manifest.json", manifest)
    print(f"manifest: {out_dir / 'manifest.json'}")
    print(f"verdict: {verdict}")
    return (
        0
        if verdict in ("pass_pending_visual_review", "virtual_pass_not_real_proof")
        else 1
    )


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
