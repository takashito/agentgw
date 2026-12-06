//! Watched relay: **while the Owner is following a thread, the agent there hears within minutes what
//! moved anywhere below it** — in the asks it made, and in the asks those made in turn.
//!
//! Without it, much of what happens below never wakes the agent at the top: a progress report wakes
//! nobody (`reply_kinds`), a step of the plan and a stop go only to the thread that asked (one level
//! up), and the progress copy is posted only in that thread. With two levels (the top asks a lead, the
//! lead asks a repo), the work the Owner is waiting for could be done for a quarter of an hour before
//! the top heard of it.
//!
//! What counts, from any asked thread whose top is followed: a reply (progress report, question,
//! result, a person needed), a step of the plan, a turn ended without a reply, a stop with no
//! movement, a permission prompt. Each is queued for the top of its chain; **what already reaches the
//! top on its own** (an ask the top made itself answering, or telling a step or a stop it is told of
//! anyway) **is not queued again**.
//!
//! **Followed** = the Owner posted in the top thread within `AGENTGW_LIST_NUDGE_OWNER_MINUTES`
//! (default 30) — the same test as the list nudges (`nudges.rs`), from the same record. A thread the
//! Owner is not following queues nothing, so the agent there is woken no more than before.
//!
//! The queue is sent as one notice, for the agent only (nothing is posted in the thread): once the
//! first line has waited [`BATCH_MS`] (a burst arrives as one), and at most once per [`GAP_MS`] per
//! thread. Sent from the gateway's one-minute round, so a line reaches the top within about three
//! minutes. The queue is kept in memory: a restart drops what was not sent yet.
//!
//! Switched by `AGENTGW_WATCHED_RELAY` in the gateway's `.env`: `off` (the default), `observe` (what
//! would be sent goes to the log and `watched-relay.jsonl` only), `on`. Read at each event and round.

use super::*;
use crate::bridge::gateway::perms::LeadMode as WatchMode;
use crate::bridge::state::AskState;

const MODE_KEY: [&str; 1] = ["AGENTGW_WATCHED_RELAY"];
const LOG_FILE: &str = "watched-relay.jsonl";
/// The first line queued waits this long, so a burst (a reply and the step that came with it) goes as one.
pub const BATCH_MS: u64 = 30_000;
/// One notice per thread at most this often.
pub const GAP_MS: u64 = 120_000;
/// Longer excerpts are cut: the agent reads the rest with `thread_activity` if it needs it.
const EXCERPT_CHARS: usize = 300;

/// One thing that moved below a followed thread.
#[derive(Clone, Debug, PartialEq)]
pub struct Moved {
    pub at_ms: u64,
    pub channel: String,
    pub thread_ts: String,
    /// The channel of the thread that asked it.
    pub asked_by: String,
    /// The line for the agent, without the time and the place.
    pub what: String,
}

#[derive(Default)]
pub struct WatchedBook {
    /// The top thread → what is waiting to be sent there.
    pub pending: HashMap<(String, String), Vec<Moved>>,
    /// The top thread → when it was last sent a notice.
    sent: HashMap<(String, String), u64>,
}

/// Whether the queue whose first line came at `first_ms` goes now: it has waited [`BATCH_MS`], and
/// the last notice to the same thread was [`GAP_MS`] ago or more.
pub fn ready(now: u64, first_ms: u64, last_sent: Option<u64>) -> bool {
    now.saturating_sub(first_ms) >= BATCH_MS && last_sent.is_none_or(|l| now.saturating_sub(l) >= GAP_MS)
}

