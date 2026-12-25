#!/usr/bin/env python3
"""Explain a `401 invalid API key` from the gateway, rather than guessing.

The gateway's 401 is deliberately undifferentiated: a missing key, an unknown
key, a revoked key and a key read from the *wrong store* all produce the same
`{"error":{"message":"invalid API key"}}`. That makes it indistinguishable from
a bad secret, which is why it is easy to spend an hour blaming the key.

This reproduces the decision locally instead. It never prints a secret, and it
does not talk to the network.

    python3 scripts/why_401.py
"""

import hashlib
import json
import os
from pathlib import Path
import shlex
import sys
import time

PROJECT = Path(__file__).resolve().parent.parent


def sha(text: str) -> str:
    return hashlib.sha256(text.encode()).hexdigest()


def load_store(path: str):
    """Return `(keys, None)` on success or `(None, error)` on failure."""
    try:
        with open(os.path.expanduser(path)) as handle:
            return json.load(handle).get("keys", []), None
    except Exception as error:  # noqa: BLE001 - diagnostic tool
        return None, error


def classify(candidate: str | None, keys: list) -> tuple[str, str]:
    """Reproduce the gateway's `validate` against a candidate secret."""
    if candidate is None:
        return "absent", "no key to test"

    candidate_hash = sha(candidate.removeprefix("miser_"))
    for key in keys:
        if key.get("key_hash") != candidate_hash:
            continue
        if not key.get("active", True):
            return "revoked", f"{key['id']} matches but active=false -> 403"
        expires = key.get("expires_at")
        if expires is not None and int(time.time()) >= expires:
            return "expired", f"{key['id']} expired at {expires} -> 403"
        return "valid", f"matches {key['id']} (owner={key.get('owner')!r})"
    return "unknown", "matches no key_hash in the store"


def read_assignment(path: Path, name: str) -> str | None:
    """Read literal assignments without sourcing the file or printing values."""
    value = None
    if path.is_file():
        for line in path.read_text().splitlines():
            line = line.lstrip().removeprefix("export ").lstrip()
            if line.startswith(f"{name}="):
                words = shlex.split(line, comments=True)
                if len(words) != 1:
                    raise ValueError(f"unsupported {name} assignment in {path}")
                value = words[0].split("=", 1)[1]
    return value


def main() -> int:
    store_path = read_assignment(PROJECT / ".env", "MISER_KEYS_FILE")
    if store_path is None:
        store_path = os.environ.get("MISER_KEYS_FILE", "/etc/miser/keys.json")

    print("1. which store would the gateway read?")
    if not store_path:
        print("   MISER_KEYS_FILE is set but empty; the startup script will refuse it.")
        return 1
    store_file = PROJECT / Path(store_path).expanduser()
    print(f"   {store_file}")

    keys, error = load_store(str(store_file))
    if keys is None:
        print(f"   cannot read it: {error}")
        return 1
    print(f"   {len(keys)} key(s)")
    for key in keys:
        print(
            f"     {key.get('id')}  owner={key.get('owner')!r} client={key.get('client')!r} "
            f"active={key.get('active')} expires_at={key.get('expires_at')}"
        )

    print()
    print("2. does the client's key authenticate against THAT store?")
    candidate = os.environ.get("MISER_API_KEY")
    where = "process environment"
    for path in (Path.home() / ".env", PROJECT / ".env"):
        if candidate is not None:
            break
        candidate = read_assignment(path, "MISER_API_KEY")
        where = str(path)
    if candidate is None:
        print("   MISER_API_KEY is not defined in ~/.env or .env.")
        print("   The client then sends an empty or literal value, which the")
        print("   gateway rejects with the same 401. Check which .env the")
        print("   client actually loads -- there are two.")
    else:
        verdict, detail = classify(candidate, keys)
        print(f"   defined in: {where}")
        print(f"   verdict:    {verdict} -- {detail}")

    return 0 if candidate is not None and verdict == "valid" else 1


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError):
        sys.exit("Unable to read a literal local configuration; check the environment and .env files.")
