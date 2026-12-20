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
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlparse

ROOT = Path(__file__).resolve().parents[1]
PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"

FIXTURE_HTML = """<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Headed Proof Fixture</title>
<style>
  body { font-family: sans-serif; margin: 32px; color: #111; }
  h1 { font-size: 36px; }
  #status { font-size: 24px; padding: 16px; background: #dff3ff; }
  button, input { font-size: 24px; padding: 12px; margin: 8px 0; }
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
  <button id="submit" type="submit">Submit proof</button>
</form>
<div id="scroller"><div class="tall">Scroll inside this box</div></div>
<script>
  let clicks = 0;
  const status = document.getElementById('status');
  document.getElementById('proof-button').addEventListener('click', () => {
    clicks += 1;
    document.getElementById('counter').textContent = 'clicks: ' + clicks;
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


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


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
    submitted = any(
        request.get("path") == "/submitted"
        and request.get("query") == {"q": ["proof"]}
        for request in requests
    )
    # Terminal events are singular: a duplicate (clean or
    # conflicting, in either order) is ambiguous evidence,
    # so validate all of them, never just the first.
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
        "form_submitted": submitted if interactive else True,
    }
    return {
        "checks": checks,
        "input_counts": {
            kind: input_kinds.count(kind) for kind in ("click", "key", "scroll")
        },
        "terminal_event_counts": {
            "renderer_exited": len(renderer_exited),
            "proof_finished": len(proof_finished),
        },
        "verdict": "pass" if all(checks.values()) else "fail",
    }


def aggregate_verdict(
    runs: list[dict[str, object]],
    runs_requested: int,
    display_kind: str,
    interactive: bool,
) -> str:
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


def final_verdict(verdict: str, source_identity_value: str) -> str:
    """Identity gate at the final verdict seam.

    A real interactive pass is only pass_pending_visual_review
    with confirmed executable identity. Omitting
    --expected-git-sha makes it explicitly incomplete, and a
    supplied-but-mismatched identity fails it; neither may
    exit 0 described as needing only visual review. Virtual
    runs stay labeled preparation evidence without provenance.
    """
    if verdict == "virtual_pass_not_real_proof":
        # A supplied-but-mismatched identity fails even a
        # virtual preparation run; only missing provenance
        # keeps the preparation label.
        if source_identity_value.startswith("mismatch_"):
            return "fail_identity_unconfirmed"
        return verdict
    if verdict != "pass_pending_visual_review":
        return verdict
    if source_identity_value.startswith("confirmed_"):
        return verdict
    if source_identity_value in (
        "unverified_no_expected_sha",
        "source_only_checkout",
        "self_consistent_artifact_unprovenanced",
    ):
        return "incomplete_identity_unconfirmed"
    return "fail_identity_unconfirmed"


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
        "bytes_match": bytes_match,
    }


def valid_artifact_digest(value: object) -> bool:
    if not isinstance(value, str):
        return False
    digest = value.removeprefix("sha256:")
    return len(digest) == 64 and all(
        c in "0123456789abcdef" for c in digest
    )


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
        if (
            isinstance(run_id, str)
            and run_id.isdigit()
            and artifact.get("workflow_run_id") == run_id
            and valid_artifact_digest(digest)
        ):
            return "confirmed_artifact"
        return "mismatch_trusted_provenance"
    if git_status == "ok" and git_sha == expected_git_sha:
        return "source_only_checkout"
    return "mismatch_expected_sha"


def environment_probe(
    shell_bin: Path,
    screenshot_tool: str,
    expected_git_sha: str | None = None,
    trusted: dict[str, object] | None = None,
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
    shell_sha256 = sha256_file(shell_bin) if shell_bin.exists() else None
    renderer_sha256 = (
        sha256_file(renderer_bin) if renderer_bin.exists() else None
    )
    artifact = artifact_identity(
        shell_bin, renderer_bin, shell_sha256, renderer_sha256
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
        "expected_git_sha": expected_git_sha,
        "trusted_provenance": trusted,
        "source_identity": source_identity(
            git_sha, git_status, artifact, expected_git_sha, trusted
        ),
        "shell_bin": str(shell_bin),
        "shell_sha256": shell_sha256,
        "renderer_bin": str(renderer_bin),
        "renderer_sha256": renderer_sha256,
        "screenshot_tool_requested": screenshot_tool,
        "screenshot_tools_available": {
            tool: bool(shutil.which(tool))
            for tool in ("grim", "scrot", "import", "gnome-screenshot", "powershell")
        },
    }


def default_shell_bin() -> Path:
    suffix = ".exe" if platform.system() == "Windows" else ""
    return ROOT / "target" / "debug" / f"browser_shell{suffix}"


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
                if not args.non_interactive:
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
        result.update(
            {
                "fixture_url": server.url,
                "fixture_sha256": sha256_file(run_dir / "fixture.html"),
                "shell_log": str(shell_log),
                "shell_log_sha256": sha256_file(shell_log),
                "requests": server.requests,
                "screenshots": screenshots,
                "exit_code": exit_code,
            }
        )
        write_json(run_dir / "result.json", result)
        return result


def self_test() -> int:
    assert "Headed Proof #135 #143" in FIXTURE_HTML
    assert 'id="proof-button"' in FIXTURE_HTML
    assert 'id="scroller"' in FIXTURE_HTML
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        screenshots = []
        for index in range(5):
            path = root / f"{index}.png"
            path.write_bytes(PNG_SIGNATURE + bytes([index]))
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
        events += [
            {"event": "renderer_exited", "success": True, "code": 0},
            {"event": "proof_finished", "bridge_done": True},
        ]
        events += [{"event": "human_input_forwarded", "kind": "click"}] * 3
        events += [{"event": "human_input_forwarded", "kind": "key"}] * 5
        events += [{"event": "human_input_forwarded", "kind": "scroll"}]
        result = validate_run(
            events,
            [{"path": "/submitted", "query": {"q": ["proof"]}}],
            screenshots,
            0,
            interactive=True,
        )
        assert result["verdict"] == "pass", result

        dirty_events = [
            {**event, "success": False}
            if event.get("event") == "renderer_exited"
            else event
            for event in events
        ]
        dirty = validate_run(
            dirty_events,
            [{"path": "/submitted", "query": {"q": ["proof"]}}],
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
                [{"path": "/submitted", "query": {"q": ["proof"]}}],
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
            [{"path": "/submitted", "query": {"q": ["proof"]}}],
            screenshots,
            0,
            interactive=True,
        )
        assert conflict["verdict"] == "fail", conflict
        assert conflict["terminal_event_counts"]["renderer_exited"] == 2

        failed_events = events + [{"event": "gpu_failed", "error": "no adapter"}]
        failed = validate_run(
            failed_events,
            [{"path": "/submitted", "query": {"q": ["proof"]}}],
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

        subprocess.run = no_git  # type: ignore[assignment]
        try:
            trusted = {
                "run_id": "12345",
                "artifact_digest": "sha256:" + "d" * 64,
            }
            probe = environment_probe(
                shell_bin, "auto", "a" * 40, trusted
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
        # self-consistent. Confirmed requires trusted
        # GitHub run id matching the manifest plus a
        # well-formed artifact digest.
        assert probe["source_identity"] == "confirmed_artifact", probe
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
            "independently from GitHub metadata; recorded "
            "for reviewer verification, required with "
            "--trusted-run-id for confirmed identity"
        ),
    )
    parser.add_argument("--non-interactive", action="store_true")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args(argv)
    if args.self_test:
        return args
    if args.display_kind is None:
        parser.error("--display-kind real|virtual is required")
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
    runs = []
    for index in range(1, args.runs + 1):
        run_dir = out_dir / f"run-{index}"
        print(f"Run {index}/{args.runs}: {run_dir}")
        try:
            runs.append(run_once(args, run_dir))
        except Exception as err:  # keep blocker evidence in the manifest
            failure = {
                "verdict": "fail",
                "error": f"{type(err).__name__}: {err}",
                "shell_log": str(run_dir / "shell.jsonl"),
            }
            run_dir.mkdir(parents=True, exist_ok=True)
            write_json(run_dir / "result.json", failure)
            runs.append(failure)

    verdict = aggregate_verdict(
        runs,
        args.runs,
        args.display_kind,
        interactive=not args.non_interactive,
    )
    trusted = None
    if args.trusted_run_id or args.trusted_artifact_digest:
        trusted = {
            "run_id": args.trusted_run_id,
            "artifact_digest": args.trusted_artifact_digest,
            "source": "operator_supplied_from_github_metadata",
        }
    environment = environment_probe(
        shell_bin, args.screenshot_tool, args.expected_git_sha, trusted
    )
    verdict = final_verdict(verdict, str(environment["source_identity"]))
    manifest = {
        "harness": "headed_proof",
        "issues": [135, 143],
        "display_kind_operator_declared": args.display_kind,
        "interactive": not args.non_interactive,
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
            "manifest workflow_run_id and --trusted-artifact-digest recorded "
            "for reviewer verification; local manifest self-agreement alone "
            "is self_consistent_artifact_unprovenanced preparation; a bare "
            "matching checkout is "
            "source_only_checkout preparation), and screenshots "
            "are visually reviewed. A real run without confirmed identity is "
            "incomplete_identity_unconfirmed or fail_identity_unconfirmed, never "
            "pass_pending_visual_review. Virtual or non-interactive runs are "
            "preparation evidence only."
        ),
    }
    write_json(out_dir / "manifest.json", manifest)
    print(f"manifest: {out_dir / 'manifest.json'}")
    print(f"verdict: {verdict}")
    return (
        0
        if verdict in ("pass_pending_visual_review", "virtual_pass_not_real_proof")
        else 1
    )


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
