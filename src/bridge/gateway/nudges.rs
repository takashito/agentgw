//! List nudges: **the agent the Owner is following is told when it is time to post the list**, so
//! the cadence does not hang on the agent remembering (a timer it set itself dies with its session).
//!
//! A thread is nudged when all of these hold:
//! - the Owner posted in it within the last `AGENTGW_LIST_NUDGE_OWNER_MINUTES` (default 30): someone
//!   is following it;
//! - it has an ask of its own still open below (`Approved`): there is work elsewhere to report on;
//! - its agent has not posted in it (`reply` / `edit_message`) for `AGENTGW_LIST_NUDGE_MINUTES`
//!   (default 15), counted from its last post or the last nudge, whichever is later.
//!
//! The gateway sees every post, so the Owner's are noted as they arrive (memory only: after a
//! restart a thread is followed again from the Owner's next post). The agent's last post is read
//! from the machine running it (`thread_activity`'s `last_report`); a machine that restarted since
//! does not know it, and the time counts from when the thread was first seen due instead.
//!
//! Switched by `AGENTGW_LIST_NUDGES` in the gateway's `.env`: `off` (the default), `observe` (the
//! nudge goes to the log and `list-nudges.jsonl` only), `on`. All three are read at each round.

use super::*;
use crate::bridge::gateway::perms::LeadMode as NudgeMode;
use crate::bridge::state::AskState;

const MODE_KEY: [&str; 1] = ["AGENTGW_LIST_NUDGES"];
const MINUTES_KEY: [&str; 1] = ["AGENTGW_LIST_NUDGE_MINUTES"];
const OWNER_MINUTES_KEY: [&str; 1] = ["AGENTGW_LIST_NUDGE_OWNER_MINUTES"];
pub const DEFAULT_MINUTES: u64 = 15;
pub const DEFAULT_OWNER_MINUTES: u64 = 30;
const LOG_FILE: &str = "list-nudges.jsonl";

/// What the gateway remembers per thread (memory only).
#[derive(Default)]
pub struct NudgeBook {
    /// (channel, thread) → when the Owner last posted there.
    owner_posts: HashMap<(String, String), u64>,
    /// (channel, thread) → the last nudge.
    nudged: HashMap<(String, String), u64>,
    /// (channel, thread) → when it was first seen due with no post of the agent's known.
    first_due: HashMap<(String, String), u64>,
}

/// Whether a thread is due a nudge at `now`: the Owner posted within `recent_ms`, and nothing
/// (the agent's last post, the last nudge, or — knowing neither — the time it was first seen) is
/// newer than `every_ms`. All times are ms since the epoch.
pub fn due(now: u64, owner_ms: Option<u64>, agent_post_ms: Option<u64>, nudged_ms: Option<u64>, first_seen_ms: u64, every_ms: u64, recent_ms: u64) -> bool {
    let Some(owner) = owner_ms else { return false };
    if now.saturating_sub(owner) > recent_ms {
        return false;
    }
    let since = [agent_post_ms, nudged_ms].into_iter().flatten().max().unwrap_or(first_seen_ms);
    now.saturating_sub(since) >= every_ms
}

fn minutes_setting(v: Option<String>, default: u64) -> u64 {
    v.and_then(|v| v.trim().parse::<u64>().ok()).filter(|m| *m > 0).unwrap_or(default) * 60_000
}

impl Fleet {
    fn nudge_book(&self) -> std::sync::MutexGuard<'_, NudgeBook> {
        self.nudges.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The Owner posted in `channel`/`thread` (a new post, not an edit).
    pub(super) fn note_owner_post(&self, channel: &str, thread: &str, at_ms: u64) {
        let key = (channel.to_string(), thread.to_string());
        let mut book = self.nudge_book();
        let e = book.owner_posts.entry(key).or_insert(at_ms);
        *e = (*e).max(at_ms);
    }

