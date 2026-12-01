//! List nudges: **the agent the Owner is following is told when it is time to post the list**, so
//! the cadence does not hang on the agent remembering (a timer it set itself dies with its session).
//!
//! A thread is nudged when all of these hold:
//! - the Owner posted in it within the last `AGENTGW_LIST_NUDGE_OWNER_MINUTES` (default 30): someone
//!   is following it;
//! - it has an ask of its own still open below (`Approved`): there is work elsewhere to report on;
//! - its agent has not posted in it (`reply` / `edit_message`) for `AGENTGW_LIST_NUDGE_MINUTES`
//!   (default 15), counted from its last post, the end of its last turn or the last nudge, whichever
//!   is latest;
//! - its agent is not in the middle of a turn there. One answering the Owner's post is about to post
//!   anyway: a nudge then is a second line for nothing. Counting from the end of the turn, not from
//!   the Owner's post, keeps an Owner who writes every ten minutes from holding the nudge off for ever.
//!   For a minute after the Owner's post the agent counts as answering too: the post takes a moment
//!   to reach it and start the turn.
//!
//! The gateway sees every post, so the Owner's are noted as they arrive. The agent's last post and
//! the end of its last turn are read from the machine running it (`thread_activity`) and kept as the
//! latest seen. **All these times are kept in `list-nudges-state.json`** and read back at start, so a
//! restart (of the gateway, or of the machine that forgets what its agent did) does not move or drop
//! the next nudge. Only a thread with nothing known of its agent counts from when it was first seen due.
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
/// The Owner's post takes a moment to reach the agent and start its turn: within this long of it the
/// agent counts as answering already.
const OWNER_GRACE_MS: u64 = 60_000;

const STATE_FILE: &str = "list-nudges-state.json";

/// What the gateway keeps per thread followed (ms since the epoch).
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Times {
    pub channel: String,
    pub thread_ts: String,
    /// When the Owner last posted there.
    pub owner_ms: u64,
    /// The latest the agent was seen to post or end a turn there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_ms: Option<u64>,
    /// The last nudge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nudged_ms: Option<u64>,
    /// When it was first seen due with nothing of the agent's known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_due_ms: Option<u64>,
}

/// The threads followed, kept in [`STATE_FILE`].
#[derive(Default)]
pub struct NudgeBook {
    rows: HashMap<(String, String), Times>,
    /// Read back from the file (once per process).
    loaded: bool,
}

/// What the agent was last seen doing, as of a read of its thread (ms since the epoch).
#[derive(Clone, Copy, Debug, Default)]
pub struct Seen {
    pub post_ms: Option<u64>,
    pub turn_ended_ms: Option<u64>,
    pub in_turn: bool,
}

/// Whether a thread is due a nudge at `now`: the Owner posted within `recent_ms`, the agent is not
/// mid-turn, and nothing (its last post, the end of its last turn, the last nudge, or — knowing none
/// — the time it was first seen) is newer than `every_ms`. All times are ms since the epoch.
pub fn due(now: u64, owner_ms: Option<u64>, seen: Seen, nudged_ms: Option<u64>, first_seen_ms: u64, every_ms: u64, recent_ms: u64) -> bool {
    let Some(owner) = owner_ms else { return false };
    if now.saturating_sub(owner) > recent_ms || now.saturating_sub(owner) < OWNER_GRACE_MS || seen.in_turn {
        return false;
    }
    let since = [seen.post_ms, seen.turn_ended_ms, nudged_ms].into_iter().flatten().max().unwrap_or(first_seen_ms);
    now.saturating_sub(since) >= every_ms
}

fn minutes_setting(v: Option<String>, default: u64) -> u64 {
    v.and_then(|v| v.trim().parse::<u64>().ok()).filter(|m| *m > 0).unwrap_or(default) * 60_000
}

