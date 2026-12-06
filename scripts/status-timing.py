"""Time the pieces the `status` command waits on, on the machine it runs on.

Read-only and needs no secret: lists tmux windows, reads threads.json and /proc, and times the
round trip to Slack with `api.test` (a method that takes no token).

  python3 scripts/status-timing.py
"""
import json, os, pathlib, subprocess, time, urllib.request

state = pathlib.Path.home() / ".local/state/agentgw"


def timed(label, f, n=1):
    t = time.monotonic()
    out = None
    for _ in range(n):
        out = f()
    ms = (time.monotonic() - t) * 1000
    print(f"{label}: {ms:.0f} ms" + (f" ({ms / n:.1f} ms each, {n} times)" if n > 1 else ""))
    return out


# 1. The records the handler walks, and how many hold a session (one tmux call each today)
entries = json.loads((state / "threads.json").read_text())
with_session = [ts for ts, e in entries.items() if isinstance(e, dict) and e.get("session_id")]
print(f"records: {len(entries)}, with a session: {len(with_session)}")

# 2. tmux list-windows, as the handler calls it
lw = ["tmux", "list-windows", "-t", "agentgw-workers", "-F", "#{window_id} #{pane_pid} #{pane_current_command} #{window_name}"]
rows = timed("tmux list-windows x50", lambda: subprocess.run(lw, capture_output=True, text=True).stdout, n=50)
print(f"windows now: {len(rows.splitlines())}")


# 3. Memory: every process's stat and smaps_rollup, as src/memory.rs reads them
def scan():
    n = 0
    for p in os.listdir("/proc"):
        if not p.isdigit():
            continue
        try:
            open(f"/proc/{p}/stat").read()
            open(f"/proc/{p}/smaps_rollup").read()
            n += 1
        except OSError:
            pass
    return n


procs = timed("memory scan", scan)
print(f"processes read: {procs}")

# 4. One round trip to Slack's Web API (no token)
timed("slack api.test x10", lambda: urllib.request.urlopen("https://slack.com/api/api.test", timeout=20).read(), n=10)
