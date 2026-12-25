#!/usr/bin/env python3
"""Stage the Linux CI-only release pair, not a shipping package."""

import argparse
from contextlib import ExitStack, contextmanager
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import struct
import subprocess
import sys
import tempfile


@contextmanager
def open_input(path, *, binary):
    # Inspect and copy from the same descriptor. Don't follow a symlink or
    # block opening a FIFO in place of an expected regular file.
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as source:
        mode = os.fstat(fd).st_mode
        if not stat.S_ISREG(mode):
            raise ValueError(f"{path}: not a regular file")
        if binary:
            if not mode & 0o111:
                raise ValueError(f"{path}: not executable")
            header = source.read(64)  # Elf64_Ehdr
            if len(header) != 64 or header[:4] != b"\x7fELF":
                raise ValueError(f"{path}: missing or truncated ELF header")
            # EI_CLASS=ELFCLASS64, EI_DATA=ELFDATA2LSB, e_machine=EM_X86_64.
            if header[4:6] != b"\x02\x01" or int.from_bytes(header[18:20], "little") != 62:
                raise ValueError(f"{path}: expected little-endian x86-64 ELF64")
        elif not source.read(1):
            raise ValueError(f"{path}: empty notices")
        source.seek(0)
        yield source


def write_entry(out_fd, name, chunks, mode=0o644):
    digest = hashlib.sha256()
    size = 0
    fd = os.open(name, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600, dir_fd=out_fd)
    with os.fdopen(fd, "wb") as dest:
        for chunk in chunks:
            dest.write(chunk)
            digest.update(chunk)
            size += len(chunk)
        os.fchmod(fd, mode)
    return {"name": name, "sha256": digest.hexdigest(), "size": size}


