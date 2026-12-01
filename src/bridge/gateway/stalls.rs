//! Stall notices: **the thread that asked hears when the work it asked for stops**, so it need not
//! keep looking (`thread_activity` on a timer).
//!
//! Two kinds of stop, both about an exchange still open (`Approved`, its asking thread not closed):
//!
//! - **a quiet end**: the asked agent's turn ended without a reply, `no_reply`, or an ask of its own.
//!   The machine reports it (`quiet_end`) only when the reminder it already sends back once did not
//!   help either. Not told while the agent has an ask of its own open below (until `end_ask`, a
//!   progress reply from there does not end the wait): that is the right way to wait.
//! - **no movement**: every minute the gateway reads each asked thread (what `thread_activity`
//!   reads). Mid-turn with nothing new for the set time, or a request owed that no turn took up,
//!   is a stop. Waiting on a person, a machine offline and an agent gone are told elsewhere already.
//!
//! **Once per stop**: told again only after the thread has moved. And **up the chain**: a told
//! thread that does not move within the same time has the thread that asked *it* told, and so on;
//! the top of the chain is told with the Owner mentioned.
//!
//! Switched by `AGENTGW_STALL_NOTICES` in the gateway's `.env`: `off` (the default — as before),
//! `observe` (nothing is posted or delivered; what would have been told goes to the log and
//! `stall-notices.jsonl`), `on`. The time is `AGENTGW_STALL_NOTICE_MINUTES` (default 15). Both are
//! read at each round, so changing them needs no restart.

use super::*;
use crate::bridge::gateway::perms::LeadMode as StallMode;

const MODE_KEY: [&str; 1] = ["AGENTGW_STALL_NOTICES"];
const MINUTES_KEY: [&str; 1] = ["AGENTGW_STALL_NOTICE_MINUTES"];
pub const DEFAULT_MINUTES: u64 = 15;
const LOG_FILE: &str = "stall-notices.jsonl";
/// How often the asked threads are read.
const ROUND: std::time::Duration = std::time::Duration::from_secs(60);
/// Activity is read as "seconds ago" on the machine: a told stop counts as moved only past this.
const SLACK_MS: u64 = 5_000;

/// One thread's stop, as the gateway keeps it (memory only: a restart tells a stop still there once more).
#[derive(Clone, Debug)]
struct Told {
    /// When the thread that asked was told.
    at_ms: u64,
}

/// A thread was told of a stop and has to show it took it in.
#[derive(Clone, Debug)]
struct Watch {
    /// The thread told.
    channel: String,
    thread_ts: String,
    /// The thread that stopped, at the bottom.
    stuck: (String, String),
    at_ms: u64,
}

#[derive(Default)]
pub struct StallBook {
    /// (channel, thread) of an asked thread → the stop it was told of.
    told: HashMap<(String, String), Told>,
    watching: Vec<Watch>,
}

/// What [`judge`] makes of an asked thread's activity: how long it has been still, and in what words.
#[derive(Debug, PartialEq, Eq)]
pub struct Still {
    pub quiet_ms: u64,
    pub summary: String,
}

/// Whether the thread whose activity is `snap` has stopped: mid-turn (thinking, a tool running) with
/// nothing new for `limit_ms`, or `outstanding` (a request it owes) with no turn under way for as long.
/// Everything that is told another way (a person needed, machine offline, the agent gone) or is
/// not a stop (resting, no agent, a turn ended after answering) is `None`.
pub fn judge(snap: &serde_json::Value, outstanding: bool, limit_ms: u64) -> Option<Still> {
    let quiet_ms = snap["last_activity_seconds_ago"].as_u64()? * 1000;
    let state = snap["state"].as_str().unwrap_or_default();
    let stopped = match state {
        "thinking" | "running_tool" => true,
        "idle" | "turn_ended" | "turn_failed" => outstanding,
        _ => false,
    };
    (stopped && quiet_ms >= limit_ms).then(|| Still {
        quiet_ms,
        summary: snap["summary"].as_str().unwrap_or_default().to_string(),
    })
}

