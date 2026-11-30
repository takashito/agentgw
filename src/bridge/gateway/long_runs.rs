//! Long-run notices: **the thread that asked hears when the work it asked for has gone on a long time
//! without a word back**, so it can look in and steer before the answer comes, instead of only then.
//!
//! The other way round from a stall (`stalls.rs`): there the asked agent stopped moving; here it is
//! moving all along — tools one after another — and so nothing else wakes the asker. An asked thread
//! is told of when all of these hold:
//! - the exchange is open (`Approved`, its asking thread not closed);
//! - its agent is working (`thinking` or `running_tool`) and has moved within the stall time (one
//!   that has not is a stall, told of there);
//! - it has not posted in the thread (`reply` / `edit_message`, progress included) for
//!   `AGENTGW_LONG_RUN_MINUTES` (default 30), counted from its last post, the start of its turn or
//!   the last notice, whichever is latest. Knowing none (a machine restarted since), from when the
//!   gateway first saw it working.
//!
//! So a reply or a progress post starts the count again, and an agent still going after a notice is
//! told of again one time later, not every round.
//!
//! Switched by `AGENTGW_LONG_RUN_NOTICES` in the gateway's `.env`: `off` (the default), `observe`
//! (what would have been told goes to the log and `long-run-notices.jsonl` only), `on`. All are read
//! at each round, so changing them needs no restart.

use super::*;
use crate::bridge::gateway::perms::LeadMode as LongRunMode;
use crate::bridge::state::AskState;

const MODE_KEY: [&str; 1] = ["AGENTGW_LONG_RUN_NOTICES"];
const MINUTES_KEY: [&str; 1] = ["AGENTGW_LONG_RUN_MINUTES"];
pub const DEFAULT_MINUTES: u64 = 30;
const LOG_FILE: &str = "long-run-notices.jsonl";

/// What the gateway remembers per asked thread (memory only).
#[derive(Default)]
pub struct LongRunBook {
    /// (channel, thread) → the last notice.
    told: HashMap<(String, String), u64>,
    /// (channel, thread) → when it was first seen working with nothing else to count from.
    first_seen: HashMap<(String, String), u64>,
}

/// What a read of the asked thread says, as times (ms since the epoch).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Run {
    pub working: bool,
    pub last_activity_ms: Option<u64>,
    pub post_ms: Option<u64>,
    pub turn_started_ms: Option<u64>,
}

impl Run {
    pub fn read(snap: &serde_json::Value, now: u64) -> Run {
        let ago = |v: &serde_json::Value| v.as_u64().map(|s| now.saturating_sub(s * 1000));
        Run {
            working: matches!(snap["state"].as_str(), Some("thinking" | "running_tool")),
            last_activity_ms: ago(&snap["last_activity_seconds_ago"]),
            post_ms: ago(&snap["last_report"]["seconds_ago"]),
            turn_started_ms: ago(&snap["turn_started_seconds_ago"]),
        }
    }

    /// The time the quiet stretch counts from: its last post, the start of the turn or the last
    /// notice, whichever is latest; `first_seen` when none is known.
    pub fn since(&self, told_ms: Option<u64>, first_seen_ms: u64) -> u64 {
        [self.post_ms, self.turn_started_ms, told_ms].into_iter().flatten().max().unwrap_or(first_seen_ms)
    }
}

/// Whether the asked thread is due a notice at `now`: working, moved within `stall_ms` (a stop is told
/// as a stall instead), and nothing to count from newer than `every_ms`.
pub fn due(now: u64, run: Run, told_ms: Option<u64>, first_seen_ms: u64, every_ms: u64, stall_ms: u64) -> bool {
    let moving = run.last_activity_ms.is_some_and(|l| now.saturating_sub(l) < stall_ms);
    run.working && moving && now.saturating_sub(run.since(told_ms, first_seen_ms)) >= every_ms
}

fn minutes(ms: u64) -> u64 {
    ms / 60_000
}

