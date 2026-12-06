#!/usr/bin/env bash
# Run cargo test without the environment an agentgw agent runs in: every AGENTGW_* variable and TZ
# are dropped, so tests that read settings from the environment do not pick up live values.
# Extra arguments go to cargo test (e.g. `scripts/test-clean.sh --lib perm_class`).
set -euo pipefail
cd "$(dirname "$0")/.."
unset TZ
for v in $(compgen -e); do
  case "$v" in AGENTGW_*) unset "$v" ;; esac
done
exec cargo test "$@"