/// What a thread's activity `snap` shows, in words for people in the current language. `summary` (the
/// activity's own, written for agents) stands in for a state this does not know.
fn for_people(snap: &serde_json::Value, summary: &str) -> String {
    match snap["state"].as_str().unwrap_or_default() {
        "running_tool" => {
            let r = &snap["running"][0];
            let (tool, secs) = (r["tool"].as_str().unwrap_or_default(), r["seconds"].as_u64().unwrap_or(0));
            let detail = r["detail"].as_str().unwrap_or_default().lines().next().unwrap_or_default();
            let what = if detail.is_empty() { String::new() } else { format!(": {detail}") };
            if tool.is_empty() {
                return summary.to_string();
            }
            crate::t!("running {tool} for {secs}s{what}", "{tool} を {secs} 秒実行中{what}")
        }
        "thinking" => crate::t!("thinking", "考え中"),
        "turn_failed" => crate::t!("its last turn failed", "最後の作業が失敗"),
        "turn_ended" | "idle" => crate::t!("it stopped without answering", "返事をせずに止まった"),
        _ => summary.to_string(),
    }
}

/// The thread that asked `thread` and the one above, for an escalation from `thread`: one step up,
/// or `None` at the top (where the Owner is told instead).
fn one_up(rows: &HashMap<String, (String, AskedFrom)>, channel: &str, thread: &str) -> Option<(String, String)> {
    rows.get(thread)
        .filter(|(c, r)| c == channel && r.state == AskState::Approved && !r.origin_closed)
        .map(|(_, r)| (r.channel.clone(), r.thread_ts.clone()))
}

/// Whether the thread `channel`/`thread` has an ask of its own still open below it. **Open until
/// `end_ask`**: an answer along the way (a progress reply) does not close it, so the asker is still
/// waiting on it and its own rest is the right way to wait.
fn asks_below(rows: &HashMap<String, (String, AskedFrom)>, channel: &str, thread: &str) -> bool {
    rows.values()
        .any(|(_, r)| r.channel == channel && r.thread_ts == thread && r.state == AskState::Approved)
}

fn minutes(ms: u64) -> u64 {
    ms.div_ceil(60_000)
}

/// A time for a notice, in the Owner's zone with its offset, the way agents are handed times
/// (`iso8601_shown`), cut to the minute for people: `2026-11-30 13:31 +09:00`.
fn when(ms: u64) -> String {
    let s = crate::clock::iso8601_shown(ms);
    match (s.get(..10), s.get(11..16), s.get(23..)) {
        (Some(d), Some(t), Some(z)) => format!("{d} {t} {z}"),
        _ => s,
    }
}

use crate::bridge::state::{AskState, AskedFrom};

impl Fleet {
    fn stall_mode(&self) -> StallMode {
        StallMode::of(self.setting(&MODE_KEY).as_deref())
    }