impl Fleet {
    /// The book, read back from [`STATE_FILE`] the first time.
    fn nudge_book(&self) -> std::sync::MutexGuard<'_, NudgeBook> {
        let mut book = self.nudges.lock().unwrap_or_else(|e| e.into_inner());
        if !book.loaded {
            book.loaded = true;
            let rows: Vec<Times> = std::fs::read_to_string(self.dir.path().join(STATE_FILE))
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_default();
            for r in rows {
                book.rows.insert((r.channel.clone(), r.thread_ts.clone()), r);
            }
        }
        book
    }

    /// Writes the book to [`STATE_FILE`] (after every change to it).
    fn save_nudges(&self, book: &NudgeBook) {
        let mut rows: Vec<&Times> = book.rows.values().collect();
        rows.sort_by(|a, b| (&a.channel, &a.thread_ts).cmp(&(&b.channel, &b.thread_ts)));
        let text = serde_json::to_string_pretty(&rows).unwrap_or_else(|_| "[]".into());
        if let Err(e) = self.dir.write_atomic(STATE_FILE, &text) {
            rlog("error", &format!("nudge: could not write {STATE_FILE}: {e}"));
        }
    }

    /// The Owner posted in `channel`/`thread` (a new post, not an edit).
    pub(super) fn note_owner_post(&self, channel: &str, thread: &str, at_ms: u64) {
        let key = (channel.to_string(), thread.to_string());
        let mut book = self.nudge_book();
        let row = book.rows.entry(key).or_insert_with(|| Times {
            channel: channel.to_string(),
            thread_ts: thread.to_string(),
            ..Default::default()
        });
        row.owner_ms = row.owner_ms.max(at_ms);
        self.save_nudges(&book);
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
            let before = book.rows.len();
            book.rows.retain(|_, r| now.saturating_sub(r.owner_ms) <= recent);
            if book.rows.len() != before {
                self.save_nudges(&book);
            }
            book.rows.iter().map(|(k, r)| (k.clone(), r.owner_ms)).collect()
        };
        for ((ch, th), owner_ms) in followed {
            let open: usize = {
                let asks = self.asks.lock().await;
                asks.values().filter(|(_, r)| r.channel == ch && r.thread_ts == th && r.state == AskState::Approved).count()
            };
            if open == 0 {
                let mut book = self.nudge_book();
                if let Some(r) = book.rows.get_mut(&(ch.clone(), th.clone()))
                    && r.first_due_ms.take().is_some()
                {
                    self.save_nudges(&book);
                }
                continue;
            }
            let Some(snap) = self.read_thread(&ch, &th).await else { continue };
            if matches!(snap["state"].as_str(), Some("no_agent" | "agent_gone")) {
                continue;
            }
            let ago = |v: &serde_json::Value| v.as_u64().map(|s| now.saturating_sub(s * 1000));
            let read_post = ago(&snap["last_report"]["seconds_ago"]);
            let read_turn = ago(&snap["turn_ended_seconds_ago"]);
            let in_turn = !snap["turn_started_seconds_ago"].is_null();
            let key = (ch.clone(), th.clone());
            // What was read joins what is kept: a machine that restarted knows nothing of before
            let (agent_ms, nudged, first) = {
                let mut book = self.nudge_book();
                let Some(r) = book.rows.get_mut(&key) else { continue };
                let before = r.clone();
                let read = [read_post, read_turn, if in_turn { Some(now) } else { None }].into_iter().flatten().max();
                r.agent_ms = [r.agent_ms, read].into_iter().flatten().max();
                if r.agent_ms.is_none() && r.first_due_ms.is_none() {
                    r.first_due_ms = Some(now);
                }
                let out = (r.agent_ms, r.nudged_ms, r.first_due_ms.unwrap_or(now));
                if *r != before {
                    self.save_nudges(&book);
                }
                out
            };
            let agent_post = agent_ms;
            let seen = Seen { post_ms: agent_ms, turn_ended_ms: None, in_turn };
            if !due(now, Some(owner_ms), seen, nudged, first, every, recent) {
                continue;
            }
            {
                let mut book = self.nudge_book();
                if let Some(r) = book.rows.get_mut(&key) {
                    r.nudged_ms = Some(now);
                }
                self.save_nudges(&book);
            }
            let m = every / 60_000;
            let quiet = agent_post.map(|p| format!("{} minutes ago", now.saturating_sub(p) / 60_000)).unwrap_or_else(|| "not since agentgw began following this thread".into());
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
            // Who has not posted, and what it was asked to do, in words the reader knows
            let lang = crate::bridge::thread_lang::of(&ch, &th, None).await;
            let who = crate::i18n::scoped(lang, self.worker_name(&ch)).await;
            let shown = crate::i18n::with(lang, || crate::t!(
                ":alarm_clock: {open} request(s) from this thread are under way, but {who} has not posted their progress here for {m} minutes. {who} was asked to post where things stand now.",
                ":alarm_clock: このスレッドから出した依頼が {open} 件動いていますが、{who}が {m} 分、このスレッドに進み具合を書いていません。{who}に、今の進み具合を書くよう促しました。"
            ));
            let for_agent = format!(
                "agentgw: it is time for the list. The Owner is following this thread (last post {} minutes ago), \
                 {open} ask(s) you made are open, and you last posted or worked here {quiet}. Post the list now — what is \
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

    fn posted(at: u64) -> Seen {
        Seen { post_ms: Some(at), ..Default::default() }
    }

    #[test]
    fn quiet_for_the_time_while_the_owner_follows_is_due() {
        let now = 100 * MIN;
        assert!(due(now, Some(now - 5 * MIN), posted(now - 15 * MIN), None, now, EVERY, RECENT));
        assert!(!due(now, Some(now - 5 * MIN), posted(now - 14 * MIN), None, now, EVERY, RECENT), "posted lately");
    }

    #[test]
    fn nobody_following_is_never_due() {
        let now = 100 * MIN;
        assert!(!due(now, None, posted(now - 60 * MIN), None, now, EVERY, RECENT));
        assert!(!due(now, Some(now - 31 * MIN), posted(now - 60 * MIN), None, now, EVERY, RECENT), "the Owner left");
    }

    #[test]
    fn a_nudge_counts_like_a_post() {
        let now = 100 * MIN;
        assert!(!due(now, Some(now - MIN), posted(now - 40 * MIN), Some(now - 10 * MIN), now, EVERY, RECENT));
        assert!(due(now, Some(now - MIN), posted(now - 40 * MIN), Some(now - 15 * MIN), now, EVERY, RECENT));
    }

    #[test]
    fn without_a_known_post_it_counts_from_first_seen() {
        let now = 100 * MIN;
        assert!(!due(now, Some(now - MIN), Seen::default(), None, now - 10 * MIN, EVERY, RECENT));
        assert!(due(now, Some(now - MIN), Seen::default(), None, now - 15 * MIN, EVERY, RECENT));
    }

    #[test]
    fn an_agent_mid_turn_is_left_alone_and_counted_from_the_turn_end() {
        let now = 100 * MIN;
        let busy = Seen { post_ms: Some(now - 25 * MIN), turn_ended_ms: None, in_turn: true };
        assert!(!due(now, Some(now - 2 * MIN), busy, None, now, EVERY, RECENT), "answering the Owner's post");
        let idle = Seen { in_turn: false, ..busy };
        assert!(!due(now, Some(now - 30_000), idle, None, now, EVERY, RECENT), "the post has not reached it yet");
        assert!(due(now, Some(now - 2 * MIN), idle, None, now, EVERY, RECENT));
        let ended = Seen { post_ms: Some(now - 25 * MIN), turn_ended_ms: Some(now - 5 * MIN), in_turn: false };
        assert!(!due(now, Some(now - 6 * MIN), ended, None, now, EVERY, RECENT), "the turn ended 5 min ago");
        let ended = Seen { turn_ended_ms: Some(now - 15 * MIN), ..ended };
        assert!(due(now, Some(now - 6 * MIN), ended, None, now, EVERY, RECENT));
        // The Owner writing again and again does not hold it off
        assert!(due(now, Some(now - 2 * MIN), ended, None, now, EVERY, RECENT));
    }

    #[test]
    fn settings_fall_back_to_the_defaults() {
        assert_eq!(minutes_setting(None, 15), 15 * MIN);
        assert_eq!(minutes_setting(Some(" 2 ".into()), 15), 2 * MIN);
        assert_eq!(minutes_setting(Some("0".into()), 15), 15 * MIN);
        assert_eq!(minutes_setting(Some("x".into()), 30), 30 * MIN);
    }
}
