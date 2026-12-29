#!/usr/bin/env bash

set -euo pipefail

cd "$(dirname "$0")/.."

ALLOWLIST=(

  "app_EMoamEEZ73f0CkXaXp7hrann"
  "Iv1.b507a08c87ecfe98"
  "01ab8ac9400c4e429b23"
  "9d1c250a-e61b-44d9-88ed-5944d1962f5e"
)

PREFIX_TOKEN='(sk-[A-Za-z0-9_-]{17,}|sk-ant-[A-Za-z0-9_-]{17,}|sk_[A-Za-z0-9_-]{17,}|ghp_[A-Za-z0-9]{20,}|gho_[A-Za-z0-9]{20,}|ghu_[A-Za-z0-9]{20,}|ghs_[A-Za-z0-9]{20,}|ghr_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|xoxb-[A-Za-z0-9-]{20,}|xoxp-[A-Za-z0-9-]{20,}|AIza[A-Za-z0-9_-]{30,}|ya29\.[A-Za-z0-9_-]{20,}|glpat-[A-Za-z0-9_-]{15,}|hf_[A-Za-z0-9]{30,}|gsk_[A-Za-z0-9]{40,}|pplx-[A-Za-z0-9]{30,}|xai-[A-Za-z0-9]{40,}|GOCSPX-[A-Za-z0-9_-]{20,}|AKIA[0-9A-Z]{16}|ASIA[0-9A-Z]{16}|-----BEGIN [A-Z ]*PRIVATE KEY[A-Z ]*-----[[:space:]]*$)'

PREFIX_PATTERN="(^|[^A-Za-z0-9_-])${PREFIX_TOKEN}"

JWT_PATTERN='ey[A-Za-z0-9_-]{8,}\.ey[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}'

EXCLUDE_PATHS=(
  '.research/'
  'target/'
  '.git/'
  'node_modules/'
  'plan.md'
)

if [ "$#" -gt 0 ]; then
  FILES=("$@")
else
  FILES=()
  while IFS= read -r f; do
    FILES+=("$f")
  done < <(git ls-files 2>/dev/null || find . -type f -not -path './.git/*')
fi

if [ "${#FILES[@]}" -eq 0 ]; then
  echo "check-secrets: no files to scan"
  exit 0
fi

is_excluded() {
  local f="/$1" ex
  for ex in "${EXCLUDE_PATHS[@]}"; do
    ex="${ex%/}"
    case "$f" in
      */"$ex"|*/"$ex"/*) return 0 ;;
    esac
  done
  return 1
}

is_allowlisted() {
  local line="$1"
  for ok in "${ALLOWLIST[@]}"; do
    case "$line" in
      *"$ok"*) return 0 ;;
    esac
  done
  return 1
}

has_nul_byte() {
  ! LC_ALL=C tr -d '\000' <"$1" | LC_ALL=C cmp -s - -- "$1"
}

findings=0
scanned=0

for f in "${FILES[@]}"; do
  [ -f "$f" ] || continue
  is_excluded "$f" && continue
  if has_nul_byte "$f"; then
    continue
  fi
  scanned=$((scanned + 1))

  while IFS= read -r match; do
    [ -n "$match" ] || continue
    lineno="${match%%:*}"
    line="${match#*:}"

    case "$line" in
      *"secret-scan: allow"*) continue ;;
    esac
    if is_allowlisted "$line"; then
      rest="$line"
      for published in "${ALLOWLIST[@]}"; do
        rest="${rest//"$published"/}"
      done
      printf '%s\n' "$rest" | grep -qE "(${PREFIX_PATTERN}|${JWT_PATTERN})" || continue
    fi

    echo "  ${f}:${lineno}"
    echo "      $(printf '%s' "$line" | sed -E "s/(${PREFIX_TOKEN}|${JWT_PATTERN})/<redacted>/g" | cut -c1-160)"
    findings=$((findings + 1))
  done < <(grep -nEo ".*(${PREFIX_PATTERN}|${JWT_PATTERN}).*" -- "$f" 2>/dev/null || true)
done

echo "check-secrets: scanned ${scanned} file(s)"

if [ "$findings" -gt 0 ]; then
  cat >&2 <<EOF

FAIL: ${findings} credential-shaped string(s) found.

If the value is a real credential, remove it, rotate it, and purge it from history — a
force-push alone does not remove it from anyone who already cloned.
If it is a fixture, append the comment marker 'secret-scan: allow' to the line.
If it is a published constant, add it to ALLOWLIST in scripts/check-secrets.sh with a source.
EOF
  exit 1
fi

echo "check-secrets: OK"