/// The top of the chain above `channel`/`thread` and the thread that asked it, following only
/// exchanges still open. `None` when nobody asked it (it is a top itself) or its exchange is over.
pub fn chain_of(rows: &HashMap<String, (String, crate::bridge::state::AskedFrom)>, channel: &str, thread: &str) -> Option<((String, String), (String, String))> {
    let asker = rows
        .get(thread)
        .filter(|(c, r)| c == channel && r.state == AskState::Approved && !r.origin_closed)
        .map(|(_, r)| (r.channel.clone(), r.thread_ts.clone()))?;
    let top = crate::bridge::asks::notify_targets(rows, channel, thread)
        .into_iter()
        .find(|t| t.mention_owner)
        .map(|t| (t.channel, t.thread_ts))
        .unwrap_or_else(|| asker.clone());
    Some((top, asker))
}

/// What an asked thread's reply says, for the line: `outcome` and `kind` as on the wire.
pub fn reply_line(outcome: &str, kind: &str, needs_human: bool, text: &str) -> Option<String> {
    let said = excerpt(text);
    if needs_human {
        return Some(format!("needs a person: {said}"));
    }
    match (outcome, kind) {
        ("reply", "progress") => Some(format!("progress report: {said}")),
        ("reply", "question") => Some(format!("asked the thread above it a question: {said}")),
        ("reply", _) => Some(format!("replied with its result: {said}")),
        _ => None,
    }
}

/// A step of the plan (`text` = the report as JSON), for the line.
pub fn plan_line(text: &str) -> Option<String> {
    let r: serde_json::Value = serde_json::from_str(text).ok()?;
    let finished: Vec<&str> = r["finished"].as_array().map(|a| a.iter().filter_map(|v| v.as_str()).collect()).unwrap_or_default();
    let (done, total) = (r["done"].as_u64().unwrap_or(0), r["total"].as_u64().unwrap_or(0));
    if finished.is_empty() {
        return Some(format!("set or changed its plan ({done}/{total} done)"));
    }
    Some(format!("finished a step of its plan ({done}/{total} done): {}", excerpt(&finished.join("; "))))
}

fn excerpt(text: &str) -> String {
    let flat = crate::bridge::activity::redact(&text.split_whitespace().collect::<Vec<_>>().join(" "));
    let cut: String = flat.chars().take(EXCERPT_CHARS).collect();
    if cut.chars().count() < flat.chars().count() { format!("{cut}…") } else { cut }
}

/// A time for the agent, in the Owner's zone, to the minute (`02:14 +09:00`).
fn clock(ms: u64) -> String {
    let s = crate::clock::iso8601_shown(ms);
    match (s.get(11..16), s.get(23..)) {
        (Some(t), Some(z)) => format!("{t} {z}"),
        _ => s,
    }
}

impl Fleet {
    fn watched_mode(&self) -> WatchMode {
        WatchMode::of(self.setting(&MODE_KEY).as_deref())
    }

