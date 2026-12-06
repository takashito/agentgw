"""Build the `channel` answer as Slack tables (7 rows a table, 3 tables) for a test post, with and
without padding each cell to a shared column width with figure spaces (U+2007), which Slack may
keep where it drops ordinary trailing spaces.

Usage: table-pad-probe.py <channels-en.txt> <channel-list-input.json> <out-dir>
Reads the rows from the fixed-width answer and the channel ids from the input; writes
<out-dir>/tables-plain.md and <out-dir>/tables-padded.md."""
import json, pathlib, sys

PAD = " "
text, ids_file, out = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2]), pathlib.Path(sys.argv[3])
ids = {c["name"]: c["id"] for c in json.loads(ids_file.read_text())}
lines = text.read_text().splitlines()
head = lines[0]
body = [l for l in lines[2:] if l and not l.startswith("```")]
header = ["Channel", "Machine", "Account", "Active Session", "Path"]
rows = []
for l in body[1:]:
    # The fixed-width columns: channel, machine, account, active, path (split on 2+ spaces)
    parts = [p for p in l.split("  ") if p.strip()]
    name, machine, account, active = (p.strip() for p in parts[:4])
    path = "  ".join(parts[4:]).strip()
    dot = "🔴" if active == "offline" else "🟢"
    rows.append({"shown": [name, f"{dot} {machine}", account, active, path],
                 "cell": [f"<#{ids[name[1:]]}>", f"{dot} {machine}", account, active, f"`{path}`"]})
# The width of a column is the longest text people see in it (a link shows as #name)
widths = [max([len(header[i])] + [len(r["shown"][i]) for r in rows]) for i in range(5)]


def table(chunk, padded):
    def pad(cell, shown, i):
        return cell + PAD * (widths[i] - len(shown)) if padded else cell
    out = ["| " + " | ".join(pad(h, h, i) for i, h in enumerate(header)) + " |", "|" + "---|" * 5]
    for r in chunk:
        out.append("| " + " | ".join(pad(c, s, i) for i, (c, s) in enumerate(zip(r["cell"], r["shown"]))) + " |")
    return "\n".join(out)


for name, padded in (("plain", False), ("padded", True)):
    tables = [table(rows[i:i + 7], padded) for i in range(0, len(rows), 7)]
    (out / f"tables-{name}.md").write_text(head + "\n\n" + "\n\n".join(tables) + "\n")
    print(name, len(rows), "rows in", len(tables), "tables, widths", widths)