    fn nudge_log(&self, event: &str, line: serde_json::Value) {
        let mut out = serde_json::json!({"at": crate::clock::iso8601(now_ms()), "event": event});
        if let (Some(o), Some(e)) = (out.as_object_mut(), line.as_object()) {
            for (k, v) in e {
                o.insert(k.clone(), v.clone());
            }
        }
        let path = self.dir.path().join(LOG_FILE);
        let written = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut f| std::io::Write::write_all(&mut f, format!("{out}\n").as_bytes()));
        if let Err(e) = written {
            rlog("error", &format!("nudge: could not write {LOG_FILE}: {e}"));
        }
    }

    /// One round: every thread the Owner posted in lately that has asks open below and whose agent
    /// has been quiet there for the set time is told it is time for the list.
    pub(crate) async fn nudge_round(&self, now: u64) {
        let mode = NudgeMode::of(self.setting(&MODE_KEY).as_deref());
        if mode == NudgeMode::Off {
            return;
        }
        let every = minutes_setting(self.setting(&MINUTES_KEY), DEFAULT_MINUTES);
        let recent = minutes_setting(self.setting(&OWNER_MINUTES_KEY), DEFAULT_OWNER_MINUTES);
        let followed: Vec<((String, String), u64)> = {
            let mut book = self.nudge_book();
            book.owner_posts.retain(|_, at| now.saturating_sub(*at) <= recent);
            let keep: Vec<_> = book.owner_posts.keys().cloned().collect();
            book.nudged.retain(|k, _| keep.contains(k));
            book.first_due.retain(|k, _| keep.contains(k));
            book.owner_posts.iter().map(|(k, v)| (k.clone(), *v)).collect()
        };
        for ((ch, th), owner_ms) in followed {
            let open: usize = {
                let asks = self.asks.lock().await;
                asks.values().filter(|(_, r)| r.channel == ch && r.thread_ts == th && r.state == AskState::Approved).count()
            };
            if open == 0 {
                self.nudge_book().first_due.remove(&(ch.clone(), th.clone()));
                continue;
            }
            let Some(snap) = self.read_thread(&ch, &th).await else { continue };
            if matches!(snap["state"].as_str(), Some("no_agent" | "agent_gone")) {
                continue;
            }
            let agent_post = snap["last_report"]["seconds_ago"].as_u64().map(|s| now.saturating_sub(s * 1000));
            let key = (ch.clone(), th.clone());
            let (nudged, first) = {
                let mut book = self.nudge_book();
                let first = *book.first_due.entry(key.clone()).or_insert(now);
                (book.nudged.get(&key).copied(), first)
            };
            if !due(now, Some(owner_ms), agent_post, nudged, first, every, recent) {
                continue;
            }
            self.nudge_book().nudged.insert(key, now);
            let m = every / 60_000;
            let quiet = agent_post.map(|p| format!("{} minutes ago", now.saturating_sub(p) / 60_000)).unwrap_or_else(|| "not since agentgw started".into());
            let line = serde_json::json!({
                "channel": ch, "thread_ts": th, "open_asks": open,
                "owner_posted_minutes_ago": now.saturating_sub(owner_ms) / 60_000,
                "agent_posted": agent_post.map(|p| now.saturating_sub(p) / 60_000),
                "mode": if mode == NudgeMode::On { "on" } else { "observe" },
            });
            if mode != NudgeMode::On {
                rlog("info", &format!("nudge: {ch}:{th} is due the list; observing, not told"));
                self.nudge_log("would_nudge", line);
                continue;
            }
            let shown = crate::t!(
                ":alarm_clock: {m} min without an update here while {open} ask(s) are open — asked the agent for the list.",
                ":alarm_clock: 依頼が {open} 件動いている間に {m} 分更新が無かったので、一覧を出すよう Agent に知らせました。"
            );
            let for_agent = format!(
                "agentgw: it is time for the list. The Owner is following this thread (last post {} minutes ago), \
                 {open} ask(s) you made are open, and your last post here was {quiet}. Post the list now — what is \
                 running, done, stopped, and waiting for an answer — reading each open ask with thread_activity. \
                 If nothing changed, say so in one line. This comes every {m} minutes while the Owner is following \
                 and asks are open.",
                now.saturating_sub(owner_ms) / 60_000
            );
            rlog("info", &format!("nudge: telling {ch}:{th} it is time for the list"));
            let delivered = self.tell_origin_about(&ch, &th, &shown, &for_agent, None).await;
            let mut line = line;
            line["delivered"] = delivered.into();
            self.nudge_log("nudged", line);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: u64 = 60_000;
    const EVERY: u64 = 15 * MIN;
    const RECENT: u64 = 30 * MIN;

    #[test]
    fn quiet_for_the_time_while_the_owner_follows_is_due() {
        let now = 100 * MIN;
        assert!(due(now, Some(now - 5 * MIN), Some(now - 15 * MIN), None, now, EVERY, RECENT));
        assert!(!due(now, Some(now - 5 * MIN), Some(now - 14 * MIN), None, now, EVERY, RECENT), "posted lately");
    }

    #[test]
    fn nobody_following_is_never_due() {
        let now = 100 * MIN;
        assert!(!due(now, None, Some(now - 60 * MIN), None, now, EVERY, RECENT));
        assert!(!due(now, Some(now - 31 * MIN), Some(now - 60 * MIN), None, now, EVERY, RECENT), "the Owner left");
    }

    #[test]
    fn a_nudge_counts_like_a_post() {
        let now = 100 * MIN;
        assert!(!due(now, Some(now - MIN), Some(now - 40 * MIN), Some(now - 10 * MIN), now, EVERY, RECENT));
        assert!(due(now, Some(now - MIN), Some(now - 40 * MIN), Some(now - 15 * MIN), now, EVERY, RECENT));
    }

    #[test]
    fn without_a_known_post_it_counts_from_first_seen() {
        let now = 100 * MIN;
        assert!(!due(now, Some(now - MIN), None, None, now - 10 * MIN, EVERY, RECENT));
        assert!(due(now, Some(now - MIN), None, None, now - 15 * MIN, EVERY, RECENT));
    }

    #[test]
    fn settings_fall_back_to_the_defaults() {
        assert_eq!(minutes_setting(None, 15), 15 * MIN);
        assert_eq!(minutes_setting(Some(" 2 ".into()), 15), 2 * MIN);
        assert_eq!(minutes_setting(Some("0".into()), 15), 15 * MIN);
        assert_eq!(minutes_setting(Some("x".into()), 30), 30 * MIN);
    }
}
