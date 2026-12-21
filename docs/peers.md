# Peer-to-peer sharing and automatic updates

Manarouter can share configuration and provider credentials across multiple devices on a private network such as **Tailscale**. One instance holds the **lead** role; other instances join with a one-time pairing code generated in the lead's panel and stay synchronized with it.

If the lead goes offline, another reachable peer is elected automatically so work continues without manual intervention.

## What is synced

Every synced entity is stored with a canonical SHA-256 digest and a last-agreed baseline in SQLite (`peer_sync_state`, schema v10):

- **Providers** (including accounts, models, and routing options)
- **Combos** and **Aliases**
- **Client keys**
- **Shared settings** (`proxies`, `people`, `quota`, `quota_probe`, `rate_limit_retry`, `routing`, `updates`)
- **Vault secrets** (provider API keys and OAuth credentials)

Node-local fields stay local to each device: `relay`, `control`, and the peer's own `sync` identity (`instance_id`, `label`, `advertise_url`). The shared cluster bearer token (`system/peer_cluster_token`) is stored inside each peer's encrypted vault and is never written to `config.json` or re-exported during normal secret sync.

## Pairing a new peer

1. On the primary instance, open **Peers** (`#/peers`).
2. Click **Start as lead** (or **Promote to lead**).
3. Click **Create pairing code**. A single-use code (`MR-XXXX-XXXX`, valid for 10 minutes) is generated and its SHA-256 hash is kept in memory on the lead.
4. On the joining device, open **Peers** (`#/peers`).
5. Under **Join an existing network**, enter the lead peer's URL (for example `http://100.88.142.8:20901`), the pairing code, and an optional friendly name and advertise URL.
6. Click **Join network**.

The lead validates and immediately consumes the pairing code, adds the new peer to `sync.members`, and returns the cluster token and initial sync bundle.

## Propagation and 3-way conflict resolution

Members sync with the lead on `sync.sync_interval_secs` (default `30` seconds). Each entity is compared using a 3-way merge (`base`, `local`, `remote`):

| Condition | Action |
| --- | --- |
| `local == remote` | No change needed |
| `local == base`, `remote != base` | Apply remote change locally (fast-forward) |
| `remote == base`, `local != base` | Push local change to the lead so other peers receive it |
| `local != base`, `remote != base`, `local != remote` | Record a **conflict** in `peer_conflict` |

Manarouter never silently overwrites divergent edits. When a push collides on the lead, the lead returns HTTP `409 Conflict` with the conflict records and both peers keep them until resolved.

To resolve a conflict, open **Peers → Conflicts**, inspect the **Local version** and **Remote version** side by side, and choose **Keep local** or **Use remote**. The chosen version becomes the new baseline (`peer_sync_state`), the conflict row is cleared, and choosing **Keep local** on a member pushes that resolution back to the lead.

## Lead failover

Members send periodic heartbeats (`POST /api/peers/rpc/heartbeat`) to the lead. If the lead does not respond for `sync.failover_timeout_secs` (default `90` seconds):

1. Each member probes other known peers in `sync.members`.
2. Reachable peers run a deterministic election ordered by `(priority ascending, peer_id ascending)`.
3. The winner increments `sync.lead_epoch`, promotes itself to `lead`, and notifies reachable peers via `POST /api/peers/rpc/promote`.
4. Leads periodically ask known peers for authenticated role and epoch metadata. When a returning lead directly observes a known lead at a higher epoch, it becomes a member and syncs on its next cycle. Equal-epoch leads use the known `(priority, peer_id)` order when they reconnect. Edits made while partitioned are handled by the normal 3-way merge and may surface as conflicts for operator review.

This is best-effort failover, not consensus: a partition can have multiple leads, and peers with different membership views can disagree. Recovery requires the returning lead to reach and recognize the new lead. The metadata-only response requires the newer conductor on the contacted peer; older peers still support normal bundle sync but do not provide this recovery observation.

## Authentication model

- **Panel API** (`/api/peers/status`, `/api/peers/config`, `/api/peers/pairing-code`, `/api/peers/join`, `/api/peers/sync`, `/api/peers/promote`, `/api/peers/{id}`, `/api/peers/conflicts*`): protected by the normal conductor session cookie and origin check.
- **Peer RPC API** (`/api/peers/rpc/*`): exempt from panel cookies.
  - `/api/peers/rpc/join` requires a valid, unexpired, single-use pairing code.
  - `/api/peers/rpc/heartbeat`, `/api/peers/rpc/bundle` (including `?metadata=true`), `/api/peers/rpc/push`, and `/api/peers/rpc/promote` require `Authorization: Bearer <cluster_token>` checked in constant time.
- The conductor's peer trust check continues to accept loopback and tailnet callers only.

## Opt-out updates

By default (`updates.enabled: true`), the conductor checks GitHub Releases (`RobertoTornel/Manarouter`) every hour (`updates.check_interval_secs: 3600`).

- The **Update to vX.Y.Z** button appears in the panel header **only when** `updates.enabled` is `true` and a newer release is published.
- Clicking it shows the current and target versions and release notes, then asks for confirmation.
- On confirmation, the conductor downloads the matching platform tarball (`manarouter-linux-x86_64.tar.gz` or `manarouter-linux-aarch64.tar.gz`), verifies the published `.sha256` checksum, and backs up the active binaries, panel, and manual under `update-backups/` in the state directory. It then replaces the files and restarts the services. The backup survives the restart.
- To opt out, open **Settings → Updates** and turn off **Check for updates automatically** (or set `"updates": { "enabled": false }` in `config.json`).

## API reference

| Endpoint | Method | Auth | Purpose |
| --- | --- | --- | --- |
| `/api/peers/status` | `GET` | Session | Role, epoch, revision, members, sync status, conflicts |
| `/api/peers/config` | `PUT` | Session | Update sync settings or initialize as lead |
| `/api/peers/pairing-code` | `POST` | Session | Generate a single-use pairing code (lead only) |
| `/api/peers/join` | `POST` | Session | Join a lead peer with a pairing code |
| `/api/peers/sync` | `POST` | Session | Trigger an immediate sync cycle |
| `/api/peers/promote` | `POST` | Session | Promote this peer to lead |
| `/api/peers/{id}` | `DELETE` | Session | Remove a peer from `sync.members` |
| `/api/peers/conflicts` | `GET` | Session | List unresolved conflicts |
| `/api/peers/conflicts/{id}/resolve` | `POST` | Session | Resolve a conflict (`keep_local` or `use_remote`) |
| `/api/updates/status` | `GET` | Session | Cached update availability and settings |
| `/api/updates/config` | `PUT` | Session | Toggle `updates.enabled`, `repo`, or interval |
| `/api/updates/check` | `POST` | Session | Check GitHub Releases immediately |
| `/api/updates/install` | `POST` | Session | Download, verify, back up, install, and restart |
