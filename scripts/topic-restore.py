"""Put every channel's topic and purpose back as they were before the gateway first wrote them.

Usage: topic-restore.py plan <out.json>    write what each channel goes back to, from the gateway's
                                           channel-topics.json (nothing is changed in Slack)
       topic-restore.py apply <plan.json>  set each topic and purpose that differs; delete the
                                           "set the channel topic" notice each causes
       topic-restore.py check <plan.json>  read every channel back and say which differ

The Leads' and the CoS's channels go back to the text the Owner wrote by hand (the gateway's
`kept`), without the line after it; their purposes are left as they are (the Owner emptied them).
Every other channel goes back to `before_topic`; its purpose to `before_purpose` where the gateway
emptied it (or a test rewrote it). Prints no secrets."""
import json, pathlib, sys, time, urllib.parse, urllib.request

STATE = pathlib.Path.home() / ".local/state/agentgw"
TOKEN = next(l.split("=", 1)[1].strip().strip('"') for l in (STATE / ".env").read_text().splitlines() if l.startswith("SLACK_BOT_TOKEN="))
# The six whose topic the Owner rewrote by hand at 18:53 JST
OWNERS = {"C0CG6UJ578U", "C0CN085G4VA", "C0CGJ8WKKLL", "C0CGEMGAVH8", "C0CMWMSJND8", "C0CMFSU0J23"}
# The test channel whose purpose a test rewrote
TESTED = {"C0CL0D1UL78"}


def call(method, **params):
    data = urllib.parse.urlencode(params).encode()
    req = urllib.request.Request(f"https://slack.com/api/{method}", data=data, headers={"Authorization": f"Bearer {TOKEN}"})
    return json.load(urllib.request.urlopen(req))


def now(ch):
    c = call("conversations.info", channel=ch).get("channel", {})
    return c.get("name"), c.get("topic", {}).get("value", ""), c.get("purpose", {}).get("value", "")


mode, path = sys.argv[1], pathlib.Path(sys.argv[2])
if mode == "plan":
    book = json.loads((STATE / "channel-topics.json").read_text())["channels"]
    plan = []
    for ch, e in book.items():
        name, topic, purpose = now(ch)
        if ch in OWNERS:
            to_topic, to_purpose = e.get("kept", ""), purpose
        else:
            to_topic = e.get("before_topic", "")
            to_purpose = e.get("before_purpose", "") if ("emptied_purpose" in e or ch in TESTED) else purpose
        plan.append({"id": ch, "name": name, "topic_now": topic, "topic": to_topic, "purpose_now": purpose, "purpose": to_purpose})
    plan.sort(key=lambda p: p["name"] or "")
    path.write_text(json.dumps(plan, ensure_ascii=False, indent=1) + "\n")
    print("planned", len(plan), "channels to", path)
elif mode == "apply":
    for p in json.loads(path.read_text()):
        ch = p["id"]
        _, topic, purpose = now(ch)
        if topic != p["topic"]:
            r = call("conversations.setTopic", channel=ch, topic=p["topic"])
            print(p["name"], "topic", r.get("ok"), r.get("error"))
            time.sleep(1.5)
            for m in call("conversations.history", channel=ch, limit=5).get("messages", []):
                if m.get("subtype") == "channel_topic":
                    d = call("chat.delete", channel=ch, ts=m["ts"])
                    print(p["name"], "  deleted the topic notice", d.get("ok"), d.get("error"))
                    break
        if purpose != p["purpose"]:
            r = call("conversations.setPurpose", channel=ch, purpose=p["purpose"])
            print(p["name"], "purpose", r.get("ok"), r.get("error"))
        time.sleep(1)
    print("applied", time.strftime("%H:%M:%S"))
elif mode == "check":
    bad = 0
    for p in json.loads(path.read_text()):
        _, topic, purpose = now(p["id"])
        same = topic == p["topic"] and purpose == p["purpose"]
        bad += not same
        print("same     " if same else "DIFFERENT", p["name"])
        if not same:
            print("   topic   now:", json.dumps(topic, ensure_ascii=False), " want:", json.dumps(p["topic"], ensure_ascii=False))
            print("   purpose now:", json.dumps(purpose, ensure_ascii=False), " want:", json.dumps(p["purpose"], ensure_ascii=False))
    print(len(json.loads(path.read_text())) - bad, "same,", bad, "different", time.strftime("%H:%M:%S"))