impl Fleet {
    fn long_run_book(&self) -> std::sync::MutexGuard<'_, LongRunBook> {
        self.long_runs.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn long_run_log(&self, event: &str, line: serde_json::Value) {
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
            rlog("error", &format!("long run: could not write {LOG_FILE}: {e}"));
        }
    }

    /// One round: every open exchange whose asked agent has been working without a word back for the
    /// set time has the thread that asked told, with what it is doing.
    pub(crate) async fn long_run_round(&self, now: u64) {
        let mode = LongRunMode::of(self.setting(&MODE_KEY).as_deref());
        if mode == LongRunMode::Off {
            *self.long_run_book() = LongRunBook::default();
            return;
        }
        let every = self
            .setting(&MINUTES_KEY)
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|m| *m > 0)
            .unwrap_or(DEFAULT_MINUTES)
            * 60_000;
        let stall_ms = self.stall_limit_ms();
        // (asked channel, asked thread, asking channel, asking thread)
        let open: Vec<(String, String, String, String)> = {
            let asks = self.asks.lock().await;
            asks.iter()
                .filter(|(_, (_, r))| r.state == AskState::Approved && !r.origin_closed)
                .map(|(ts, (ch, r))| (ch.clone(), ts.clone(), r.channel.clone(), r.thread_ts.clone()))
                .collect()
        };
        {
            let keep: Vec<_> = open.iter().map(|(c, t, _, _)| (c.clone(), t.clone())).collect();
            let mut book = self.long_run_book();
            book.told.retain(|k, _| keep.contains(k));
            book.first_seen.retain(|k, _| keep.contains(k));
        }
        let reads = futures_util::future::join_all(open.iter().map(|(ch, th, _, _)| self.read_thread(ch, th))).await;
        for ((ch, th, asker_ch, asker_th), snap) in open.into_iter().zip(reads) {
            let Some(snap) = snap else { continue };
            let key = (ch.clone(), th.clone());
            let run = Run::read(&snap, now);
            if !run.working {
                // A rest ends the stretch: the next one counts afresh
                self.long_run_book().first_seen.remove(&key);
                continue;
            }
            let (told, first) = {
                let mut book = self.long_run_book();
                let first = *book.first_seen.entry(key.clone()).or_insert(now);
                (book.told.get(&key).copied(), first)
            };
            if !due(now, run, told, first, every, stall_ms) {
                continue;
            }
            self.long_run_book().told.insert(key, now);
            let summary = snap["summary"].as_str().unwrap_or_default().to_string();
            let worked = minutes(now.saturating_sub(run.since(told, first)));
            let turn = run.turn_started_ms.map(|t| minutes(now.saturating_sub(t)));
            let posted = run.post_ms.map(|p| minutes(now.saturating_sub(p)));
            let last_tool = match (snap["last_tool"]["tool"].as_str(), snap["last_tool"]["detail"].as_str()) {
                (Some(t), Some(d)) if !d.is_empty() => format!("{t}: {}", d.lines().next().unwrap_or_default()),
                (Some(t), _) => t.to_string(),
                _ => String::new(),
            };
            let line = serde_json::json!({
                "channel": ch, "thread_ts": th, "told": format!("{asker_ch}:{asker_th}"),
                "minutes_without_a_post": worked, "turn_minutes": turn, "posted_minutes_ago": posted,
                "summary": summary,
                "mode": if mode == LongRunMode::On { "on" } else { "observe" },
            });
            if mode != LongRunMode::On {
                rlog("info", &format!("long run: {ch}:{th} working {worked} min without a post; observing, {asker_ch}:{asker_th} not told"));
                self.long_run_log("would_tell", line);
                continue;
            }
            let name = self.channel_label(&ch).await;
            let link = self.api.get_permalink(&ch, &th).await.unwrap_or_default();
            let shown = crate::t!(
                ":hourglass: [{name} has been working {worked} min without a word back]({link}): {summary}",
                ":hourglass: [{name} が返事なしで {worked} 分動き続けています]({link}): {summary}"
            );
            let turn_words = turn.map(|m| format!("Its current turn started {m} minutes ago. ")).unwrap_or_default();
            let posted_words = match posted {
                Some(m) => format!("Its last post in the thread (a reply or progress) was {m} minutes ago."),
                None => "It has not posted in the thread since agentgw started watching it.".to_string(),
            };
            let tool_words = if last_tool.is_empty() { String::new() } else { format!(" Last finished: {last_tool}.") };
            let for_agent = format!(
                "The agent you asked in {name} (channel {ch}, thread {th}) has been working for {worked} minutes \
                 without a word back. {turn_words}{posted_words}\nNow: {summary}.{tool_words}\nLook with \
                 thread_activity and decide: let it go on (nothing to do), or steer it (ask_channel with its \
                 thread_ts) if it is off course or needs an answer. This comes again after another {} minutes \
                 without a post from it.",
                every / 60_000
            );
            rlog("info", &format!("long run: {ch}:{th} working {worked} min without a post; telling {asker_ch}:{asker_th}"));
            let delivered = self.tell_origin_about(&asker_ch, &asker_th, &shown, &for_agent, Some((&ch, &th))).await;
            let mut line = line;
            line["delivered"] = delivered.into();
            self.long_run_log("told", line);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: u64 = 60_000;
    const EVERY: u64 = 30 * MIN;
    const STALL: u64 = 15 * MIN;

    fn working(now: u64, post_ago: Option<u64>, turn_ago: Option<u64>) -> Run {
        Run {
            working: true,
            last_activity_ms: Some(now - 10_000),
            post_ms: post_ago.map(|a| now - a),
            turn_started_ms: turn_ago.map(|a| now - a),
        }
    }

    #[test]
    fn working_without_a_post_for_the_time_is_due() {
        let now = 1000 * MIN;
        assert!(due(now, working(now, Some(30 * MIN), Some(40 * MIN)), None, now, EVERY, STALL));
        assert!(!due(now, working(now, Some(29 * MIN), Some(40 * MIN)), None, now, EVERY, STALL), "posted lately");
    }

    #[test]
    fn a_new_turn_counts_from_its_start_not_the_old_post() {
        let now = 1000 * MIN;
        assert!(!due(now, working(now, Some(300 * MIN), Some(5 * MIN)), None, now, EVERY, STALL));
        assert!(due(now, working(now, Some(300 * MIN), Some(31 * MIN)), None, now, EVERY, STALL));
    }

    #[test]
    fn a_notice_counts_like_a_post() {
        let now = 1000 * MIN;
        let run = working(now, Some(50 * MIN), Some(60 * MIN));
        assert!(!due(now, run, Some(now - 20 * MIN), now, EVERY, STALL));
        assert!(due(now, run, Some(now - 30 * MIN), now, EVERY, STALL));
    }

    #[test]
    fn resting_or_still_is_not_a_long_run() {
        let now = 1000 * MIN;
        let rest = Run { working: false, ..working(now, None, Some(60 * MIN)) };
        assert!(!due(now, rest, None, now - 60 * MIN, EVERY, STALL));
        let still = Run { last_activity_ms: Some(now - 20 * MIN), ..working(now, None, Some(60 * MIN)) };
        assert!(!due(now, still, None, now - 60 * MIN, EVERY, STALL), "a stall, told there");
    }

    #[test]
    fn knowing_nothing_it_counts_from_first_seen() {
        let now = 1000 * MIN;
        assert!(!due(now, working(now, None, None), None, now - 10 * MIN, EVERY, STALL));
        assert!(due(now, working(now, None, None), None, now - 30 * MIN, EVERY, STALL));
    }

    #[test]
    fn a_read_turns_into_times() {
        let now = 1000 * MIN;
        let snap = serde_json::json!({"state": "running_tool", "last_activity_seconds_ago": 3,
            "last_report": {"seconds_ago": 600}, "turn_started_seconds_ago": 1200});
        assert_eq!(
            Run::read(&snap, now),
            Run { working: true, last_activity_ms: Some(now - 3000), post_ms: Some(now - 600_000), turn_started_ms: Some(now - 1_200_000) }
        );
        assert!(!Run::read(&serde_json::json!({"state": "turn_ended"}), now).working);
    }
}
