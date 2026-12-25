# Watches over one restart of the service on macOS, from outside it.
#   $1 pid stepping down (or -)     $2 launchd target (gui/<uid>/<label>)   $3 gui/<uid>
#   $4 plist   $5 log file         $6 seconds between looks
#
# launchd remembers a requirement on the signature of the program it loaded. After the file is
# replaced it normally updates that by itself; when it doesn't, it refuses to start the new file
# ("spawn failed", exit 78, "needs LWCR update") and never recovers, and `kickstart` doesn't help.
# Only taking the job out and loading it again does. Nothing of agentgw can run then, hence sh.
waited=0
while [ "$1" != - ] && kill -0 "$1" 2>/dev/null; do
  waited=$((waited + 1))
  [ "$waited" -gt 120 ] && exit 0
  sleep 1
done

looks=0
while [ "$looks" -lt 6 ]; do
  looks=$((looks + 1))
  sleep "$6"
  now=$(launchctl print "$2" 2>/dev/null) || exit 0   # taken out on purpose
  # A job that runs is left alone, whatever else it says
  echo "$now" | grep -Eq '^[[:space:]]*pid = [0-9]+' && exit 0
  echo "$now" | grep -Eq 'job state = spawn failed|needs LWCR update' || continue
  echo "$(date -u +%Y-%m-%dT%H:%M:%SZ) launchd refuses to start agentgw; loading the service again" >>"$5"
  echo "$now" | grep -E 'state =|last exit|properties =' >>"$5"
  launchctl bootout "$2" >>"$5" 2>&1
  tries=0
  while [ "$tries" -lt 10 ]; do
    tries=$((tries + 1))
    sleep "$6"
    launchctl bootstrap "$3" "$4" >>"$5" 2>&1 && exit 0
    launchctl print "$2" >/dev/null 2>&1 && exit 0
  done
  exit 1
done