    pub(super) fn stall_limit_ms(&self) -> u64 {
        let m = self
            .setting(&MINUTES_KEY)
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|m| *m > 0)
            .unwrap_or(DEFAULT_MINUTES);
        m * 60_000
    }

    fn stall_log(&self, event: &str, line: serde_json::Value) {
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
            rlog("error", &format!("stall: could not write {LOG_FILE}: {e}"));
        }
    }

    fn stall_book(&self) -> std::sync::MutexGuard<'_, StallBook> {
        self.stalls.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// What a thread's agent is doing, read on the machine that runs it. `None` when it is offline or
    /// does not answer — nothing can be judged then (an offline machine is told of on its own).
    pub(super) async fn read_thread(&self, channel: &str, thread_ts: &str) -> Option<serde_json::Value> {
        let (routes, connected) = (self.access().bridges(), self.links.connected());
        let thread_routes = self.thread_routes.lock().await.clone();
        let machine = match Delivery::decide(Some(channel), Some(thread_ts), &thread_routes, &routes, &self.self_id, |b| {
            connected.iter().any(|c| c == b)
        }) {
            Delivery::Local => self.self_id.clone(),
            Delivery::Forward(b) => b,
            _ => return None,
        };
        self.read_activity_on(&machine, channel, thread_ts).await
    }

    pub(crate) async fn drive_stalls(self: Arc<Self>) {
        let mut tick = tokio::time::interval(ROUND);
        loop {
            tick.tick().await;
            self.stall_round(now_ms()).await;
            self.nudge_round(now_ms()).await;
        }
    }

    /// One round: read every open exchange's thread, tell the new stops, forget the ones that moved,
    /// and take the told threads that did not move one step up.
    pub(crate) async fn stall_round(&self, now: u64) {
        let mode = self.stall_mode();
        if mode == StallMode::Off {
            *self.stall_book() = StallBook::default();
            return;
        }
        let limit = self.stall_limit_ms();
        // A request owed while the thread waits on an ask of its own below is not a stop: the
        // answer comes up from there (that thread is watched itself)
        let open: Vec<(String, String, bool)> = {
            let asks = self.asks.lock().await;
            asks.iter()
                .filter(|(_, (_, r))| r.state == AskState::Approved && !r.origin_closed)
                .map(|(ts, (ch, r))| (ch.clone(), ts.clone(), r.outstanding && !asks_below(&asks, ch, ts)))
                .collect()
        };
        let reads = futures_util::future::join_all(open.iter().map(|(ch, th, _)| self.read_thread(ch, th))).await;
        for ((ch, th, outstanding), snap) in open.into_iter().zip(reads) {
            let Some(snap) = snap else { continue };
            let key = (ch.clone(), th.clone());
            let last_ms = snap["last_activity_seconds_ago"].as_u64().map(|s| now.saturating_sub(s * 1000));
            // A stop told before is over once the thread moved after it
            let moved = {
                let mut book = self.stall_book();
                let moved = matches!((book.told.get(&key), last_ms), (Some(t), Some(l)) if l > t.at_ms + SLACK_MS);
                if moved {
                    book.told.remove(&key);
                    book.watching.retain(|w| w.stuck != key);
                }
                moved
            };
            if moved {
                rlog("info", &format!("stall: {ch}:{th} moved again"));
            }
            if self.stall_book().told.contains_key(&key) {
                continue;
            }
            if let Some(still) = judge(&snap, outstanding, limit) {
                let since = now.saturating_sub(still.quiet_ms);
                let name = self.channel_label(&ch).await;
                let link = self.api.get_permalink(&ch, &th).await.unwrap_or_default();
                let (m, t) = (minutes(still.quiet_ms), when(since));
                // In the language of the thread that is told (the one that asked)
                let (lc, lt) = one_up(&*self.asks.lock().await, &ch, &th).unwrap_or_else(|| (ch.clone(), th.clone()));
                let _lang = crate::bridge::thread_lang::of(&lc, &lt, None).await;
                let who = crate::i18n::scoped(_lang, self.worker_name(&lc)).await;
                // What it was doing, in the same language (the activity's own summary is for agents)
                let summary = still.summary.clone();
                let doing = crate::i18n::with(_lang, || for_people(&snap, &summary));
                let shown = crate::i18n::with(_lang, || crate::t!(
                    ":hourglass_flowing_sand: The work asked of [{name}]({link}) has not moved for {m} minutes (since {t}; last seen {doing}). {who} was told, to check on it.",
                    ":hourglass_flowing_sand: [{name}]({link}) に頼んだ作業が、{t} から {m} 分動いていません(最後の様子: {doing})。{who}に、様子を見るよう知らせました。"
                ));
                let for_agent = format!(
                    "The agent you asked in {name} (channel {ch}, thread {th}) has shown no activity for {m} minutes \
                     (since {t}): {summary}\nIt may be stuck. Look with thread_activity, and follow up (ask_channel with \
                     its thread_ts) or tell your person if it needs one."
                );
                self.tell_stall(mode, "no_movement", &ch, &th, &shown, &for_agent, now, serde_json::json!({"quiet_minutes": m, "summary": summary}))
                    .await;
            }
        }
        if mode == StallMode::On {
            self.escalate_stalls(now, limit).await;
        }
    }

    /// The machine says a turn in the asked thread `channel`/`thread` ended without an answer (`last`
    /// = the last tool it ran).
    pub(crate) async fn on_quiet_end(&self, channel: &str, thread: &str, row: &AskedFrom, last: &str) {
        let mode = self.stall_mode();
        if mode == StallMode::Off || row.state != AskState::Approved || row.origin_closed {
            return;
        }
        // Waiting on its own ask below is the right way to wait: that thread is watched itself
        let waiting_below = asks_below(&*self.asks.lock().await, channel, thread);
        if waiting_below {
            rlog("info", &format!("stall: {channel}:{thread} ended its turn quietly, waiting on an ask of its own; not told"));
            return;
        }
        let now = now_ms();
        let name = self.channel_label(channel).await;
        let link = self.api.get_permalink(channel, thread).await.unwrap_or_default();
        let t = when(now);
        let (lc, lt) = one_up(&*self.asks.lock().await, channel, thread)
            .unwrap_or_else(|| (channel.to_string(), thread.to_string()));
        let lang = crate::bridge::thread_lang::of(&lc, &lt, None).await;
        let who = crate::i18n::scoped(lang, self.worker_name(&lc)).await;
        let last_shown = if last.is_empty() { String::new() } else { crate::i18n::with(lang, || crate::t!(" The last thing it did: `{last}`.", "最後にしたこと: `{last}`。")) };
        let shown = crate::i18n::with(lang, || crate::t!(
            ":pause_button: [{name}]({link}) stopped working at {t} without answering the request.{last_shown} {who} was told.",
            ":pause_button: [{name}]({link}) が、依頼に返事をしないまま {t} に作業を止めました。{last_shown}{who}に知らせました。"
        ));
        let last_for_agent = if last.is_empty() { "nothing recorded".to_string() } else { last.to_string() };
        let for_agent = format!(
            "The agent you asked in {name} (channel {channel}, thread {thread}) ended its turn at {t} without replying. \
             Last it ran: {last_for_agent}.\nIt may be waiting for work it started in the background, or it stopped. \
             Look with thread_activity, and follow up (ask_channel with its thread_ts) if it should go on."
        );
        self.tell_stall(mode, "quiet_end", channel, thread, &shown, &for_agent, now, serde_json::json!({"last": last}))
            .await;
    }

    /// Tell the thread that asked `channel`/`thread` of its stop (or, observing, write down that it
    /// would have been), and remember it so the same stop is told once.
    #[allow(clippy::too_many_arguments)]
    async fn tell_stall(
        &self,
        mode: StallMode,
        kind: &str,
        channel: &str,
        thread: &str,
        shown: &str,
        for_agent: &str,
        now: u64,
        extra: serde_json::Value,
    ) {
        let Some((asker_ch, asker_th)) = one_up(&*self.asks.lock().await, channel, thread) else {
            return;
        };
        let key = (channel.to_string(), thread.to_string());
        self.stall_book().told.insert(key.clone(), Told { at_ms: now });
        let mut line = serde_json::json!({
            "kind": kind,
            "channel": channel,
            "thread_ts": thread,
            "told": format!("{asker_ch}:{asker_th}"),
            "mode": if mode == StallMode::On { "on" } else { "observe" },
        });
        if let (Some(o), Some(e)) = (line.as_object_mut(), extra.as_object()) {
            for (k, v) in e {
                o.insert(k.clone(), v.clone());
            }
        }
        if mode != StallMode::On {
            rlog("info", &format!("stall: {kind} in {channel}:{thread}; observing, {asker_ch}:{asker_th} not told"));
            self.stall_log("would_tell", line);
            return;
        }
        rlog("info", &format!("stall: {kind} in {channel}:{thread}; telling {asker_ch}:{asker_th}"));
        let told = self.tell_origin_about(&asker_ch, &asker_th, shown, for_agent, Some((channel, thread))).await;
        line["delivered"] = told.into();
        self.stall_log("told", line);
        self.stall_book().watching.push(Watch {
            channel: asker_ch,
            thread_ts: asker_th,
            stuck: key,
            at_ms: now,
        });
    }

    /// The told threads that have not moved within `limit` since: tell the one above them, or the
    /// Owner at the top. Each watch goes up once; the thread told next is watched in its turn.
    async fn escalate_stalls(&self, now: u64, limit: u64) {
        let due: Vec<Watch> = {
            let mut book = self.stall_book();
            let (due, keep) = std::mem::take(&mut book.watching).into_iter().partition(|w| now.saturating_sub(w.at_ms) >= limit);
            book.watching = keep;
            due
        };
        for w in due {
            // A thread that cannot be read (its machine offline) cannot have taken the news in either
            let snap = self.read_thread(&w.channel, &w.thread_ts).await.unwrap_or_default();
            let last_ms = snap["last_activity_seconds_ago"].as_u64().map(|s| now.saturating_sub(s * 1000));
            if last_ms.is_some_and(|l| l > w.at_ms + SLACK_MS) {
                continue; // it took the news in
            }
            let up = one_up(&*self.asks.lock().await, &w.channel, &w.thread_ts);
            let (to_ch, to_th, mention) = match up {
                Some((c, t)) => (c, t, String::new()),
                None => (
                    w.channel.clone(),
                    w.thread_ts.clone(),
                    self.owner().map(|o| format!("<@{o}> ")).unwrap_or_default(),
                ),
            };
            let (told_name, told_link) = (self.channel_label(&w.channel).await, self.api.get_permalink(&w.channel, &w.thread_ts).await.unwrap_or_default());
            let (stuck_name, stuck_link) = (self.channel_label(&w.stuck.0).await, self.api.get_permalink(&w.stuck.0, &w.stuck.1).await.unwrap_or_default());
            let (t, m) = (when(w.at_ms), minutes(now.saturating_sub(w.at_ms)));
            let shown = crate::i18n::with(crate::bridge::thread_lang::of(&to_ch, &to_th, None).await, || crate::t!(
                "{mention}:arrow_up: The work in [{stuck_name}]({stuck_link}) has stopped. [{told_name}]({told_link}) was told at {t}, but nothing has happened there for {m} minutes. Please take a look.",
                "{mention}:arrow_up: [{stuck_name}]({stuck_link}) の作業が止まっています。{t} に [{told_name}]({told_link}) に知らせましたが、{m} 分たっても動きがありません。確認してください。"
            ));
            let for_agent = format!(
                "The thread {told_name} (channel {}, thread {}) was told at {t} that the agent it asked in {stuck_name} \
                 (channel {}, thread {}) stopped, and it has not moved for {m} minutes. Look at both with thread_activity \
                 and follow up, or tell your person.",
                w.channel, w.thread_ts, w.stuck.0, w.stuck.1
            );
            rlog("info", &format!("stall: {}:{} did not move after being told; telling {to_ch}:{to_th}", w.channel, w.thread_ts));
            let delivered = self.tell_origin_about(&to_ch, &to_th, &shown, &for_agent, Some((&w.channel, &w.thread_ts))).await;
            self.stall_log(
                "escalated",
                serde_json::json!({
                    "channel": w.stuck.0, "thread_ts": w.stuck.1,
                    "silent": format!("{}:{}", w.channel, w.thread_ts),
                    "told": format!("{to_ch}:{to_th}"),
                    "owner_mentioned": !mention.is_empty(),
                    "delivered": delivered,
                }),
            );
            // At the top the Owner has been told: nobody above to go to
            if !mention.is_empty() {
                continue;
            }
            self.stall_book().watching.push(Watch {
                channel: to_ch,
                thread_ts: to_th,
                stuck: w.stuck.clone(),
                at_ms: now,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(state: &str, quiet_s: u64) -> serde_json::Value {
        serde_json::json!({"state": state, "summary": format!("{state} summary"), "last_activity_seconds_ago": quiet_s})
    }

    const LIMIT: u64 = 15 * 60_000;

    #[test]
    fn mid_turn_with_nothing_new_for_the_time_is_a_stop() {
        assert_eq!(judge(&snap("running_tool", 15 * 60), false, LIMIT).map(|s| s.quiet_ms), Some(15 * 60_000));
        assert!(judge(&snap("thinking", 16 * 60), false, LIMIT).is_some());
        assert!(judge(&snap("running_tool", 14 * 60), false, LIMIT).is_none(), "not yet");
    }

    #[test]
    fn a_rest_after_answering_is_not_a_stop() {
        assert!(judge(&snap("turn_ended", 3600), false, LIMIT).is_none());
        assert!(judge(&snap("idle", 3600), false, LIMIT).is_none());
    }

    #[test]
    fn a_request_nobody_took_up_is_a_stop() {
        assert!(judge(&snap("idle", 20 * 60), true, LIMIT).is_some());
        assert!(judge(&snap("turn_ended", 20 * 60), true, LIMIT).is_some());
    }

    #[test]
    fn stops_told_elsewhere_are_left_alone() {
        for s in ["waiting_for_permission", "waiting_for_person", "agent_gone", "resting", "no_agent", "machine_offline", "no_answer"] {
            assert!(judge(&snap(s, 3600), true, LIMIT).is_none(), "{s}");
        }
    }

    #[test]
    fn without_an_activity_time_nothing_is_judged() {
        assert!(judge(&serde_json::json!({"state": "idle", "summary": "x"}), true, LIMIT).is_none());
    }

    #[test]
    fn the_settings_read_off_observe_on() {
        assert_eq!(StallMode::of(None), StallMode::Off);
        assert_eq!(StallMode::of(Some("observe")), StallMode::Observe);
        assert_eq!(StallMode::of(Some(" ON ")), StallMode::On);
    }

    fn row(ch: &str, th: &str, state: AskState, closed: bool) -> AskedFrom {
        AskedFrom {
            channel: ch.into(),
            thread_ts: th.into(),
            state,
            outstanding: false,
            missed: 0,
            origin_closed: closed,
            line: None,
            title: None,
            stop_owed: None,
            reopenable: false,
            issue: None,
            exit_closed: None,
            last_kind: None,
        }
    }

    #[test]
    fn one_step_up_follows_an_open_exchange_only() {
        let mut rows = HashMap::new();
        rows.insert("2.0".to_string(), ("CB".to_string(), row("CA", "1.0", AskState::Approved, false)));
        rows.insert("3.0".to_string(), ("CC".to_string(), row("CB", "2.0", AskState::Ended, false)));
        rows.insert("4.0".to_string(), ("CD".to_string(), row("CB", "2.0", AskState::Approved, true)));
        assert_eq!(one_up(&rows, "CB", "2.0"), Some(("CA".into(), "1.0".into())));
        assert_eq!(one_up(&rows, "CA", "1.0"), None, "the top");
        assert_eq!(one_up(&rows, "CC", "3.0"), None, "ended");
        assert_eq!(one_up(&rows, "CD", "4.0"), None, "its asker closed");
        assert_eq!(one_up(&rows, "CX", "2.0"), None, "same ts, other channel");
    }
}
