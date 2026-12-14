#!/usr/bin/env bash
# Cargo runs every program it builds through this (`runner` in .cargo/config.toml).
#
# Tests make their folders under the system temp folder, and one full run leaves hundreds of them.
# So each test program gets a temp folder of its own, removed as a whole when it ends — passed,
# failed, crashed or interrupted. A test needs no cleanup of its own for this to hold, and two runs
# at once can't touch each other's files. `cargo run` goes straight through.
set -uo pipefail

case "$1" in
  */deps/*) ;;
  *) exec "$@" ;;
esac

base="${TMPDIR:-/tmp}"
base="${base%/}"

# What is left is a run this script did not outlive (kill -9, a power cut). The next run takes it
# away: only folders with this name, whose process is gone, and untouched for an hour — a process
# id can't be seen from another container sharing the same /tmp.
while IFS= read -r old; do
  pid="${old##*/agentgw-test.}"
  kill -0 "${pid%%.*}" 2>/dev/null || rm -rf -- "$old"
done < <(find "$base/" -mindepth 1 -maxdepth 1 -type d -user "$(id -u)" \
  -name 'agentgw-test.[0-9]*.*' -mmin +60 2>/dev/null)

# The name stays short: a tmux socket inside it has about 100 bytes for its whole path
own="$(mktemp -d "$base/agentgw-test.$$.XXXXXX")" || exit 1
trap 'rm -rf -- "$own"' EXIT
# Ctrl-C and `timeout` reach the test program too. Wait for it to end, then clean up
trap : INT TERM HUP

TMPDIR="$own" "$@"
