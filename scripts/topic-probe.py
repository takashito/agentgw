"""Probe a channel's topic and purpose with the bot token.

Usage: topic-probe.py <channel> info | set <topic> | all | delete <ts> | post <file> [thread_ts]
       | post-md <file> [thread_ts]   (as a Markdown block, the way the gateway posts a table)
       | rows <ts> <thread_ts>   (read a post back: its blocks, a table's rows)
       | link <ts>...   (each message's link, as `status` asks for it)
       | wait <text> [seconds]   (until the topic contains the text)
       | backup | report | save <file>   (the channel argument is ignored: any value)
`set` also deletes the "set the channel topic" notice it causes. Prints no secrets."""
import json, sys, time, urllib.parse, urllib.request, pathlib

env = pathlib.Path.home() / ".local/state/agentgw/.env"
TOKEN = next(l.split("=", 1)[1].strip().strip('"') for l in env.read_text().splitlines() if l.startswith("SLACK_BOT_TOKEN="))
CH = sys.argv[1]
mode = sys.argv[2]


def call(method, **params):
    data = urllib.parse.urlencode(params).encode()
    req = urllib.request.Request(f"https://slack.com/api/{method}", data=data, headers={"Authorization": f"Bearer {TOKEN}"})
    return json.load(urllib.request.urlopen(req))


def last(n=3):
    h = call("conversations.history", channel=CH, limit=n)
    return [(m.get("ts"), m.get("subtype"), m.get("user"), m.get("bot_id"), (m.get("text") or "")[:120]) for m in h.get("messages", [])]


if mode == "info":
    i = call("conversations.info", channel=CH)
    c = i.get("channel", {})
    print(json.dumps({"ok": i.get("ok"), "error": i.get("error"), "name": c.get("name"), "is_member": c.get("is_member"),
                      "topic": c.get("topic", {}).get("value"), "purpose": c.get("purpose", {}).get("value")}, ensure_ascii=False))
    print(last())
elif mode == "set":
    topic = sys.argv[3]
    r = call("conversations.setTopic", channel=CH, topic=topic)
    print("setTopic", r.get("ok"), r.get("error"))
    time.sleep(2)
    msgs = last()
    print(msgs)
    for ts, sub, *_ in msgs:
        if sub == "channel_topic":
            d = call("chat.delete", channel=CH, ts=ts)
            print("delete", ts, d.get("ok"), d.get("error"))
            break
    time.sleep(2)
    print(last())
elif mode == "all":
    cur = None
    out = []
    while True:
        p = {"types": "public_channel,private_channel", "limit": 200, "exclude_archived": "true"}
        if cur: p["cursor"] = cur
        r = call("users.conversations", **p)
        for c in r.get("channels", []):
            i = call("conversations.info", channel=c["id"]).get("channel", {})
            out.append({"id": c["id"], "name": i.get("name"), "topic": i.get("topic", {}).get("value"), "purpose": i.get("purpose", {}).get("value")})
        cur = r.get("response_metadata", {}).get("next_cursor")
        if not cur: break
    print(json.dumps(out, ensure_ascii=False, indent=1))
elif mode == "post":
    # Post a file's text the way a command's answer is posted (mrkdwn, links not unfurled)
    text = pathlib.Path(sys.argv[3]).read_text()
    kw = {"thread_ts": sys.argv[4]} if len(sys.argv) > 4 else {}
    r = call("chat.postMessage", channel=CH, text=text, unfurl_links="false", unfurl_media="false", **kw)
    print("post", r.get("ok"), r.get("error"), r.get("ts"))
    if r.get("ok"):
        print(call("chat.getPermalink", channel=CH, message_ts=r["ts"]).get("permalink"))
elif mode == "rows":
    # Read a post back (rows <ts> <thread_ts>): its blocks, and for a table its row count and the
    # last row's text
    r = call("conversations.replies", channel=CH, ts=sys.argv[4], limit=50)
    m = next((m for m in r.get("messages", []) if m.get("ts") == sys.argv[3]), {})
    for b in m.get("blocks", []):
        if b.get("type") == "table":
            rows = b.get("rows", [])
            def cell(c):
                out = []
                for e in c.get("elements", []):
                    for x in e.get("elements", []):
                        out.append(x.get("text") or ("#" + x["channel_id"] if "channel_id" in x else ":" + x.get("name", "") + ":"))
                return "".join(out)
            print("table:", len(rows), "rows (with the header),", len(rows[0]) if rows else 0, "columns")
            # Every row, the padding spaces Slack kept shown as · (U+2007) and ° (U+00A0)
            for row in rows:
                print(" | ".join(cell(c).replace(" ", "·").replace(" ", "°") for c in row))
            kept = sum(cell(c).count(" ") + cell(c).count(" ") for row in rows for c in row)
            print("padding spaces kept:", kept)
            print("last row:", " | ".join(cell(c) for c in rows[-1]))
            print("longest cell:", max((len(cell(c)) for row in rows for c in row), default=0), "characters")
        elif b.get("type") == "rich_text":
            # The text as Slack keeps it, a code block between ``` lines
            for e in b.get("elements", []):
                text = "".join(x.get("text", "") for x in e.get("elements", []))
                print("```\n" + text + "\n```" if e.get("type") == "rich_text_preformatted" else text)
        else:
            print(b.get("type"))
