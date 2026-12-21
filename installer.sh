#!/usr/bin/env bash
# Install a verified Manarouter release archive.
set -Eeuo pipefail

RELEASE_URL="${MANAROUTER_RELEASE_URL:-https://github.com/RobertoTornel/Manarouter/releases/latest/download}"
INSTALL_DIR="${MANAROUTER_INSTALL_DIR:-${HOME:?HOME must be set}/.local/share/manarouter}"
BIN_DIR="${MANAROUTER_BIN_DIR:-${HOME:?HOME must be set}/.local/bin}"
INSTALL_USER_SERVICES="${MANAROUTER_SYSTEMD_USER:-0}"
INSTALL_TAILNET="${MANAROUTER_TAILNET:-0}"
CONFIG_DIR="${MANAROUTER_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/manarouter}"
STATE_DIR="${MANAROUTER_STATE_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/manarouter}"

usage() {
  cat <<'USAGE'
Usage: installer.sh [--systemd-user] [--tailnet] [--no-start]

  --systemd-user          Install and enable separate conductor/relay systemd user units.
  --tailnet               Bind relay and panel to 0.0.0.0 only after public-bind auth checks,
                          install Tailscale Serve HTTPS routes for the relay and panel, and
                          accept only loopback or 100.64.0.0/10 control callers.
  --no-start              Install/reload units but do not enable or start them.
  --relay-host ADDRESS    Bind the relay to ADDRESS (default 0.0.0.0 when --tailnet is used).
  --control-host ADDRESS  Bind the panel to ADDRESS (default 0.0.0.0 when --tailnet is used).
  --tailscale-name NAME   Tailscale hostname for Serve rules (default: this machine's name).
  --preserve-config       Do not edit an existing config's relay/control bind hosts.
  --no-systemd-user       Compatibility spelling for older callers; ignored.

Environment overrides: MANAROUTER_INSTALL_DIR, MANAROUTER_BIN_DIR, MANAROUTER_RELEASE_URL,
MANAROUTER_CONFIG_DIR, MANAROUTER_STATE_DIR, MANAROUTER_SYSTEMD_USER=1, MANAROUTER_TAILNET=1.
USAGE
}
START_USER_SERVICES=1
RELAY_HOST=""
CONTROL_HOST=""
TAILSCALE_NAME=""
PRESERVE_CONFIG=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --systemd-user) INSTALL_USER_SERVICES=1; shift ;;
    --tailnet) INSTALL_TAILNET=1; shift ;;
    --no-systemd-user) shift ;;
    --preserve-config) PRESERVE_CONFIG=1; shift ;;
    --relay-host)
      [[ $# -ge 2 ]] || { printf 'Missing value for %s\n' "$1" >&2; usage >&2; exit 2; }
      RELAY_HOST="$2"; shift 2 ;;
    --control-host)
      [[ $# -ge 2 ]] || { printf 'Missing value for %s\n' "$1" >&2; usage >&2; exit 2; }
      CONTROL_HOST="$2"; shift 2 ;;
    --tailscale-name)
      [[ $# -ge 2 ]] || { printf 'Missing value for %s\n' "$1" >&2; usage >&2; exit 2; }
      TAILSCALE_NAME="$2"; shift 2 ;;
    --no-start) START_USER_SERVICES=0; shift ;;
    --help|-h) usage; exit 0 ;;
    *) printf 'Unknown option: %s\n' "$1" >&2; usage >&2; exit 2 ;;
  esac
done

log() { printf 'Manarouter installer: %s\n' "$*"; }
die() { log "ERROR: $*" >&2; exit 1; }

if [[ "$INSTALL_USER_SERVICES" == "1" ]]; then
  # These paths are interpolated into unit directives.
  for directory in "$CONFIG_DIR" "$STATE_DIR"; do
    [[ "$directory" =~ ^/[[:alnum:]_./+@-]+$ ]] ||
      die "systemd config and state directories must be absolute paths without whitespace or unit syntax"
  done
fi

mkdir -p "$BIN_DIR"
BIN_DIR="$(cd "$BIN_DIR" && pwd)"
binaries=(manarouter-relay manarouter-conductor mr)
[[ "$(uname -s)" == Linux ]] || die "precompiled releases are available for Linux"
case "$(uname -m)" in
  x86_64|aarch64) arch="$(uname -m)" ;;
  *) die "no precompiled release for $(uname -m)" ;;
esac
for tool in curl sha256sum tar; do
  command -v "$tool" >/dev/null 2>&1 || die "$tool is required to install a release"
done
mkdir -p "$INSTALL_DIR/releases"
INSTALL_DIR="$(cd "$INSTALL_DIR" && pwd)"
stage="$(mktemp -d "$INSTALL_DIR/releases/.download.XXXXXXXX")"
trap 'rm -rf -- "$stage"' EXIT
asset="manarouter-linux-$arch.tar.gz"
for file in "$asset" "$asset.sha256"; do
  curl -fsSL --proto '=https' --proto-redir '=https' --retry 3 "$RELEASE_URL/$file" -o "$stage/$file" ||
    die "could not download $file from $RELEASE_URL"
