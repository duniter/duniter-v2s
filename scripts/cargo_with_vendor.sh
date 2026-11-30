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

# prepare_local_polkadot_sdk.sh creates a depth-1 bare mirror containing a
# `shallow` boundary file. When Cargo runs `git fetch` from a fresh non-shallow
# git DB into that mirror, Git rejects ref updates unless `--update-shallow` is
# passed, breaking unlocked/branch-based fetches (such as standalone patch
# crates) and emitting shallow-root rejection warnings on locked fetches.
if [[ -f "${SDK_MIRROR_ABS}/shallow" ]]; then
  REAL_GIT="${CARGO_WITH_VENDOR_REAL_GIT:-$(command -v git)}"
  export CARGO_WITH_VENDOR_REAL_GIT="$REAL_GIT"

  GIT_SHIM_DIR="$(mktemp -d "${TMPDIR:-/tmp}/cargo-git-shim.XXXXXX")"
  trap 'rm -rf "$GIT_SHIM_DIR"' EXIT

  printf '#!/usr/bin/env bash\nset -euo pipefail\nreal_git=%q\n' "$REAL_GIT" >"${GIT_SHIM_DIR}/git"
  cat >>"${GIT_SHIM_DIR}/git" <<'EOF'
args=("$@")
fetch_idx=-1
i=0
while (( i < ${#args[@]} )); do
  case "${args[$i]}" in
    -C|-c|--git-dir|--work-tree|--namespace|--config-env)
      i=$((i + 2))
      ;;
    --)
      break
      ;;
    -*)
      i=$((i + 1))
      ;;
    fetch)
      fetch_idx=$i
      break
      ;;
    *)
      break
      ;;
  esac
done

if (( fetch_idx >= 0 )); then
  has_update_shallow=0
  for (( j = fetch_idx + 1; j < ${#args[@]}; j++ )); do
    case "${args[$j]}" in
      --)
        break
        ;;
      --update-shallow)
        has_update_shallow=1
        break
        ;;
    esac
  done
  if (( has_update_shallow == 0 )); then
    if (( fetch_idx + 1 < ${#args[@]} )); then
      exec "$real_git" "${args[@]:0:fetch_idx+1}" --update-shallow "${args[@]:fetch_idx+1}"
    else
      exec "$real_git" "${args[@]:0:fetch_idx+1}" --update-shallow
    fi
  fi
fi

exec "$real_git" "$@"
EOF
  chmod +x "${GIT_SHIM_DIR}/git"
  export PATH="${GIT_SHIM_DIR}:${PATH}"

  status=0
  cargo "$@" || status=$?
  exit "$status"
fi

exec cargo "$@"
