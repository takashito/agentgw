//! List nudges: **the agent the Owner is following is told when it is time to post the list**, so
//! the cadence does not hang on the agent remembering (a timer it set itself dies with its session).
//!
//! A thread is nudged when all of these hold:
//! - the Owner posted in it within the last `AGENTGW_LIST_NUDGE_OWNER_MINUTES` (default 30): someone
//!   is following it;
//! - it has an ask of its own still open below (`Approved`): there is work elsewhere to report on;
//! - **no progress showed in it** for `AGENTGW_LIST_NUDGE_MINUTES` (default 10). Progress is what the
//!   Owner sees there: a post of its agent's (`reply` / `edit_message`), or a change to the progress
//!   copy of an ask it made (the asked agent's progress report, a change of its plan, its answer).
//!   The time counts from the latest of these or the last nudge. **The agent working without
//!   posting does not count** (the Owner sees nothing of it), nor does the ask board being drawn
//!   again (the gateway redraws it on every change of state; a thread that went still is exactly
//!   when the agent's word is wanted);
//! - the Owner did not post in the last minute: the post takes a moment to reach the agent and
//!   start the turn that answers it.
//!
//! The gateway sees every post, so the Owner's are noted as they arrive, and every answer and step
//! report of an asked thread passes through it. The agent's last post is read from the machine
//! running it (`thread_activity`) and kept as the latest seen. **All these times are kept in
//! `list-nudges-state.json`** and read back at start, so a restart (of the gateway, or of the machine
//! that forgets what its agent did) does not move or drop the next nudge. Only a thread with nothing
//! known counts from when it was first seen due.
//!
//! Switched by `AGENTGW_LIST_NUDGES` in the gateway's `.env`: `off` (the default), `observe` (the
//! nudge goes to the log and `list-nudges.jsonl` only), `on`. All three are read at each round.

use super::*;
use crate::bridge::gateway::perms::LeadMode as NudgeMode;
use crate::bridge::state::AskState;

const MODE_KEY: [&str; 1] = ["AGENTGW_LIST_NUDGES"];
const MINUTES_KEY: [&str; 1] = ["AGENTGW_LIST_NUDGE_MINUTES"];
const OWNER_MINUTES_KEY: [&str; 1] = ["AGENTGW_LIST_NUDGE_OWNER_MINUTES"];
pub const DEFAULT_MINUTES: u64 = 10;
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
    /// The latest the agent was seen to post there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_ms: Option<u64>,
    /// The latest change to the progress copy of an ask made there (a progress report, a step of
    /// the plan or an answer from the asked thread).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_ms: Option<u64>,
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