done
read -r checksum _ < "$stage/$asset.sha256" || true
[[ "$checksum" =~ ^[0-9a-fA-F]{64}$ ]] || die "invalid checksum for $asset"
(cd "$stage" && printf '%s  %s\n' "$checksum" "$asset" | sha256sum --check --status) ||
  die "$asset failed checksum verification"
mkdir "$stage/package"
tar -xzf "$stage/$asset" --no-same-owner --no-same-permissions -C "$stage/package"
for binary in "${binaries[@]}"; do
  [[ -x "$stage/package/bin/$binary" ]] || die "release is missing $binary"
done
[[ -f "$stage/package/panel/index.html" && -f "$stage/package/docs/index.md" ]] ||
  die "release is missing the panel or manual"

release="releases/$checksum"
if [[ ! -d "$INSTALL_DIR/$release" ]]; then
  mv -T -- "$stage/package" "$INSTALL_DIR/$release"
fi
ln -s "$release" "$stage/current"
mv -Tf -- "$stage/current" "$INSTALL_DIR/current"
WORK_DIR="$INSTALL_DIR/current"
SOURCE_BIN="$WORK_DIR/bin"

for binary in "${binaries[@]}"; do
  [[ -x "$SOURCE_BIN/$binary" ]] || die "expected binary is missing: $SOURCE_BIN/$binary"
  ln -sfn "$SOURCE_BIN/$binary" "$BIN_DIR/$binary"
done

log "Installed binaries into $BIN_DIR"
case ":$PATH:" in
  *":$BIN_DIR:"*) ;;
  *) log "Add this to your shell profile so commands are available:"
     printf '  export PATH="%s:$PATH"\n' "$BIN_DIR" ;;
esac
log "Quick help: $BIN_DIR/mr --help"

if [[ "$INSTALL_TAILNET" == "1" ]]; then
  # Checked before the config is rewritten: a missing tailscale must not leave binds on 0.0.0.0.
  command -v tailscale >/dev/null 2>&1 || die "tailscale is required with --tailnet. Install and run tailscale up first, then rerun installer.sh."
  if [[ -z "$RELAY_HOST" ]]; then RELAY_HOST="0.0.0.0"; fi
  if [[ -z "$CONTROL_HOST" ]]; then CONTROL_HOST="0.0.0.0"; fi
  CONFIG_FILE="$CONFIG_DIR/config.json"
  if [[ "$PRESERVE_CONFIG" == "0" && -f "$CONFIG_FILE" ]]; then
    mkdir -p "$INSTALL_DIR/config-backups"
    backup="$(mktemp -d "$INSTALL_DIR/config-backups/tailnet.XXXXXXXX")"
    cp -- "$CONFIG_FILE" "$backup/config.json"
    chmod 0600 "$backup/config.json"
    python3 - "$CONFIG_FILE" "$RELAY_HOST" "$CONTROL_HOST" <<'PY'
import json, os, sys, tempfile
path, relay_host, control_host = sys.argv[1], sys.argv[2], sys.argv[3]
with open(path) as config:
    cfg = json.load(config)
relay = cfg.setdefault('relay', {})
control = cfg.setdefault('control', {})
relay['host'] = relay_host
control['host'] = control_host
fd, tmp = tempfile.mkstemp(prefix='.config.', suffix='.tmp', dir=os.path.dirname(path))
try:
    with os.fdopen(fd, 'w') as f:
        json.dump(cfg, f, indent=2)
        f.write('\n')
        f.flush()
        os.fsync(f.fileno())
    os.replace(tmp, path)
finally:
    if os.path.exists(tmp):
        os.unlink(tmp)
PY
    log "Saved the previous config in $backup"
    log "Updated bind hosts in $CONFIG_FILE (relay.host=$RELAY_HOST; control.host=$CONTROL_HOST)"
  elif [[ "$PRESERVE_CONFIG" != "0" ]]; then
    log "Preserved existing config bind hosts (--preserve-config)."
  else
    log "No config exists yet; the defaults stay loopback. Create a client key, then rerun with --tailnet."
  fi

  TS_NAME="${TAILSCALE_NAME:-$(hostname -s 2>/dev/null || hostname)}"
  TS_DNS="$(tailscale status --json | python3 -c 'import json,sys; d=json.load(sys.stdin); print(d.get("Self",{}).get("DNSName","").rstrip("."))' 2>/dev/null || true)"
  if [[ -z "$TS_DNS" ]]; then TS_DNS="$TS_NAME"; fi
  TS_FQDN="$TS_DNS"

  # Port forms that exist on current tailscaled: `--http=<port>` publishes an HTTP route on the
  # tailnet DNS name; bare `--bg 443` publishes the relay over HTTPS at the apex.
  # A failed route is reported, not announced as configured.
  serve_ok=1
  tailscale serve --bg --http=20900 http://127.0.0.1:20900 >/dev/null 2>&1 || serve_ok=0
  tailscale serve --bg --http=20901 http://127.0.0.1:20901 >/dev/null 2>&1 || serve_ok=0
  tailscale serve --bg http://127.0.0.1:20900 >/dev/null 2>&1 || serve_ok=0
  if [[ "$serve_ok" == 1 ]]; then
    log "Tailscale Serve: https://$TS_FQDN/ -> http://127.0.0.1:20900; http://$TS_FQDN:20900/ -> http://127.0.0.1:20900; http://$TS_FQDN:20901/ -> http://127.0.0.1:20901"
  else
    log "WARNING: one or more Tailscale Serve routes could not be configured; check 'tailscale serve status' and rerun installer.sh."
  fi
