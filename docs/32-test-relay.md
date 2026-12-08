# 30 — Isolated test relay and upstream capture

How to exercise relay changes against Mistral without touching the production
relay, its state, or the operator's accounts. This is the procedure the
mistral-vibe-api work used (December 2026); the same shape works for any
provider.

## Why an isolated relay

The production relay (`manarouter-relay.service`, port 20900) and conductor
(`manarouter-conductor.service`, panel 20901) hold the operator's live
configuration and vault. Testing a new build against them risks parking live
accounts, burning quota on probes, or racing single-use OAuth refresh grants.
An isolated relay is a second process with its own config, state, and vault
copies, on a different port, pointed at a capture proxy you control.

## Layout

├── production (untouched)
│   ├── config   /home/mana/.config/manarouter
│   ├── state    /home/mana/.local/state/manarouter
│   └── ports    20900 (relay), 20901 (panel)
└── test
    ├── config   /home/mana/.config/manarouter-test
    ├── state    /home/mana/.local/state/manarouter-test
    ├── relay    127.0.0.1:21900
    └── proxy    127.0.0.1:9999  (forwards to the real provider)

The test config is a copy of the production one with two edits: the relay's
`control.port` moved out of the way, and the provider's `base_url` pointed at
the capture proxy instead of the real host:

```json
"base_url": "http://127.0.0.1:9999/v1"
```

## Starting the pieces

```bash
# Capture/forward proxy (python3, stdlib only):
python3 /tmp/mrcapture/forward2.py &        # listens on 127.0.0.1:9999

# Isolated relay — env vars do all the isolation work:
env MANAROUTER_CONFIG_DIR=/home/mana/.config/manarouter-test \
    MANAROUTER_STATE_DIR=/home/mana/.local/state/manarouter-test \
    target/release/manarouter-relay --port 21900 &
```

A test client key lives in the test config like any other key; the plaintext
copy used by probe scripts is kept out of the repo (`/tmp/mrcapture/curl.cfg`,
0600, consumed via `curl -K` so it never lands in shell history).

## Probing

```bash
curl -sS http://127.0.0.1:21900/v1/chat/completions -K /tmp/mrcapture/curl.cfg \
  -H 'Content-Type: application/json' \
  -d '{"model":"PROVIDER/MODEL","messages":[{"role":"user","content":"hi"}],"max_tokens":8}'
```

`GET /v1/models` is a free first check. Every completion that reaches the
provider can bill; keep `max_tokens` small and probes few.

## What the capture proxy records

`forward2.py` appends one JSON line per request to `/tmp/mrcapture/captured2.jsonl`:
method, path, redacted headers, the bearer's issuer/audience/expiry (claims
only — never the token), the request body (first 2 KiB), and the upstream
status plus body (first 800 bytes). Two replay endpoints re-send credentialed
GETs without a relay round trip:

- `/__proxy/workspace-listing` — `GET api.mistral.ai/v1/users/me/workspaces`
  with the last captured bearer (tenant walk cross-check).
- `/__proxy/account-context` — `GET console.mistral.ai/api/vibe/account-context`
  with the last captured bearer (tenant advertisement: `api_base`, `vibe_base`,
  plan fields).

Header injection for variant experiments: write a JSON map to
`/tmp/mrcapture/inject.json` (`{"x-probe": "1"}`); a `null` value deletes the
header. Delete the file when done.

## Safety rules learned the hard way

1. **Sync accounts one direction only: production → test, file-level.** Copy
   `vault.enc` + `vault.key` wholesale and `INSERT OR REPLACE` the provider's
   `oauth_credential` rows from a read-only snapshot of the production state
   DB. Never write test results back into production state.
2. **The OAuth refresh grant is shared by every copy of the tokens.** Mistral's
   refresh tokens are single-use and reuse kills the family. A test relay that
   refreshes consumes the grant the production relay still holds, so the
   production account dies at its next rotation. Before letting a test relay
   near a credential the production relay also holds, either disable the
   account in the test config or run the test relay from a binary whose
   refresh clock cannot fire inside the test window.
3. **A provider refusal parks the account in memory.** After any 401/402
   experiment, restart the test relay before the next variant, or the probe is
   rejected locally (`no account ... usable right now`) and proves nothing.
4. **ID tokens on the mistral-vibe-api platform live ~15 minutes.** A probe
   carrying an expired ID token answers 401 and invalidates every conclusion
   drawn from it. Check `auth_iss_aud.exp` in the capture before reading
   anything else out of a result.

## Deploying after a verified test

`cargo build --release`, then copy the two binaries into
`~/.local/bin/manarouter-{relay,conductor}` and
`systemctl --user restart manarouter-relay manarouter-conductor`. The
production config is never edited by the test procedure; the units come back
on 20900/20901 with the operator's own state.