elif mode == "post-md":
    # Post a file's text as standard Markdown (Slack's `markdown` block), the way the gateway posts
    # a table; then read the post back and show its blocks as Slack keeps them
    text = pathlib.Path(sys.argv[3]).read_text()
    kw = {"thread_ts": sys.argv[4]} if len(sys.argv) > 4 else {}
    r = call("chat.postMessage", channel=CH, text=text, blocks=json.dumps([{"type": "markdown", "text": text}]), **kw)
    print("post", r.get("ok"), r.get("error"), r.get("ts"), len(text), "characters")
    if r.get("ok"):
        kept = r.get("message", {}).get("blocks", [])
        print("blocks as kept:", [b.get("type") for b in kept])
        print(json.dumps(kept, ensure_ascii=False)[:1500])
    if r.get("ok"):
        print(call("chat.getPermalink", channel=CH, message_ts=r["ts"]).get("permalink"))
elif mode == "wait":
    # Wait until the topic contains the text, at most the given seconds; then show the channel
    want, limit = sys.argv[3], float(sys.argv[4]) if len(sys.argv) > 4 else 300
    end = time.time() + limit
    while True:
        topic = call("conversations.info", channel=CH).get("channel", {}).get("topic", {}).get("value") or ""
        if want in topic or time.time() >= end:
            break
        time.sleep(15)
    print("found" if want in topic else "not found", time.strftime("%H:%M:%S"))
    i = call("conversations.info", channel=CH).get("channel", {})
    print(json.dumps({"topic": i.get("topic", {}).get("value"), "purpose": i.get("purpose", {}).get("value")}, ensure_ascii=False))
    print(last())
elif mode == "backup":
    # Which channels the gateway's channel-topics.json holds the old topic of, and which it has written
    book = json.loads((env.parent / "channel-topics.json").read_text()).get("channels", {})
    for k, v in book.items():
        print(k, "before" if "before_topic" in v else "-", "written" if v.get("written") else "")
elif mode in ("report", "save"):
    # Every channel: topic, purpose, and the "set the channel topic/description" notices among the
    # last 10 messages. The channel argument is not used. `save <file>` writes it to the file
    # instead (a copy to put back from)
    cur, out = None, []
    while True:
        p = {"types": "public_channel,private_channel", "limit": 200, "exclude_archived": "true"}
        if cur: p["cursor"] = cur
        r = call("users.conversations", **p)
        for c in r.get("channels", []):
            i = call("conversations.info", channel=c["id"]).get("channel", {})
            h = call("conversations.history", channel=c["id"], limit=10).get("messages", [])
            notices = [m.get("subtype") for m in h if m.get("subtype") in ("channel_topic", "channel_purpose")]
            out.append({"id": c["id"], "name": i.get("name"), "topic": i.get("topic", {}).get("value"),
                        "purpose": i.get("purpose", {}).get("value"), "notices": notices})
        cur = r.get("response_metadata", {}).get("next_cursor")
        if not cur: break
    text = json.dumps(sorted(out, key=lambda c: c["name"] or ""), ensure_ascii=False, indent=1)
    if mode == "save":
        pathlib.Path(sys.argv[3]).write_text(text + "\n")
        print("saved", len(out), "channels to", sys.argv[3], time.strftime("%H:%M:%S"))
    else:
        print(text)
elif mode == "link":
    # Ask Slack for each message's link, as `status` does: ok and the link, or the error
    for ts in sys.argv[3:]:
        r = call("chat.getPermalink", channel=CH, message_ts=ts)
        print(CH, ts, r.get("ok"), r.get("permalink") or r.get("error"))
elif mode == "delete":
    d = call("chat.delete", channel=CH, ts=sys.argv[3])
    print("delete", sys.argv[3], d.get("ok"), d.get("error"))
    time.sleep(2)
    print(last())