fi

if [[ "$INSTALL_USER_SERVICES" == "1" ]]; then
  if [[ "$BIN_DIR" == *" "* || "$HOME" == *" "* ]]; then
    die "systemd unit paths cannot currently contain spaces; set MANAROUTER_BIN_DIR and HOME to whitespace-free paths"
  fi
  command -v systemctl >/dev/null 2>&1 || die "systemctl is required for --systemd-user"
  [[ "$WORK_DIR" != *" "* ]] || die "systemd WorkingDirectory cannot contain spaces; set MANAROUTER_INSTALL_DIR to a whitespace-free path"
  systemctl --user show-environment >/dev/null 2>&1 || die "systemd user manager is unavailable; run from a logged-in systemd session (or enable lingering with loginctl enable-linger ${USER:-$(id -un)})"
  UNIT_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
  mkdir -p "$UNIT_DIR" "$CONFIG_DIR" "$STATE_DIR"
  chmod 0700 "$CONFIG_DIR" "$STATE_DIR"
  # Both units order against the network and can start independently.
  cat >"$UNIT_DIR/manarouter-conductor.service" <<EOF
[Unit]
Description=Manarouter control plane and web panel
After=network.target
# See the relay unit for why the start limit is disabled.
StartLimitIntervalSec=0

[Service]
Type=simple
WorkingDirectory=$WORK_DIR
ExecStart=$BIN_DIR/manarouter-conductor
Restart=always
RestartSec=3
NoNewPrivileges=true
PrivateTmp=true
ProtectSystem=full
ProtectHome=read-only
ReadWritePaths=$CONFIG_DIR $STATE_DIR
Environment=MANAROUTER_CONFIG_DIR=$CONFIG_DIR
Environment=MANAROUTER_STATE_DIR=$STATE_DIR
Environment=PATH=$BIN_DIR:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

[Install]
WantedBy=default.target
EOF
  cat >"$UNIT_DIR/manarouter-relay.service" <<EOF
[Unit]
Description=Manarouter data plane relay
After=network.target
# Default systemd start limits are 5 starts in 10s, after which the unit is abandoned for
# good: a single bad config or a transient port clash would leave the router dead with no
# automatic recovery. A wide burst over a long window keeps crash-looping visible in the
# journal while still retrying indefinitely.
StartLimitIntervalSec=0

[Service]
Type=simple
WorkingDirectory=$WORK_DIR
ExecStart=$BIN_DIR/manarouter-relay
Restart=always
RestartSec=3
NoNewPrivileges=true
PrivateTmp=true
ProtectSystem=full
ProtectHome=read-only
ReadWritePaths=$CONFIG_DIR $STATE_DIR
Environment=MANAROUTER_CONFIG_DIR=$CONFIG_DIR
Environment=MANAROUTER_STATE_DIR=$STATE_DIR
Environment=PATH=$BIN_DIR:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

[Install]
WantedBy=default.target
EOF
  chmod 0644 "$UNIT_DIR/manarouter-conductor.service" "$UNIT_DIR/manarouter-relay.service"
  systemctl --user daemon-reload
  if [[ "$START_USER_SERVICES" == "1" ]]; then
    # Stop any instance still running so the fresh bind cannot collide with a stale process.
    systemctl --user stop manarouter-conductor.service manarouter-relay.service 2>/dev/null || true
    systemctl --user enable manarouter-conductor.service manarouter-relay.service
    systemctl --user restart manarouter-conductor.service manarouter-relay.service || systemctl --user start manarouter-conductor.service manarouter-relay.service
    log "Enabled and started Manarouter systemd user services (web panel + API relay)."
  else
    log "Systemd user units installed; not started (--no-start)."
  fi
  log "Status: systemctl --user status manarouter-conductor manarouter-relay"
  log "Logs: journalctl --user -u manarouter-conductor -u manarouter-relay -f"
else
  log "To install and start systemd user services, rerun with --systemd-user."
fi
log "Note: configure a provider and client key before sending requests."