def stage(args):
    if not re.fullmatch(r"[0-9a-f]{40}", args.git_sha):
        raise ValueError("--git-sha must be 40 lowercase hexadecimal characters")
    if not re.fullmatch(r"[0-9]+\.[0-9]+", args.glibc_baseline):
        raise ValueError("--glibc-baseline must look like 2.35")
    # Enumerate the input allowlist; never glob the build directory.
    inputs = (
        ("THIRD_PARTY_NOTICES", args.notices, False),
        ("browser_shell", args.bin_dir / "browser_shell", True),
        ("tab_renderer", args.bin_dir / "tab_renderer", True),
    )
    with ExitStack() as stack:
        args.out.mkdir(parents=True, exist_ok=True)
        out_fd = os.open(args.out, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
        stack.callback(os.close, out_fd)
        if os.listdir(out_fd):
            raise ValueError(f"{args.out}: output directory is not empty")
        sources = [
            (name, stack.enter_context(open_input(path, binary=binary)), binary)
            for name, path, binary in inputs
        ]
        files = [
            write_entry(out_fd, name, iter(lambda: source.read(1024 * 1024), b""),
                        0o755 if binary else 0o644)
            for name, source, binary in sources
        ]
        sums = "".join(f"{entry['sha256']}  {entry['name']}\n" for entry in files)
        write_entry(out_fd, "SHA256SUMS", [sums.encode("ascii")])
        manifest = {
            "schema": "linux-release-pair/1",
            "git_sha": args.git_sha,
            "ref": args.ref,
            "profile": "release",
            "target": "x86_64-unknown-linux-gnu",
            "glibc_baseline": args.glibc_baseline,
            "build_kind": "linux_release_pair_ci_only",
            "shipped": False,
            "cargo_features": [],  # Default features only; no isolated headed-proof feature.
            "js_page_backend": "boa",
            "workflow": args.workflow,
            "repository": args.repository,
            "workflow_run_id": args.run_id,
            "workflow_run_attempt": args.run_attempt,
            "rustc": args.rustc,
            "artifact_name": f"linux-release-pair-{args.git_sha}-{args.run_id}-{args.run_attempt}",
            "files": files,
        }
        text = json.dumps(manifest, sort_keys=True, indent=2) + "\n"
        write_entry(out_fd, "manifest.json", [text.encode("utf-8")])
    return text


def self_test():
    if not __debug__:
        raise ValueError("--self-test requires Python assertions enabled")
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        bins = root / "bin"
        bins.mkdir()
        notices = root / "notices.txt"
        out = root / "artifact"
        out.mkdir()  # An existing empty directory is accepted.
        # Minimal ELF64 file header: current version, ET_EXEC, EM_X86_64,
        # 64-byte header, no program or section table. Never executed.
        elf64 = struct.pack("<16sHHIQQQIHHHHHH", b"\x7fELF\x02\x01\x01", 2, 62, 1,
                            0, 0, 0, 0, 64, 0, 0, 0, 0, 0)
        payloads = {
            "browser_shell": elf64 + b"shell\x00",
            "tab_renderer": elf64 + b"renderer\x00",
            "THIRD_PARTY_NOTICES": b"Fixture notice\n",
        }
        shell = bins / "browser_shell"
        renderer = bins / "tab_renderer"
        for path in (shell, renderer):
            path.write_bytes(payloads[path.name])
            path.chmod(0o751)
        (bins / "unrelated").write_bytes(elf64 + b"don't stage me")
        (bins / "unrelated").chmod(0o755)
        notices.write_bytes(payloads["THIRD_PARTY_NOTICES"])
        options = {
            "bin-dir": bins, "notices": notices, "out": out, "git-sha": "a1" * 20,
            "ref": "refs/pull/1/merge", "run-id": "123", "run-attempt": "2",
            "repository": "fixture/browser", "workflow": "Fixture workflow",
            "rustc": "rustc 1.100.1 (fixture)", "glibc-baseline": "2.35",
        }

        def run(**overrides):
            command = [sys.executable, str(Path(__file__).resolve())]
            for key, value in (options | overrides).items():
                command.extend((f"--{key}", str(value)))
            return subprocess.run(command, capture_output=True, text=True)

        result = run()
        assert result.returncode == 0, result.stderr
        assert {path.name for path in out.iterdir()} == {
            "browser_shell", "tab_renderer", "manifest.json", "SHA256SUMS", "THIRD_PARTY_NOTICES",
        }
        expected_files = []
        for name, data in sorted(payloads.items()):
            assert (out / name).read_bytes() == data, name
            expected_files.append({"name": name, "sha256": hashlib.sha256(data).hexdigest(),
                                   "size": len(data)})
        assert (out / "SHA256SUMS").read_text() == "".join(
            f"{entry['sha256']}  {entry['name']}\n" for entry in expected_files
        )
        expected_manifest = {
            "schema": "linux-release-pair/1", "git_sha": "a1" * 20, "ref": "refs/pull/1/merge",
            "profile": "release", "target": "x86_64-unknown-linux-gnu",
            "glibc_baseline": "2.35",
            "build_kind": "linux_release_pair_ci_only", "shipped": False, "cargo_features": [],
            "js_page_backend": "boa", "workflow": "Fixture workflow", "repository": "fixture/browser",
            "workflow_run_id": "123", "workflow_run_attempt": "2", "rustc": "rustc 1.100.1 (fixture)",
            "artifact_name": "linux-release-pair-" + "a1" * 20 + "-123-2", "files": expected_files,
        }
        text = json.dumps(expected_manifest, sort_keys=True, indent=2) + "\n"
        assert (out / "manifest.json").read_bytes() == text.encode("utf-8")
        assert result.stdout == text
        for path in out.iterdir():
            mode = 0o755 if path.name in {"browser_shell", "tab_renderer"} else 0o644
            assert stat.S_IMODE(path.stat().st_mode) == mode, path.name

        def reject(case, **overrides):
            result = run(**({"out": root / case} | overrides))
            assert result.returncode != 0, f"accepted {case}"
            assert not result.stdout, f"printed a manifest for {case}"

        stale = root / "stale"
        stale.mkdir()
        sentinel = stale / "unrelated"
        sentinel.write_bytes(b"don't overwrite me")
        reject("non-empty-out", out=stale)
        assert {p.name for p in stale.iterdir()} == {sentinel.name}
        assert sentinel.read_bytes() == b"don't overwrite me"
        # Leave the target empty so the non-empty output guard cannot mask
        # accidentally following the symlink.
        symlink_target = root / "empty-target"
        symlink_target.mkdir()
        symlink_out = root / "symlinked-out"
        symlink_out.symlink_to(symlink_target, target_is_directory=True)
        reject("symlinked-out")
        assert symlink_out.is_symlink() and symlink_out.readlink() == symlink_target
        assert not list(symlink_target.iterdir())
        reject("short-sha", **{"git-sha": "a" * 39})
        reject("bad-glibc-baseline", **{"glibc-baseline": "glibc-2.35"})
        reject("empty-glibc-baseline", **{"glibc-baseline": ""})
        reject("uppercase-sha", **{"git-sha": "A" * 40})
        reject("non-hex-sha", **{"git-sha": "g" * 40})
        notices.write_bytes(b"")
        reject("empty-notices")
        notices.write_bytes(payloads["THIRD_PARTY_NOTICES"])
        renderer.write_bytes(b"\x00" + elf64[1:])
        reject("non-elf")
        renderer.write_bytes(elf64[:-1])
        reject("truncated-elf")
        renderer.write_bytes(elf64[:18] + struct.pack("<H", 183) + elf64[20:])
        reject("wrong-machine")
        renderer.write_bytes(elf64[:4] + b"\x01" + elf64[5:])
        reject("32-bit-class")
        renderer.write_bytes(elf64[:5] + b"\x02" + elf64[6:])
        reject("big-endian-data")
        renderer.unlink()
        reject("missing-binary")
        renderer.symlink_to(shell)
        reject("symlinked-binary")
        renderer.unlink()
        renderer.write_bytes(payloads["tab_renderer"])
        renderer.chmod(0o644)
        reject("non-executable-binary")
        renderer.chmod(0o755)
        notices.unlink()
        notices.symlink_to(shell)
        reject("symlinked-notices")
    print("PASS: Linux release pair staging self-test")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true", help="run display-free staging tests")
    options = ("bin-dir", "notices", "out", "git-sha", "ref", "run-id", "run-attempt",
               "repository", "workflow", "rustc", "glibc-baseline")
    for name in options:
        parser.add_argument(f"--{name}", type=Path if name in {"bin-dir", "notices", "out"} else str)
    args = parser.parse_args()
    try:
        if args.self_test:
            self_test()
        else:
            for name in options:
                if getattr(args, name.replace("-", "_")) is None:
                    parser.error(f"--{name} is required unless using --self-test")
            sys.stdout.write(stage(args))
    except (OSError, ValueError) as error:
        parser.exit(1, f"{parser.prog}: {error}\n")


if __name__ == "__main__":
    main()