/// Whether a thread is due a nudge at `now`: the Owner posted within `recent_ms` (and not within
/// the last minute), and nothing — the last progress shown there, the last nudge, or, knowing
/// neither, the time it was first seen due — is newer than `every_ms`. Ms since the epoch.
pub fn due(now: u64, owner_ms: Option<u64>, progress_ms: Option<u64>, nudged_ms: Option<u64>, first_seen_ms: u64, every_ms: u64, recent_ms: u64) -> bool {
    let Some(owner) = owner_ms else { return false };
    if now.saturating_sub(owner) > recent_ms || now.saturating_sub(owner) < OWNER_GRACE_MS {
        return false;
    }
    let since = [progress_ms, nudged_ms].into_iter().flatten().max().unwrap_or(first_seen_ms);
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

    /// When the Owner last posted in `channel`/`thread`, as kept for the nudges.
    pub(super) fn owner_posted_ms(&self, channel: &str, thread: &str) -> Option<u64> {
        self.nudge_book().rows.get(&(channel.to_string(), thread.to_string())).map(|r| r.owner_ms)
    }

    /// Whether the Owner is following `channel`/`thread` at `now`: posted there within
    /// `AGENTGW_LIST_NUDGE_OWNER_MINUTES`. Shared with the watched relay (`watched.rs`).
    pub(super) fn owner_following(&self, channel: &str, thread: &str, now: u64) -> bool {
        let recent = minutes_setting(self.setting(&OWNER_MINUTES_KEY), DEFAULT_OWNER_MINUTES);
        self.owner_posted_ms(channel, thread).is_some_and(|o| o > 0 && now.saturating_sub(o) <= recent)
    }

    /// The progress copy of an ask made from `channel`/`thread` changed (the asked thread sent a
    /// progress report, a step of its plan or its answer). Counts only where the Owner is followed.
    pub(super) fn note_copy_progress(&self, channel: &str, thread: &str, at_ms: u64) {
        let mut book = self.nudge_book();
        if let Some(row) = book.rows.get_mut(&(channel.to_string(), thread.to_string())) {
            row.copy_ms = [row.copy_ms, Some(at_ms)].into_iter().flatten().max();
            self.save_nudges(&book);
        }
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
            // Only what the Owner sees: the agent's posts. Its turns (working, ending) are not
            let read_post = ago(&snap["last_report"]["seconds_ago"]);
            let key = (ch.clone(), th.clone());
            // What was read joins what is kept: a machine that restarted knows nothing of before
            let (agent_ms, copy_ms, nudged, first) = {
                let mut book = self.nudge_book();
                let Some(r) = book.rows.get_mut(&key) else { continue };
                let before = r.clone();
                r.agent_ms = [r.agent_ms, read_post].into_iter().flatten().max();
                if r.agent_ms.is_none() && r.copy_ms.is_none() && r.first_due_ms.is_none() {
                    r.first_due_ms = Some(now);
                }
                let out = (r.agent_ms, r.copy_ms, r.nudged_ms, r.first_due_ms.unwrap_or(now));
                if *r != before {
                    self.save_nudges(&book);
                }
                out
            };
            let progress = [agent_ms, copy_ms].into_iter().flatten().max();
            if !due(now, Some(owner_ms), progress, nudged, first, every, recent) {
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
            let quiet = progress.map(|p| format!("{} minutes ago", now.saturating_sub(p) / 60_000)).unwrap_or_else(|| "not since agentgw began following this thread".into());
            let line = serde_json::json!({
                "channel": ch, "thread_ts": th, "open_asks": open,
                "owner_posted_minutes_ago": now.saturating_sub(owner_ms) / 60_000,
                "agent_posted": agent_ms.map(|p| now.saturating_sub(p) / 60_000),
                "copy_updated": copy_ms.map(|p| now.saturating_sub(p) / 60_000),
                "mode": if mode == NudgeMode::On { "on" } else { "observe" },
            });
            if mode != NudgeMode::On {
                rlog("info", &format!("nudge: {ch}:{th} is due the list; observing, not told"));
                self.nudge_log("would_nudge", line);
                continue;
            }
            let for_agent = format!(
                "agentgw: it is time for the list. The Owner is following this thread (last post {} minutes ago), \
                 {open} ask(s) you made are open, and the last progress the Owner saw here (your post, or the progress copy \
                 of an ask) was {quiet}. Read each open ask with thread_activity, then compare with the last list \
                 you posted in this thread: the four groups (running, done, stopped, waiting for an answer) and \
                 what is still left in this thread.\n\
                 - If none of them changed, do not post the list again. Write one or two lines instead: that nothing \
                 changed since the list at <its time in JST> (with a link to that post), and who it is waiting on \
                 and for what. If that list did not say what is still left in this thread, post the list with it.\n\
                 - If anything changed, post the whole list, as detailed as the last one — never a shorter repeat.\n\
                 Every list says what is still left in this thread: what remains to be done, who it is waiting on \
                 and for what, and whether the thread can be closed once that is done.\n\
                 If you are waiting for the Owner to answer or to do something, and that request is not on the \
                 Owner's To-do (it was never posted with owner_todo, or the Owner wrote here since and it is still \
                 not done), pass owner_todo: true on this post and put the request at its start.\n\
                 This comes after {m} minutes without progress shown here while the Owner is following and asks \
                 are open.",
                now.saturating_sub(owner_ms) / 60_000
            );
            rlog("info", &format!("nudge: telling {ch}:{th} it is time for the list"));
            // **The agent only** (Owner's decision): people in the thread see the list it then posts,
            // not a line about the agent being reminded
            let delivered = self.tell_origin_about(&ch, &th, None, &for_agent, None).await;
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
    const EVERY: u64 = 10 * MIN;
    const RECENT: u64 = 30 * MIN;

    #[test]
    fn quiet_for_the_time_while_the_owner_follows_is_due() {
        let now = 100 * MIN;
        assert!(due(now, Some(now - 5 * MIN), Some(now - 10 * MIN), None, now, EVERY, RECENT));
        assert!(!due(now, Some(now - 5 * MIN), Some(now - 9 * MIN), None, now, EVERY, RECENT), "progress lately");
    }

    #[test]
    fn nobody_following_is_never_due() {
        let now = 100 * MIN;
        assert!(!due(now, None, Some(now - 60 * MIN), None, now, EVERY, RECENT));
        assert!(!due(now, Some(now - 31 * MIN), Some(now - 60 * MIN), None, now, EVERY, RECENT), "the Owner left");
    }

    #[test]
    fn a_nudge_counts_like_progress() {
        let now = 100 * MIN;
        assert!(!due(now, Some(now - 2 * MIN), Some(now - 40 * MIN), Some(now - 9 * MIN), now, EVERY, RECENT));
        assert!(due(now, Some(now - 2 * MIN), Some(now - 40 * MIN), Some(now - 10 * MIN), now, EVERY, RECENT));
    }

    #[test]
    fn without_known_progress_it_counts_from_first_seen() {
        let now = 100 * MIN;
        assert!(!due(now, Some(now - 2 * MIN), None, None, now - 9 * MIN, EVERY, RECENT));
        assert!(due(now, Some(now - 2 * MIN), None, None, now - 10 * MIN, EVERY, RECENT));
    }

    #[test]
    fn the_owner_post_just_now_waits_a_minute_but_writing_again_and_again_does_not_hold_it_off() {
        let now = 100 * MIN;
        assert!(!due(now, Some(now - 30_000), Some(now - 25 * MIN), None, now, EVERY, RECENT), "the post has not reached it yet");
        assert!(due(now, Some(now - 2 * MIN), Some(now - 25 * MIN), None, now, EVERY, RECENT));
    }

    #[test]
    fn settings_fall_back_to_the_defaults() {
        assert_eq!(minutes_setting(None, 15), 15 * MIN);
        assert_eq!(minutes_setting(Some(" 2 ".into()), 15), 2 * MIN);
        assert_eq!(minutes_setting(Some("0".into()), 15), 15 * MIN);
        assert_eq!(minutes_setting(Some("x".into()), 30), 30 * MIN);
    }
}
