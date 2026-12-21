#!/usr/bin/env python3
"""Host launcher for the isolated headed proof (ADR-0123).

Runs on the Windows host, never inside the guest. Validates
the .wsb profile (networking/clipboard disabled, exactly one
read-only bundle mapping and one writable evidence-outbox
mapping, no user/profile folders), then binds one exact
launch to the returned evidence (Dot R4 P2):

1. Host-owned launch state lives in `--state-dir`, which
   must be outside every mapped folder, so the guest can
   neither read nor mint it. It records the one-time nonce,
   the exact config SHA-256, the canonical bundle SHA-256,
   issue/expiry, and consumption.
2. A challenge record carrying the nonce is written into
   the bundle folder (mapped read-only into the guest).
   The guest answers in the outbox manifest +
   `isolation-response.json`, bound to config/bundle hashes.
3. `--verify-manifest` is the host completion step: it
   checks the unconsumed, unexpired host state against the
   manifest/response, consumes the nonce exactly once, and
   only then writes a verified host-completion record.
   Prepared-only, dry-run (`--no-launch` writes no host
   state), stale, and replayed evidence never verify.
   Guest-side manifest claims stay unverified until then.
4. The launched profile is a host-owned sealed copy of the
   validated bytes in `--state-dir` (read-only, exclusive
   create), never the operator's editable source path, so
   a host edit between validation and Sandbox load cannot
   change the launched revision (Dot R5 TOCTOU). Host
   state records the sealed copy digest and the canonical
   mappings of that exact launch; completion re-reads and
   re-validates the sealed copy and rejects any drift.
5. Completion derives the evidence output scope from the
   stored canonical writable mapping of the sealed launch,
   never from the operator's editable source profile, so
   editing the source after launch can neither reject valid
   evidence in the original outbox nor widen the scope to
   another folder (Dot R6).
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import secrets
import stat
import subprocess
import sys
import tempfile
import xml.etree.ElementTree as ET
from datetime import datetime, timedelta, timezone
from pathlib import Path

CHALLENGE_NAME = "launcher-record.json"
RESPONSE_NAME = "isolation-response.json"
COMPLETION_NAME = "host-completion.json"
MAX_AGE = timedelta(hours=6)


def bundle_sha256(bundle_dir: Path) -> str:
    """Canonical hash of bundle contents, challenge excluded.

    Must match `bundle_sha256` in scripts/headed_proof.py:
    sorted relative POSIX paths, each framed as
    path NUL size NUL bytes. Symlinks fail closed.
    """
    digest = hashlib.sha256()
    for path in sorted(bundle_dir.rglob("*")):
        rel = path.relative_to(bundle_dir).as_posix()
        if rel == CHALLENGE_NAME:
            continue
        if path.is_symlink():
            raise ValueError(f"symlink in bundle: {rel}")
        if not path.is_file():
            continue
        data = path.read_bytes()
        digest.update(rel.encode())
        digest.update(b"\0")
        digest.update(str(len(data)).encode())
        digest.update(b"\0")
        digest.update(data)
    return digest.hexdigest()


def validate_wsb(raw: bytes) -> dict[str, object]:
    root = ET.fromstring(raw)
    def text(tag: str) -> str:
        el = root.find(tag)
        return (el.text or "").strip() if el is not None else ""
    if text("Networking") != "Disable":
        raise ValueError("Networking must be Disable")
    if text("ClipboardRedirection") != "Disable":
        raise ValueError("ClipboardRedirection must be Disable")
    folders = []
    mapped = root.find("MappedFolders")
    if mapped is None:
        raise ValueError("MappedFolders required")
    for folder in mapped.findall("MappedFolder"):
        def ftext(tag: str) -> str:
            el = folder.find(tag)
            return (el.text or "").strip() if el is not None else ""
        host, sandbox = ftext("HostFolder"), ftext("SandboxFolder")
        read_only = ftext("ReadOnly").lower() == "true"
        lowered = host.lower().replace("/", "\\")
        if not host or not sandbox:
            raise ValueError("mapped folder paths required")
        if "\\users\\" in lowered or lowered.rstrip("\\").endswith(":"):
            raise ValueError(f"host folder not dedicated: {host}")
        folders.append({
            "host_folder": host,
            "sandbox_folder": sandbox,
            "read_only": read_only,
        })
    if len(folders) != 2:
        raise ValueError("exactly two mapped folders required")
    if sorted(f["read_only"] for f in folders) != [False, True]:
        raise ValueError("one read-only bundle + one writable outbox")
    return {
        "networking": "Disable",
        "clipboard_redirection": "Disable",
        "mapped_folders": [
            {"sandbox_folder": f["sandbox_folder"],
             "read_only": f["read_only"]}
            for f in folders
        ],
        "_host_folders": folders,
    }


def _inside(child: Path, parent: Path) -> bool:
    try:
        child.resolve().relative_to(parent.resolve())
        return True
    except ValueError:
        return False


def _state_path(state_dir: Path, launch_id: object) -> Path | None:
    if not isinstance(launch_id, str) or len(launch_id) != 32:
        return None
    if any(c not in "0123456789abcdef" for c in launch_id):
        return None
    return state_dir / f"launch-{launch_id}.json"


def _write_json(path: Path, data: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(data, indent=2) + "\n")


def _canonical_mappings(host_folders: list[dict]) -> list[dict]:
    """Canonical mappings of one exact launch, sorted."""
    return sorted(
        ({
            "host_folder": str(Path(f["host_folder"]).resolve()),
            "sandbox_folder": f["sandbox_folder"],
            "read_only": bool(f["read_only"]),
        } for f in host_folders),
        key=lambda f: (f["sandbox_folder"], f["host_folder"]),
    )


def _sealed_path(state_dir: Path, launch_id: object) -> Path | None:
    if _state_path(state_dir, launch_id) is None:
        return None
    return state_dir / f"sealed-{launch_id}.wsb"


def _write_sealed(path: Path, raw: bytes) -> None:
    """Exclusive-create the sealed copy, then make it read-only.

    The digest is re-checked after writing; a mismatch or a
    pre-existing file fails closed instead of launching
    bytes other than the validated ones.
    """
    path.parent.mkdir(parents=True, exist_ok=True)
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o444)
    try:
        os.write(fd, raw)
        os.fsync(fd)
    finally:
        os.close(fd)
    path.chmod(stat.S_IRUSR | stat.S_IRGRP | stat.S_IROTH)
    if hashlib.sha256(path.read_bytes()).hexdigest() != (
        hashlib.sha256(raw).hexdigest()
    ):
        raise ValueError("sealed config digest mismatch")


def complete_manifest(
    state_dir: Path,
    manifest_path: Path,
    now: datetime | None = None,
) -> tuple[bool, str]:
    """Host completion: consume nonce once, then verify.

    Prepared/dry-run/stale/replayed evidence has no live
    unconsumed host state and is rejected here; this is the
    only step that may call the evidence verified. The
    evidence output scope comes from the stored canonical
    writable mapping of the sealed launch (validated
    against the sealed profile below), never from the
    editable source profile (Dot R6).
    """
    now = now or datetime.now(timezone.utc)
    try:
        manifest_raw = manifest_path.read_bytes()
        manifest = json.loads(manifest_raw.decode("utf-8"))
        response = json.loads(
            (manifest_path.parent / RESPONSE_NAME).read_text()
        )
    except Exception as err:
        return False, f"manifest/response unreadable: {err}"
    launcher = (
        manifest.get("environment", {})
        .get("isolation", {})
        .get("launcher", {})
    )
    state_path = _state_path(state_dir, launcher.get("launch_id"))
    if state_path is None or not state_path.exists():
        return False, "no host launch state (prepared/dry-run?)"
    state = json.loads(state_path.read_text())
    if state.get("consumed") is True:
        return False, "nonce already consumed (replay)"
    if state.get("dry_run") is not False:
        return False, "dry-run launch state never verifies"
    try:
        expires = datetime.fromisoformat(state["expires_at"])
    except Exception:
        return False, "host state expiry unreadable"
    if now > expires:
        return False, "stale launch state"
    sealed_path = _sealed_path(state_dir, launcher.get("launch_id"))
    sealed_ok = False
    # Output scope is the stored canonical writable mapping
    # of this exact sealed launch; exactly one must exist
    # and it must match the sealed profile's mappings.
    stored_mappings = state.get("canonical_mappings")
    writable = [
        m for m in stored_mappings
        if isinstance(m, dict) and m.get("read_only") is False
        and isinstance(m.get("host_folder"), str)
    ] if isinstance(stored_mappings, list) else []
    outbox_scope = (
        Path(writable[0]["host_folder"])
        if len(writable) == 1 else None
    )
    if sealed_path is not None and sealed_path.exists():
        try:
            sealed_raw = sealed_path.read_bytes()
            sealed_profile = validate_wsb(sealed_raw)
            sealed_ok = (
                hashlib.sha256(sealed_raw).hexdigest()
                == state.get("config_sha256")
                == state.get("sealed_config_sha256")
                and _canonical_mappings(
                    sealed_profile.pop("_host_folders"))
                == stored_mappings
                and outbox_scope is not None
            )
        except Exception:
            sealed_ok = False
    nonce_hash = hashlib.sha256(
        state["challenge_nonce"].encode()
    ).hexdigest()
    manifest_sha = hashlib.sha256(manifest_raw).hexdigest()
    checks = {
        "launch_id": launcher.get("launch_id") == state["launch_id"]
        and response.get("launch_id") == state["launch_id"],
        "nonce": launcher.get("challenge_nonce_sha256") == nonce_hash
        and response.get("challenge_nonce_sha256") == nonce_hash,
        "config": launcher.get("config_sha256")
        == state["config_sha256"]
        and response.get("config_sha256") == state["config_sha256"],
        "bundle": launcher.get("bundle_sha256")
        == state["bundle_sha256"]
        and response.get("bundle_sha256") == state["bundle_sha256"],
        "challenge": launcher.get("challenge_verified") is True,
        "guest_unverified": launcher.get("host_completion_verified")
        is False and launcher.get("verified") is False,
        "response_manifest": response.get("manifest_sha256")
        == manifest_sha,
        "outbox_scope": outbox_scope is not None
        and _inside(manifest_path, outbox_scope),
        "sealed_config": sealed_ok,
    }
    failed = [name for name, ok in checks.items() if not ok]
    if failed:
        return False, "binding mismatch: " + ",".join(failed)
    completion = {
        "verified": True,
        "verification": "host_completion_one_time_nonce",
        "launch_id": state["launch_id"],
        "config_sha256": state["config_sha256"],
        "sealed_config_sha256": state["sealed_config_sha256"],
        "canonical_mappings": state["canonical_mappings"],
        "bundle_sha256": state["bundle_sha256"],
        "manifest_sha256": manifest_sha,
        "completed_at": now.isoformat(),
    }
    state["consumed"] = True
    state["consumed_at"] = now.isoformat()
    state["manifest_sha256"] = manifest_sha
    _write_json(state_path, state)
    _write_json(
        state_dir / f"completion-{state['launch_id']}.json",
        completion,
    )
    _write_json(manifest_path.parent / COMPLETION_NAME, completion)
    return True, "host completion verified; nonce consumed"


def self_test() -> int:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        bundle, outbox, other, state_dir = (
            root / "bundle", root / "outbox", root / "other",
            root / "state",
        )
        for folder in (bundle, outbox, other, state_dir):
            folder.mkdir()
        (bundle / "proof.txt").write_text("bundle")
        wsb = root / "config.wsb"
        wsb.write_text(
            "<Configuration><Networking>Disable</Networking>"
            "<ClipboardRedirection>Disable</ClipboardRedirection>"
            "<MappedFolders>"
            f"<MappedFolder><HostFolder>{bundle}</HostFolder>"
            "<SandboxFolder>C:\\proof-bundle</SandboxFolder>"
            "<ReadOnly>true</ReadOnly></MappedFolder>"
            f"<MappedFolder><HostFolder>{outbox}</HostFolder>"
            "<SandboxFolder>C:\\proof-outbox</SandboxFolder>"
            "<ReadOnly>false</ReadOnly></MappedFolder>"
            "</MappedFolders></Configuration>"
        )
        base = ["--wsb", str(wsb), "--bundle-dir", str(bundle)]
        # Dry run: challenge written, no host state, and a
        # manifest answering it can never complete.
        assert main(base + ["--no-launch"]) == 0
        challenge = json.loads(
            (bundle / CHALLENGE_NAME).read_text()
        )
        assert challenge["dry_run"] is True, challenge
        assert not list(state_dir.glob("launch-*.json"))
        def manifest_for(ch: dict) -> Path:
            launcher = {
                "launch_id": ch["launch_id"],
                "challenge_nonce_sha256": hashlib.sha256(
                    ch["challenge_nonce"].encode()
                ).hexdigest(),
                "config_sha256": ch["config_sha256"],
                "bundle_sha256": ch["bundle_sha256"],
                "challenge_verified": True,
                "host_completion_verified": False,
                "verified": False,
            }
            manifest = {"environment": {"isolation": {
                "launcher": launcher}}}
            path = outbox / "manifest.json"
            _write_json(path, manifest)
            _write_json(outbox / RESPONSE_NAME, {
                **{k: launcher[k] for k in (
                    "launch_id", "challenge_nonce_sha256",
                    "config_sha256", "bundle_sha256")},
                "manifest_sha256": hashlib.sha256(
                    path.read_bytes()).hexdigest(),
            })
            return path
        ok, why = complete_manifest(state_dir, manifest_for(challenge))
        assert not ok, why  # dry-run rejected
        # Prepared-only: forged challenge, no host state.
        forged = {**challenge, "launch_id": "f" * 32,
                  "dry_run": False}
        ok, why = complete_manifest(state_dir, manifest_for(forged))
        assert not ok, why
        # Real launch state via the launch path with the
        # sandbox exe stubbed out by --no-launch's opposite:
        # emulate by calling main with Popen patched. The
        # mocked launch mutates the editable source config
        # after validation (Dot R5 TOCTOU): only the sealed
        # host-owned copy may be handed to Sandbox, and its
        # bytes must still equal the validated revision.
        import unittest.mock as mock
        validated = wsb.read_bytes()
        launched: dict[str, object] = {}
        def mutate_source(argv: list[str]) -> None:
            wsb.write_bytes(validated.replace(
                b"<Networking>Disable</Networking>",
                b"<Networking>Enable</Networking>"))
            launched["path"] = argv[1]
            launched["bytes"] = Path(argv[1]).read_bytes()
        with mock.patch.object(
                subprocess, "Popen", side_effect=mutate_source):
            assert main(base + ["--state-dir", str(state_dir)]) == 0
        assert launched["path"] != str(wsb.resolve()), launched
        assert launched["bytes"] == validated, launched
        assert Path(str(launched["path"])).parent == state_dir
        wsb.write_bytes(validated)
        challenge = json.loads(
            (bundle / CHALLENGE_NAME).read_text()
        )
        assert challenge["dry_run"] is False, challenge
        manifest_path = manifest_for(challenge)
        # Source mutation after launch cannot drift the
        # sealed copy completion binds to.
        wsb.write_bytes(validated.replace(
            b"<Networking>Disable</Networking>",
            b"<Networking>Enable</Networking>"))
        ok, why = complete_manifest(state_dir, manifest_path)
        assert ok, why
        wsb.write_bytes(validated)
        completion = json.loads(
            (outbox / COMPLETION_NAME).read_text())
        assert completion["verified"] is True, completion
        # Replay: same evidence, nonce already consumed.
        ok, why = complete_manifest(state_dir, manifest_path)
        assert not ok and "consumed" in why, why
        # Sealed drift: fresh launch, sealed copy tampered
        # (chmod back writable, as a host edit would need),
        # completion must reject instead of verifying the
        # stored claims against a different profile.
        with mock.patch.object(subprocess, "Popen"):
            assert main(base + ["--state-dir", str(state_dir)]) == 0
        challenge = json.loads(
            (bundle / CHALLENGE_NAME).read_text()
        )
        sealed = state_dir / f"sealed-{challenge['launch_id']}.wsb"
        assert sealed.exists(), sealed
        sealed.chmod(0o644)
        sealed.write_bytes(sealed.read_bytes().replace(
            b"<Networking>Disable</Networking>",
            b"<Networking>Enable</Networking>"))
        ok, why = complete_manifest(state_dir, manifest_for(challenge))
        assert not ok and "sealed_config" in why, why
        # Output scope (Dot R6): editing only the source
        # profile's writable mapping after launch must not
        # reject valid evidence in the original outbox, and
        # evidence in the newly named folder must not verify
        # for this launch. Scope is the stored canonical
        # writable mapping of the sealed launch.
        with mock.patch.object(subprocess, "Popen"):
            assert main(base + ["--state-dir", str(state_dir)]) == 0
        challenge = json.loads(
            (bundle / CHALLENGE_NAME).read_text()
        )
        manifest_path = manifest_for(challenge)
        wsb.write_bytes(validated.replace(
            str(outbox).encode(), str(other).encode()))
        assert main(base + [
            "--state-dir", str(state_dir),
            "--verify-manifest", str(manifest_path)]) == 0
        wsb.write_bytes(validated)
        with mock.patch.object(subprocess, "Popen"):
            assert main(base + ["--state-dir", str(state_dir)]) == 0
        challenge = json.loads(
            (bundle / CHALLENGE_NAME).read_text()
        )
        manifest_path = manifest_for(challenge)
        for name in ("manifest.json", RESPONSE_NAME):
            (other / name).write_bytes((outbox / name).read_bytes())
        ok, why = complete_manifest(
            state_dir, other / "manifest.json")
        assert not ok and "outbox_scope" in why, why
        ok, why = complete_manifest(state_dir, manifest_path)
        assert ok, why
        # Stale: fresh launch, completion after expiry.
        with mock.patch.object(subprocess, "Popen"):
            assert main(base + ["--state-dir", str(state_dir)]) == 0
        challenge = json.loads(
            (bundle / CHALLENGE_NAME).read_text()
        )
        later = datetime.now(timezone.utc) + MAX_AGE + timedelta(
            minutes=1)
        ok, why = complete_manifest(
            state_dir, manifest_for(challenge), now=later)
        assert not ok and "stale" in why, why
        # State dir inside a mapped folder is refused.
        assert main(base + ["--state-dir", str(bundle / "s")]) == 2
    print("windows_sandbox_launcher self-test: ok")
    return 0


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--wsb", type=Path)
    parser.add_argument("--bundle-dir", type=Path,
                        help="host bundle folder mapped read-only")
    parser.add_argument("--state-dir", type=Path,
                        help="host-owned launch state, outside "
                             "every mapped folder (required to "
                             "launch or verify)")
    parser.add_argument("--no-launch", action="store_true",
                        help="dry run: challenge only, no host "
                             "state, evidence can never verify")
    parser.add_argument("--verify-manifest", type=Path,
                        help="host completion: bind returned "
                             "evidence to the one-time launch")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args(argv)
    if args.self_test:
        return self_test()
    if args.verify_manifest:
        # Completion binds to the stored sealed launch
        # state only; the editable source profile is not
        # consulted, so post-launch source edits cannot
        # move the evidence scope (Dot R6). --wsb and
        # --bundle-dir stay accepted for operator habit
        # but are ignored here.
        if args.state_dir is None:
            print("--state-dir required for host completion",
                  file=sys.stderr)
            return 2
        ok, why = complete_manifest(
            args.state_dir, args.verify_manifest)
        print(why)
        return 0 if ok else 1
    if args.wsb is None or args.bundle_dir is None:
        parser.error("--wsb and --bundle-dir are required")
    raw = args.wsb.read_bytes()
    profile = validate_wsb(raw)
    host_folders = profile.pop("_host_folders")
    bundle = str(args.bundle_dir.resolve()).lower()
    if not any(
        f["read_only"] and f["host_folder"].lower() == bundle
        for f in host_folders
    ):
        print("bundle-dir must be the read-only mapped folder",
              file=sys.stderr)
        return 2
    if not args.no_launch and args.state_dir is None:
        print("--state-dir required to launch (host-owned, "
              "outside mapped folders)", file=sys.stderr)
        return 2
    if args.state_dir is not None:
        for folder in host_folders:
            host = Path(folder["host_folder"])
            if _inside(args.state_dir, host) or _inside(
                host, args.state_dir
            ):
                print("state-dir must be outside mapped folders",
                      file=sys.stderr)
                return 2
    now = datetime.now(timezone.utc)
    challenge = {
        "record_version": 2,
        "launcher": "windows_sandbox_launcher",
        "kind": "windows-sandbox",
        "launch_id": secrets.token_hex(16),
        "issued_at": now.isoformat(),
        "expires_at": (now + MAX_AGE).isoformat(),
        "dry_run": bool(args.no_launch),
        "config_sha256": hashlib.sha256(raw).hexdigest(),
        "bundle_sha256": bundle_sha256(args.bundle_dir),
        "challenge_nonce": secrets.token_hex(32),
        "profile": profile,
    }
    sealed_path = None
    if not args.no_launch:
        # Host state first: a challenge without live state
        # is prepared-only and can never complete. The
        # sealed copy of the validated bytes lives beside
        # it in the host-owned state dir; Sandbox is handed
        # that path, never the editable source (Dot R5).
        sealed_path = _sealed_path(
            args.state_dir, challenge["launch_id"])
        state_path = (
            args.state_dir / f"launch-{challenge['launch_id']}.json"
        )
        _write_json(state_path, {
            **challenge,
            "consumed": False,
            "sealed_config_sha256": challenge["config_sha256"],
            "canonical_mappings": _canonical_mappings(host_folders),
        })
        try:
            _write_sealed(sealed_path, raw)
        except Exception:
            state = json.loads(state_path.read_text())
            state["consumed"] = True
            state["launch_failed"] = True
            _write_json(state_path, state)
            raise
    _write_json(args.bundle_dir / CHALLENGE_NAME, challenge)
    print(f"launcher challenge: {args.bundle_dir / CHALLENGE_NAME}")
    print(f"config sha256: {challenge['config_sha256']}")
    print(f"bundle sha256: {challenge['bundle_sha256']}")
    if args.no_launch:
        print("dry run: no host state; evidence cannot verify")
        return 0
    try:
        # WindowsSandbox.exe takes the .wsb path as argument:
        # the sealed host-owned copy, not the source path.
        subprocess.Popen(
            ["WindowsSandbox.exe", str(sealed_path.resolve())])
    except Exception:
        state_path = (
            args.state_dir / f"launch-{challenge['launch_id']}.json"
        )
        state = json.loads(state_path.read_text())
        state["consumed"] = True
        state["launch_failed"] = True
        _write_json(state_path, state)
        raise
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
