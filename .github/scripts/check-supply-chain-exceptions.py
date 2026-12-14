"""Validate the mirrored RustSec exception lists and their UTC expiry dates."""

import re
import sys
import tomllib
from datetime import date, datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
ADVISORY_ID = re.compile(r"RUSTSEC-[0-9]{4}-[0-9]{4,}")
REASON = re.compile(
    r"(?P<reason>[^|\n]+) \| owner=(?P<owner>[^|\n]+)"
    r" \| reviewed=(?P<reviewed>[0-9]{4}-[0-9]{2}-[0-9]{2})"
    r" \| expires=(?P<expires>[0-9]{4}-[0-9]{2}-[0-9]{2})"
    r" \| trigger=(?P<trigger>[^|\n]+)"
)


def ignores(path: str) -> list:
    with (ROOT / path).open("rb") as stream:
        entries = tomllib.load(stream)["advisories"]["ignore"]
    if not isinstance(entries, list):
        raise ValueError(f"{path}: advisories.ignore must be a list")
    return entries


def advisory_id(value: object) -> str:
    if not isinstance(value, str) or not ADVISORY_ID.fullmatch(value):
        raise ValueError(f"expected a specific RustSec advisory ID, got {value!r}")
    return value


def main() -> None:
    today = datetime.now(timezone.utc).date()
    deny_ids: set[str] = set()
    for entry in ignores("deny.toml"):
        if not isinstance(entry, dict) or set(entry) != {"id", "reason"}:
            raise ValueError("deny.toml: each ignore must contain only id and reason")

        identifier = advisory_id(entry["id"])
        if identifier in deny_ids:
            raise ValueError(f"deny.toml: duplicate ignore for {identifier}")
        deny_ids.add(identifier)

        reason = entry["reason"]
        match = REASON.fullmatch(reason) if isinstance(reason, str) else None
        if not match or any(
            not match[field].strip() for field in ("reason", "owner", "trigger")
        ):
            raise ValueError(f"{identifier}: missing or malformed exception metadata")

        reviewed = date.fromisoformat(match["reviewed"])
        expires = date.fromisoformat(match["expires"])
        if not 1 <= (expires - reviewed).days <= 90:
            raise ValueError(f"{identifier}: exception window must be 1–90 days")
        if reviewed > today:
            raise ValueError(f"{identifier}: review date {reviewed} is in the future")
        if today >= expires:
            raise ValueError(f"{identifier}: exception expired on {expires} UTC")

    audit_ids: set[str] = set()
    for entry in ignores(".cargo/audit.toml"):
        identifier = advisory_id(entry)
        if identifier in audit_ids:
            raise ValueError(f".cargo/audit.toml: duplicate ignore for {identifier}")
        audit_ids.add(identifier)

    if deny_ids != audit_ids:
        raise ValueError(
            "RustSec ignores do not match: "
            f"deny-only={sorted(deny_ids - audit_ids)}, "
            f"audit-only={sorted(audit_ids - deny_ids)}"
        )

    print(f"RustSec exceptions: {len(deny_ids)} mirrored and unexpired ({today} UTC)")


if __name__ == "__main__":
    try:
        main()
    except (KeyError, OSError, ValueError) as error:
        sys.exit(f"Supply-chain exception check failed: {error}")
