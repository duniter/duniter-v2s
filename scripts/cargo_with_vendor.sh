#!/usr/bin/env bash
set -euo pipefail

SDK_MIRROR_DIR="${SDK_MIRROR_DIR:-duniter-polkadot-sdk.git}"

if [[ -f "local-sdk.env" ]]; then
  # shellcheck disable=SC1091
  source local-sdk.env
fi

if [[ ! -d "$SDK_MIRROR_DIR" ]]; then
  echo "Missing local SDK mirror '$SDK_MIRROR_DIR'. Run the sdk_resolve CI job first." >&2
  exit 1
fi

SDK_MIRROR_ABS="$(cd "$SDK_MIRROR_DIR" && pwd)"
SDK_FILE_URL="file://${SDK_MIRROR_ABS}"

SDK_PATTERNS=(
  "https://github.com/duniter/duniter-polkadot-sdk.git"
  "https://github.com/duniter/duniter-polkadot-sdk"
  "git@github.com:duniter/duniter-polkadot-sdk.git"
  "git@github.com:duniter/duniter-polkadot-sdk"
  "ssh://git@github.com/duniter/duniter-polkadot-sdk.git"
  "ssh://git@github.com/duniter/duniter-polkadot-sdk"
)
SDK_PATTERN_REGEX='^(https://github\.com/|git@github\.com:|ssh://git@github\.com/)duniter/duniter-polkadot-sdk(\.git)?$'

# Remove stale local file:// mirror rewrites for the SDK so repeated calls or
# worktree switches do not leave conflicting or duplicate insteadOf entries.
while IFS= read -r key; do
  [[ -n "$key" ]] || continue
  git config --global --unset-all "$key" "$SDK_PATTERN_REGEX" 2>/dev/null || true
done < <(
  git config --global --name-only --get-regexp '^url\.file://.*\.insteadof$' "$SDK_PATTERN_REGEX" 2>/dev/null \
    | sort -u || true
)

for pattern in "${SDK_PATTERNS[@]}"; do
  git config --global --add "url.${SDK_FILE_URL}.insteadOf" "$pattern"
done

export CARGO_NET_GIT_FETCH_WITH_CLI=true

exec cargo "$@"
