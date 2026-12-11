#!/usr/bin/env python3
"""Show how rental GPU deployments switch among accounts, and how they hold.

What this prints
---------------

The account priority order of a running conductor (the failover order), the rental
deployments with their per-account toggles, the spend figures the panel reports, and
a narrated explanation of the switching and holding rules the operator is looking at:
priority first, toggles hold, spend caps skip.

It is read-only (one GET /api/gpu/rentals), starts nothing, spends nothing, and
prints no secrets: credentials are reported as vault fingerprints by the API, never
as values, and this script prints exactly what the API returns.

Usage
-----

    scripts/gpu-switching-demo.py                 # human-readable tables + narration
    scripts/gpu-switching-demo.py --json          # machine-readable summary
    scripts/gpu-switching-demo.py --base-url http://127.0.0.1:20901

`MANAROUTER_ADMIN` sets the base URL when `--base-url` is absent. Exit code 0 when
the API answered and the tables were printed; 1 when it is unreachable, with how to
start the conductor.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import urllib.error
import urllib.request


def request(base: str, path: str, timeout: float) -> tuple[int, object]:
    """One HTTP GET, returning the status code and the decoded body."""
    try:
        with urllib.request.urlopen(base + path, timeout=timeout) as response:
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


def prio(account: dict) -> str:
    """The account's priority rank, or a placeholder when it never declared one."""
    value = account.get("priority")
    return "—" if value is None else str(value)


def fmt_usd(value) -> str:
    if value is None:
        return "n/a"
    return f"${value:,.2f}"


def account_rows(accounts: list) -> list[list[str]]:
    """The printable rows for the accounts table."""
    rows = []
    for account in accounts:
        usage = account.get("usage") or {}
        usage_unavailable = account.get("usage_unavailable")
        spend = fmt_usd(usage.get("cost_usd")) if usage else "n/a"
        if not usage and usage_unavailable:
            spend = "n/a"
        rows.append([
            str(account.get("id", "")),
            prio(account),
            "on" if account.get("has_credential") else "off",
            str(account.get("workspace") or ""),
            spend,
        ])
    return rows


def deployment_rows(deployments: list) -> list[list[str]]:
    """One row per account-toggle of each deployment; the toggle is the hold."""
    rows = []
    for deployment in deployments:
        accounts = deployment.get("accounts") or []
        if not accounts:
            rows.append([str(deployment.get("provider_id", "")), "(none)", "", ""])
            continue
        for ref in accounts:
            rows.append([
                str(deployment.get("provider_id", "")),
                str(ref.get("id", "")),
                "held" if not ref.get("enabled") else "in",
                str(deployment.get("gpu", "")),
            ])
    return rows


def narrate(accounts: list, deployments: list) -> list[str]:
    """The switching/holding rules, read off the live data rather than asserted."""
    lines = []
    ranked = [a for a in accounts if a.get("priority") is not None]
    if ranked:
        first = min(ranked, key=lambda a: a["priority"])
        lines.append(
            f"Priority decides who serves first: {first.get('id')} (priority "
            f"{first.get('priority')}) is the first account a down deployment wakes."
        )
    else:
        lines.append("No account has declared a priority, so the stored order is the failover order.")
    held = [
        (d.get("provider_id"), r.get("id"))
        for d in deployments
        for r in (d.get("accounts") or [])
        if not r.get("enabled")
    ]
    if held:
        labeled = ", ".join(f"{d}/{a}" for d, a in held)
        lines.append(
            f"A toggled-off account is held out of rotation: {labeled} will never "
            "receive a wake (and no request will land on it) while its toggle is off."
        )
    else:
        lines.append("Every account toggle is on: nothing is being held out of rotation.")
    capped = [a for a in accounts if a.get("quota_usd") is not None]
    if capped:
        lines.append(
            "A spend cap is the other hold: once an account's spend reaches its "
            "quota, it is skipped before it is dialed until the window resets."
        )
    return lines


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--base-url",
        default=os.environ.get("MANAROUTER_ADMIN", "http://127.0.0.1:20901"),
    )
    parser.add_argument("--json", action="store_true", help="print a machine-readable summary")
    parser.add_argument("--timeout", type=float, default=30.0)
    args = parser.parse_args()
    base = args.base_url.rstrip("/")

    code, body = request(base, "/api/gpu/rentals", args.timeout)
    if code != 200 or not isinstance(body, dict):
        if isinstance(body, dict) and "unreachable" in body:
            print(f"the conductor at {base} is unreachable: {body['unreachable']}")
            print()
            print("This demo reads the panel API of a running conductor. Start one with:")
            print("    cargo run -p manarouter-conductor --bin manarouter-conductor")
            print("or, with both processes,")
            print("    cargo run -p mr-cli -- mr serve")
            print(f"then re-run this script with --base-url {base} (or set MANAROUTER_ADMIN).")
            return 1
        print(f"the rentals API answered {code}: {body}")
        return 1

    accounts = body.get("accounts") or []
    deployments = body.get("deployments") or []
    usage = body.get("usage") or {}

    summary = {
        "base_url": base,
        "accounts": [
            {
                "id": a.get("id"),
                "priority": a.get("priority"),
                "has_credential": a.get("has_credential"),
                "quota_usd": a.get("quota_usd"),
                "month_spend_usd": (a.get("usage") or {}).get("cost_usd"),
            }
            for a in accounts
        ],
        "deployments": [
            {
                "provider_id": d.get("provider_id"),
                "accounts": d.get("accounts"),
                "gpu": d.get("gpu"),
            }
            for d in deployments
        ],
        "usage": usage,
        "ok": True,
    }

    if args.json:
        print(json.dumps(summary, indent=2, sort_keys=True))
        return 0

    print(f"Rental GPU switching demo against {base}")
    print()

    print("Accounts (priority 0 is tried first; lower number = higher priority):")
    print(f"  {'id':<24} {'prio':<6} {'cred':<5} {'workspace':<20} month spend")
    for row in account_rows(accounts):
        print(f"  {row[0]:<24} {row[1]:<6} {row[2]:<5} {row[3]:<20} {row[4]}")
    print()

    print("Deployments and their per-account toggles (held = out of rotation):")
    print(f"  {'provider':<24} {'account':<20} {'toggle':<5} gpu")
    for row in deployment_rows(deployments):
        print(f"  {row[0]:<24} {row[1]:<20} {row[2]:<5} {row[3]}")
    print()

    print("Switching and holding rules:")
    for index, line in enumerate(narrate(accounts, deployments), start=1):
        print(f"  {index}. {line}")
    print()

    if usage.get("gpu_seconds") is not None:
        print(
            f"Instance-wide GPU ledger: {usage.get('gpu_seconds'):,} GPU-seconds, "
            f"{fmt_usd(usage.get('cost_usd'))} in the reported window."
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