    fn watched_book(&self) -> std::sync::MutexGuard<'_, WatchedBook> {
        self.watched.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn watched_log(&self, event: &str, line: serde_json::Value) {
        let mut out = serde_json::json!({"at": crate::clock::iso8601(now_ms()), "event": event});
        if let (Some(o), Some(e)) = (out.as_object_mut(), line.as_object()) {
            for (k, v) in e {
                o.insert(k.clone(), v.clone());
            }
        }
        let written = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.path().join(LOG_FILE))
            .and_then(|mut f| std::io::Write::write_all(&mut f, format!("{out}\n").as_bytes()));
        if let Err(e) = written {
            rlog("error", &format!("watched: could not write {LOG_FILE}: {e}"));
        }
    }

    /// Something moved in the asked thread `channel`/`thread` (`what` = the line). `told_asker`: the
    /// thread that asked it is woken with it anyway — then a top that is that thread hears it already.
    pub(super) async fn note_moved(&self, channel: &str, thread: &str, what: String, told_asker: bool, now: u64) {
        if self.watched_mode() == WatchMode::Off {
            return;
        }
        let Some((top, asker)) = chain_of(&*self.asks.lock().await, channel, thread) else { return };
        if told_asker && asker == top {
            return;
        }
        if !self.owner_following(&top.0, &top.1, now) {
            return;
        }
        rlog("info", &format!("watched: {channel}:{thread} moved; queued for {}:{}, which the Owner is following", top.0, top.1));
        self.watched_book().pending.entry(top).or_default().push(Moved {
            at_ms: now,
            channel: channel.to_string(),
            thread_ts: thread.to_string(),
            asked_by: asker.0.clone(),
            what,
        });
    }

    /// What an asked thread said over the wire (`on_agent_reply`), queued if it is news for a followed
    /// top: a reply, a step of the plan, or a turn ended without a reply.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn note_moved_reply(
        &self,
        channel: &str,
        thread: &str,
        row: &crate::bridge::state::AskedFrom,
        outcome: &str,
        kind: &str,
        needs_human: bool,
        text: &str,
    ) {
        if self.watched_mode() == WatchMode::Off || row.state != AskState::Approved || row.origin_closed {
            return;
        }
        let (what, told_asker) = match outcome {
            "reply" => {
                let held = super::reply_kinds::held(self.reply_kinds_mode(), outcome, kind, needs_human);
                let Some(what) = reply_line(outcome, kind, needs_human, text) else { return };
                (what, !held)
            }
            "plan" => {
                let Some(what) = plan_line(text) else { return };
                (what, WatchMode::of(self.setting(&["AGENTGW_PLAN_REPORTS"]).as_deref()) == WatchMode::On)
            }
            "quiet_end" => {
                // Waiting on an ask of its own is the right way to wait: what moves is below it
                if super::stalls::asks_below(&*self.asks.lock().await, channel, thread) {
                    return;
                }
                let last = if text.is_empty() { "nothing recorded".to_string() } else { excerpt(text) };
                (format!("ended its turn without replying (last it ran: {last})"), self.stall_mode() == WatchMode::On)
            }
            _ => return,
        };
        self.note_moved(channel, thread, what, told_asker, now_ms()).await;
    }

    /// One round: send each followed thread what moved below it, when its queue is [`ready`].
    pub(crate) async fn watched_round(&self, now: u64) {
        let mode = self.watched_mode();
        if mode == WatchMode::Off {
            *self.watched_book() = WatchedBook::default();
            return;
        }
        let due: Vec<((String, String), Vec<Moved>)> = {
            let mut book = self.watched_book();
            let keys: Vec<(String, String)> = book
                .pending
                .iter()
                .filter(|(k, v)| v.first().is_some_and(|m| ready(now, m.at_ms, book.sent.get(*k).copied())))
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter().filter_map(|k| book.pending.remove(&k).map(|v| (k, v))).collect()
        };
        for ((ch, th), moved) in due {
            // The Owner left in the meantime: nobody is waiting for these
            if !self.owner_following(&ch, &th, now) {
                rlog("info", &format!("watched: the Owner stopped following {ch}:{th}; {} line(s) dropped", moved.len()));
                continue;
            }
            let mut lines = Vec::new();
            for m in &moved {
                let name = self.channel_label(&m.channel).await;
                let by = if m.asked_by == ch { "asked by you".to_string() } else { format!("asked by {}", self.channel_label(&m.asked_by).await) };
                let link = self.api.get_permalink(&m.channel, &m.thread_ts).await.unwrap_or_default();
                let at = if link.is_empty() { format!("channel {}, thread {}", m.channel, m.thread_ts) } else { format!("channel {}, thread {}, {link}", m.channel, m.thread_ts) };
                lines.push(format!("- {} {name} ({by}; {at}): {}", clock(m.at_ms), m.what));
            }
            let owner_ago = self.owner_posted_ms(&ch, &th).map(|o| now.saturating_sub(o) / 60_000).unwrap_or(0);
            let for_agent = format!(
                "agentgw: work below this thread moved while the Owner is following it (the Owner last wrote here {owner_ago} min ago). \
                 These come from the asks you made and the asks those made in turn; most of them do not wake you on their own:\n{}\n\n\
                 If any of it changes what the Owner is waiting for here (work they asked for finished or failed, something stopped, \
                 a person is needed), tell the Owner now in a line or two, with a link to where it happened. Read the thread with \
                 thread_activity first if the line is not enough to say what it means. If none of it changes what the Owner is waiting \
                 for, do not post.",
                lines.join("\n")
            );
            let line = serde_json::json!({
                "channel": ch, "thread_ts": th, "lines": lines,
                "waited_seconds": now.saturating_sub(moved[0].at_ms) / 1000,
                "mode": if mode == WatchMode::On { "on" } else { "observe" },
            });
            self.watched_book().sent.insert((ch.clone(), th.clone()), now);
            if mode != WatchMode::On {
                rlog("info", &format!("watched: {} line(s) for {ch}:{th}; observing, not told", moved.len()));
                self.watched_log("would_tell", line);
                continue;
            }
            rlog("info", &format!("watched: telling {ch}:{th} {} line(s) of what moved below it", moved.len()));
            let told = self.tell_origin_about(&ch, &th, None, &for_agent, None).await;
            let mut line = line;
            line["delivered"] = told.into();
            self.watched_log("told", line);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::state::AskedFrom;

    fn row(ch: &str, th: &str) -> AskedFrom {
        serde_json::from_value(serde_json::json!({"channel": ch, "thread_ts": th, "state": "approved"})).unwrap()
    }

    #[test]
    fn a_queue_waits_for_the_batch_and_the_gap() {
        let now = 1_000_000;
        assert!(!ready(now, now - BATCH_MS + 1, None), "the burst is still coming");
        assert!(ready(now, now - BATCH_MS, None));
        assert!(!ready(now, now - BATCH_MS, Some(now - GAP_MS + 1)), "told lately");
        assert!(ready(now, now - BATCH_MS, Some(now - GAP_MS)));
    }

    #[test]
    fn the_chain_goes_up_to_the_top() {
        let mut rows = HashMap::new();
        rows.insert("1.1".to_string(), ("C1".to_string(), row("C0", "0.1")));
        rows.insert("2.1".to_string(), ("C2".to_string(), row("C1", "1.1")));
        let t = |c: &str, t: &str| (c.to_string(), t.to_string());
        assert_eq!(chain_of(&rows, "C2", "2.1"), Some((t("C0", "0.1"), t("C1", "1.1"))), "the grandchild: top and asker differ");
        assert_eq!(chain_of(&rows, "C1", "1.1"), Some((t("C0", "0.1"), t("C0", "0.1"))), "the child: the top asked it");
        assert_eq!(chain_of(&rows, "C0", "0.1"), None, "the top itself");
        assert_eq!(chain_of(&rows, "C9", "2.1"), None, "a ts is only unique within its channel");
    }

    #[test]
    fn lines_say_what_moved() {
        assert_eq!(reply_line("reply", "progress", false, "deployed to\nnucbox").as_deref(), Some("progress report: deployed to nucbox"));
        assert_eq!(reply_line("reply", "", false, "ok").as_deref(), Some("replied with its result: ok"));
        assert_eq!(reply_line("reply", "progress", true, "press it").as_deref(), Some("needs a person: press it"));
        assert_eq!(reply_line("delayed", "", false, "x"), None);
        let long = "あ".repeat(400);
        assert!(reply_line("reply", "done", false, &long).unwrap().ends_with('…'));
        assert_eq!(
            plan_line(r#"{"plan":"x","done":2,"total":3,"finished":["Deploy to nucbox"],"changed":false}"#).as_deref(),
            Some("finished a step of its plan (2/3 done): Deploy to nucbox")
        );
        assert_eq!(plan_line(r#"{"plan":"x","done":0,"total":3,"finished":[],"changed":true}"#).as_deref(), Some("set or changed its plan (0/3 done)"));
    }
}
