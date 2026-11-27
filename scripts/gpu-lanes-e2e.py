#!/usr/bin/env python3
"""Exercise every GPU lane through the conductor and report one honest verdict.

What this checks
---------------
For each lane the conductor exposes — Kaggle — this asks the lane's own status route, decides
readiness from the fields that lane publishes (never from a guess about the platform), and lists the
accounts the lane holds. It also reads the GPU catalogue and the deployment list, because a lane
that is ready but has no deployment is not serving anything.

What it does not do
-------------------
It starts nothing and spends nothing. Kaggle runs fine-tune jobs: proving one end to end means
submitting a notebook through the hosted MCP API, which consumes the operator's GPU allowance and
posts to their account, so that stays a deliberate manual step (see `docs/26-gpu-lanes.md`). A
green status means a credential is configured and an account is attached; only a real completion
proves the fine-tune.

Exit status is 0 only when the lane is ready. Anything less is a failure with the reason printed,
because a test that always passes tests nothing.

Usage
-----
    scripts/gpu-lanes-e2e.py                 # human-readable table
    scripts/gpu-lanes-e2e.py --json          # machine-readable summary
    scripts/gpu-lanes-e2e.py --base-url http://127.0.0.1:20998   # a test conductor

`MANAROUTER_ADMIN` sets the base URL when `--base-url` is absent.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import urllib.error
import urllib.request

LANES = ("kaggle",)


def request(base: str, path: str, body: dict | None, timeout: float) -> tuple[int, object]:
    """One HTTP call, returning the status code and the decoded body (or the raw text)."""
    data = None if body is None else json.dumps(body).encode()
    req = urllib.request.Request(base + path, data=data)
    if data is not None:
        req.add_header("content-type", "application/json")
    try:
        with urllib.request.urlopen(req, timeout=timeout) as response:
            raw = response.read().decode("utf-8", "replace")
            status = response.status
    except urllib.error.HTTPError as error:
        raw = error.read().decode("utf-8", "replace")
        status = error.code
    except (urllib.error.URLError, TimeoutError, OSError) as error:
        return 0, {"unreachable": str(error)}
    try:
        return status, json.loads(raw)
    except json.JSONDecodeError:
        return status, raw


def readiness(lane: str, status: dict) -> tuple[bool, str]:
    """Whether a lane can run, and the lane's own sentence about why not.

    Kaggle publishes its prerequisites rather than a single `ready` flag, so the two fields are read
    on their own terms. Nothing is inferred.
    """
    if lane == "kaggle":
        # The MCP-era lane publishes `ready` itself, computed from a configured credential and at
        # least one attached rental account. Read it on the lane's own terms; fall back to the
        # two fields only for a conductor predating that flag.
        if "ready" in status:
            if status.get("ready"):
                return True, "a Kaggle credential is configured and an account is attached"
            missing = []
            if not status.get("credential_configured"):
                missing.append("no Kaggle credential is configured in the vault")
            if not status.get("accounts"):
                missing.append("no kaggle rental account is attached")
            return False, "; ".join(missing)
        ready = bool(status.get("credential_configured"))
        if ready:
            return True, "a Kaggle credential is configured"
        return False, "no Kaggle credential is configured"
    return False, f"unknown lane {lane}"


def accounts_of(status: dict) -> list[str]:
    """The account ids a lane is holding, from whichever key it uses."""
    names = []
    for entry in status.get("accounts") or []:
        if isinstance(entry, dict):
            name = entry.get("account") or entry.get("id") or entry.get("label")
            if name:
                names.append(str(name))
    return names


def lane_words(lane: str, status: dict) -> list[str]:
    """The lane's own explanatory sentences, so the report quotes rather than paraphrases."""
    words = []
    for key in ("detail", "note", "notes"):
        value = status.get(key)
        if isinstance(value, str) and value.strip():
            words.append(value.strip())
    notes = status.get("notes")
    if isinstance(notes, list):
        for item in notes:
            if isinstance(item, str) and item.strip() and item not in words:
                words.append(item.strip())
    return words


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--base-url", default=os.environ.get("MANAROUTER_ADMIN", "http://127.0.0.1:20901"))
    parser.add_argument("--json", action="store_true", help="print a machine-readable summary")
    parser.add_argument("--timeout", type=float, default=30.0)
    args = parser.parse_args()
    base = args.base_url.rstrip("/")

    summary: dict[str, object] = {"base_url": base, "lanes": {}, "catalog": {}, "rentals": {}, "ok": False}
    failures = 0

    for lane in LANES:
        code, status = request(base, f"/api/gpu/lanes/{lane}/status", None, args.timeout)
        entry: dict[str, object] = {"http_status": code}
        if code != 200 or not isinstance(status, dict):
            failures += 1
            entry["ready"] = False
            entry["detail"] = f"the status route answered {code}: {status}"
            summary["lanes"][lane] = entry
            continue
        ready, why = readiness(lane, status)
        entry.update({"ready": ready, "detail": why, "accounts": accounts_of(status), "words": lane_words(lane, status)})
        if not ready:
            failures += 1
        summary["lanes"][lane] = entry

    code, catalog = request(base, "/api/gpu/catalog", None, args.timeout)
    if code == 200 and isinstance(catalog, dict):
        platforms = catalog.get("platforms") or []
        gpus = sum(len(p.get("gpus") or []) for p in platforms if isinstance(p, dict))
        summary["catalog"] = {"http_status": code, "platforms": len(platforms), "gpus": gpus}
    else:
        summary["catalog"] = {"http_status": code, "error": catalog}
        failures += 1

    code, rentals = request(base, "/api/gpu/rentals", None, args.timeout)
    if code == 200 and isinstance(rentals, dict):
        summary["rentals"] = {
            "http_status": code,
            "accounts": len(rentals.get("accounts") or []),
            "deployments": len(rentals.get("deployments") or []),
            "gpu_seconds": (rentals.get("usage") or {}).get("gpu_seconds"),
            "cost_usd": (rentals.get("usage") or {}).get("cost_usd"),
        }
    else:
        summary["rentals"] = {"http_status": code, "error": rentals}
        failures += 1

    summary["ok"] = failures == 0
    summary["failures"] = failures

    if args.json:
        print(json.dumps(summary, indent=2, sort_keys=True))
    else:
        print(f"GPU lanes e2e against {base}")
        for lane in LANES:
            entry = summary["lanes"][lane]
            mark = "ok  " if entry.get("ready") else "FAIL"
            print(f"  [{mark}] {lane:10} {entry.get('detail')}")
            for word in entry.get("words") or []:
                if word != entry.get("detail"):
                    print(f"           {word}")
        catalog = summary["catalog"]
        rentals = summary["rentals"]
        print(
            f"  catalog: http {catalog.get('http_status')}, {catalog.get('platforms')} platform(s), "
            f"{catalog.get('gpus')} GPU id(s)"
        )
        print(
            f"  rentals: http {rentals.get('http_status')}, {rentals.get('accounts')} rental account(s), "
            f"{rentals.get('deployments')} deployment(s), {rentals.get('gpu_seconds')} GPU-second(s), "
            f"${rentals.get('cost_usd')}"
        )
        print("verdict:", "the lane is ready" if summary["ok"] else f"{failures} failure(s)")

    return 0 if summary["ok"] else 1


if __name__ == "__main__":
    sys.exit(main())
