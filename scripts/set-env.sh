#!/usr/bin/env bash
# Set one key in agentgw's .env, leaving every other line as it is and showing none of them.
#
#   scripts/set-env.sh <KEY> <value>
#
# Prints only the key and its new value. The line it replaced is appended to `env-changes.log`
# next to the .env (mode 600), so the change can be put back by hand. Run it plainly — nothing in
# front, no `&&` or `|` — so it needs no extra permission prompt.
set -euo pipefail

key=${1:?usage: scripts/set-env.sh <KEY> <value>}
value=${2?usage: scripts/set-env.sh <KEY> <value>}
[[ $key =~ ^[A-Z][A-Z0-9_]*$ ]] || { echo "not a key name: $key" >&2; exit 2; }
[[ $value != *$'\n'* ]] || { echo "the value must be one line" >&2; exit 2; }

dir=${3:-${AGENTGW_STATE_DIR:-$HOME/.local/state/agentgw}}   # a third argument names another state folder (for a try)
env="$dir/.env"
[[ -f $env ]] || { echo "no $env" >&2; exit 1; }

tmp=$(mktemp "$dir/.env.XXXXXX")
chmod 600 "$tmp"
old=""
found=0
while IFS= read -r line || [[ -n $line ]]; do
  if [[ $found == 0 && $line == "$key="* ]]; then
    old=$line
    found=1
    printf '%s=%s\n' "$key" "$value" >>"$tmp"
  else
    printf '%s\n' "$line" >>"$tmp"
  fi
done <"$env"
[[ $found == 1 ]] || printf '%s=%s\n' "$key" "$value" >>"$tmp"

log="$dir/env-changes.log"
touch "$log"
chmod 600 "$log"
printf '%s %s was: %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$key" "${old:-(not set)}" >>"$log"
mv "$tmp" "$env"

echo "$key=$value"
echo "(the line it replaced is in $log)"
