#!/usr/bin/env bash
# Deploy this checkout's `cargo dist` output to every machine (`agentgw update local`), after
# checking that it doesn't drop anything already running or already on main.
#
#   scripts/deploy.sh            # check, then run `agentgw update local`
#   scripts/deploy.sh --build    # build for every platform (`cargo dist`) first
#   scripts/deploy.sh --check    # check only
#   scripts/deploy.sh --force    # deploy even if commits would be dropped (says which)
#
# Run it as it is, from the checkout: no `timeout`, `env`, `export` or `cd` in front, and nothing
# joined with `&&` or `|`. The build and the time limits are in here, so the command stays one an
# agent's permission settings can allow by its first word.
#
# The checks are in preflight.sh (shared with release.sh): the build is this commit, it has
# everything on main and in the running build, and it doesn't start agents with --strict-mcp-config.
set -euo pipefail

check_only=0 force=0 build=0
for arg in "$@"; do
  case "$arg" in
    --build) build=1 ;;
    --check) check_only=1 ;;
    --force) force=1 ;;
    *) echo "unknown argument: $arg" >&2; exit 2 ;;
  esac
done

cd "$(git rev-parse --show-toplevel)"
bin="${AGENTGW_BIN:-$HOME/.local/bin/agentgw}"

if [ $build -eq 1 ]; then
  # Linking for macOS needs its SDK; where one is installed, use it unless SDKROOT says otherwise
  if [ -z "${SDKROOT:-}" ] && [ -d /opt/MacOSX11.3.sdk ]; then
    export SDKROOT=/opt/MacOSX11.3.sdk
  fi
  if ! timeout 900 cargo dist; then
    echo "build failed or took over 15 minutes — not deploying"; exit 1
  fi
fi

pre=""; [ $force -eq 0 ] || pre=--force
# shellcheck disable=SC2086  # $pre is one word or nothing
if ! scripts/preflight.sh $pre; then
  echo "not deploying"; exit 1
fi
[ $check_only -eq 0 ] || exit 0
exec timeout 600 "$bin" update local
