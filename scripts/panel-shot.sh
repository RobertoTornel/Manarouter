#!/usr/bin/env bash
# Screenshot a panel route. Usage: ./scripts/panel-shot.sh <route> <out.png> [height]
set -euo pipefail
ROUTE="${1:?route, e.g. gpu-jobs}"
OUT="${2:?output png}"
HEIGHT="${3:-2400}"
CHROME=/home/mana/.cache/puppeteer/chrome/linux-157.0.8103.50/chrome-linux64/chrome
BASE="${PANEL_BASE:-http://127.0.0.1:20901}"
"$CHROME" --headless=new --disable-gpu --no-sandbox --hide-scrollbars \
  --window-size=1440,"$HEIGHT" --virtual-time-budget=6000 \
  --screenshot="$OUT" "$BASE/#/$ROUTE" >/dev/null 2>&1
echo "$OUT $(stat -c%s "$OUT") bytes"
