#!/usr/bin/env python3
"""Host launcher for the isolated headed proof (ADR-0123).

Runs on the Windows host, never inside the guest. Validates
the .wsb profile (networking/clipboard disabled, exactly one
read-only bundle mapping and one writable evidence-outbox
mapping, no user/profile folders), writes a launcher record
into the bundle folder (mapped read-only into the guest, so
the guest cannot mint or edit it), then launches Windows
Sandbox with that exact config. The record binds the config
by SHA-256 and carries a random challenge nonce; after the
run, `--verify-manifest` binds the returned evidence
manifest to this launch. Declared isolation flags in the
guest harness alone never attest (Dot R3 P2).
"""

from __future__ import annotations

import argparse
import hashlib
import json
import secrets
import subprocess
import sys
import xml.etree.ElementTree as ET
from datetime import datetime, timezone
from pathlib import Path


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


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--wsb", type=Path, required=True)
    parser.add_argument("--bundle-dir", type=Path, required=True,
                        help="host bundle folder mapped read-only")
    parser.add_argument("--no-launch", action="store_true",
                        help="write record only (dry run)")
    parser.add_argument("--verify-manifest", type=Path,
                        help="evidence manifest to bind to record")
    args = parser.parse_args(argv)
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
    record_path = args.bundle_dir / "launcher-record.json"
    if args.verify_manifest:
        record = json.loads(record_path.read_text())
        manifest = json.loads(args.verify_manifest.read_text())
        launcher = (
            manifest.get("environment", {})
            .get("isolation", {})
            .get("launcher", {})
        )
        nonce_hash = hashlib.sha256(
            record["challenge_nonce"].encode()
        ).hexdigest()
        ok = (
            launcher.get("challenge_nonce_sha256") == nonce_hash
            and launcher.get("config_sha256")
            == record["config_sha256"]
            and launcher.get("verified") is True
        )
        print("manifest bound to launch" if ok else "MISMATCH")
        return 0 if ok else 1
    record = {
        "record_version": 1,
        "launcher": "windows_sandbox_launcher",
        "kind": "windows-sandbox",
        "issued_at": datetime.now(timezone.utc).isoformat(),
        "config_sha256": hashlib.sha256(raw).hexdigest(),
        "challenge_nonce": secrets.token_hex(32),
        "profile": profile,
    }
    record_path.write_text(json.dumps(record, indent=2) + "\n")
    print(f"launcher record: {record_path}")
    print(f"config sha256: {record['config_sha256']}")
    if args.no_launch:
        return 0
    # WindowsSandbox.exe takes the .wsb path as its argument.
    subprocess.Popen(["WindowsSandbox.exe", str(args.wsb.resolve())])
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
