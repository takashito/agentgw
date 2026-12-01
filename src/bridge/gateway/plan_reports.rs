//! Step reports: **the thread that asked is woken at each step of the asked agent's plan**, with
//! the whole plan and what is finished, so it can check the work as it goes rather than only at the
//! final answer.
//!
//! The machine running the asked agent reads its task list off the task-list tools
//! (`bridge::plan`) and sends a `plan` answer when an item finished or the plan changed. Unlike a
//! progress reply, this wakes the asking agent; like one, it leaves the request owed. An asked agent
//! that keeps no task list sends none, so nothing changes for it.
//!
//! **Only from a channel whose topic says `role=repo`** (the tags `list_channels` shows). The
//! chain is: a repo agent reports to the lead that asked it, and the lead checks the work before it
//! tells the thread above. A lead keeping a task list of its own would otherwise wake that thread
//! with plans nobody checked.
//!
//! Switched by `AGENTGW_PLAN_REPORTS` in the gateway's `.env`: `off` (the default — the report is
//! dropped), `observe` (written to the log and `plan-reports.jsonl` only), `on`. Read for each report.

use super::*;
use crate::bridge::gateway::perms::LeadMode as PlanMode;
use crate::bridge::state::{AskState, AskedFrom};

const MODE_KEY: [&str; 1] = ["AGENTGW_PLAN_REPORTS"];
const LOG_FILE: &str = "plan-reports.jsonl";

/// A report as the machine sends it (the `text` of a `plan` answer, as JSON).
#[derive(Debug, Default, serde::Deserialize, PartialEq, Eq)]
pub struct StepReport {
    #[serde(default)]
    pub plan: String,
    #[serde(default)]
    pub done: usize,
    #[serde(default)]
    pub total: usize,
    #[serde(default)]
    pub finished: Vec<String>,
    #[serde(default)]
    pub changed: bool,
}

/// Whether a channel's topic carries the tag `role=repo`.
pub fn is_repo(topic: &str) -> bool {
    topic.split_whitespace().any(|w| w.eq_ignore_ascii_case("role=repo"))
}

/// What is new, in a few words for the line in the asking thread: the items finished, or that the
/// plan changed.
fn news(r: &StepReport) -> String {
    let (done, total) = (r.done, r.total);
    let finished = r.finished.iter().map(|f| crate::bridge::mirror::clip_progress(f).replace('\n', " ")).collect::<Vec<_>>().join(", ");
    match (finished.is_empty(), r.changed) {
        (false, _) => crate::t!("{done} of {total} items done; just finished: {finished}", "{total} 項目のうち {done} 項目が終わりました。いま終わった項目: {finished}"),
        (true, true) => crate::t!("the plan was set or changed ({done} of {total} items done)", "作業の計画を作りました・変えました({total} 項目のうち {done} 項目が終了)"),
        (true, false) => crate::t!("{done} of {total} items done", "{total} 項目のうち {done} 項目が終了"),
    }
}

impl Fleet {
    fn plan_log(&self, event: &str, line: serde_json::Value) {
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
            rlog("error", &format!("plan: could not write {LOG_FILE}: {e}"));
        }
    }

    /// The asked thread `channel`/`thread` reached a step of its plan (`text` = a [`StepReport`] as
    /// JSON): tell the thread that asked (`row`), waking its agent. The request stays owed.
    pub(crate) async fn on_plan_report(&self, channel: &str, thread: &str, row: &AskedFrom, text: &str) {
        let mode = PlanMode::of(self.setting(&MODE_KEY).as_deref());
        if mode == PlanMode::Off || row.state != AskState::Approved || row.origin_closed {
            return;
        }
        // Only a repo channel's work reports its steps: a lead's own list does not go over it
        let topic = self.api.channel_info(channel).await.map(|(_, t, _)| t).unwrap_or_default();
        if !is_repo(&topic) {
            rlog("info", &format!("plan: a step in {channel}:{thread}, which is not a role=repo channel; not told"));
            return;
        }
        let Ok(r) = serde_json::from_str::<StepReport>(text) else {
            rlog("error", &format!("plan: a report from {channel}:{thread} that does not read: {text}"));
            return;
        };
        let line = serde_json::json!({
            "channel": channel, "thread_ts": thread, "told": format!("{}:{}", row.channel, row.thread_ts),
            "done": r.done, "total": r.total, "finished": r.finished, "changed": r.changed,
            "mode": if mode == PlanMode::On { "on" } else { "observe" },
        });
        if mode != PlanMode::On {
            rlog("info", &format!("plan: a step in {channel}:{thread}; observing, {}:{} not told", row.channel, row.thread_ts));
            self.plan_log("would_tell", line);
            return;
        }
        let name = self.channel_label(channel).await;
        let link = self.api.get_permalink(channel, thread).await.unwrap_or_default();
        let about = row.title.as_deref().filter(|t| !t.is_empty()).map(|t| format!(" — {t}")).unwrap_or_default();
        // The whole line in the asking thread's language, the step's words included
        let lang = crate::bridge::thread_lang::of(&row.channel, &row.thread_ts, None).await;
        let shown = crate::i18n::with(lang, || {
            let n = news(&r);
            crate::t!(":clipboard: Progress of the work in [{name}]({link}){about}: {n}", ":clipboard: [{name}]({link}) の作業の進み具合{about}: {n}")
        });
        let finished = if r.finished.is_empty() { "nothing new".to_string() } else { r.finished.join("; ") };
        let what = if r.changed { " The plan was set or changed since the last report." } else { "" };
        let for_agent = format!(
            "Step report from the agent you asked in {name} (channel {channel}, thread {thread}), read off its task \
             list by agentgw (not a reply: the request is still open).{what}\nFinished since the last report: \
             {finished}\nIts plan ({}/{} done; ✓ finished, ▶ under way, ○ not started):\n{}\n\nCheck the plan \
             against what you asked for and that the finished items hold up (thread_activity, or the thread \
             itself). If it is off course, say so in its thread (ask_channel with its thread_ts); if it is on \
             course, it needs nothing from you.",
            r.done, r.total, r.plan
        );
        rlog("info", &format!("plan: a step in {channel}:{thread}; telling {}:{}", row.channel, row.thread_ts));
        let told = self.tell_origin_about(&row.channel, &row.thread_ts, &shown, &for_agent, Some((channel, thread))).await;
        let mut line = line;
        line["delivered"] = told.into();
        self.plan_log("told", line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_says_what_is_new() {
        let r = StepReport { plan: "x".into(), done: 1, total: 3, finished: vec!["Read the code".into()], changed: false };
        assert_eq!(news(&r), "1 of 3 items done; just finished: Read the code");
        let r = StepReport { done: 0, total: 3, changed: true, ..Default::default() };
        assert_eq!(news(&r), "the plan was set or changed (0 of 3 items done)");
    }

    #[test]
    fn only_the_role_tag_makes_a_repo() {
        assert!(is_repo("role=repo team=ops agentgw の開発"));
        assert!(is_repo("team=home ROLE=repo"));
        assert!(!is_repo("role=lead team=ops linear=OPS"));
        assert!(!is_repo("role=repository"));
        assert!(!is_repo(""));
    }

    #[test]
    fn a_report_reads_from_what_the_machine_sends() {
        let r: StepReport = serde_json::from_str(r#"{"plan":"✓ 1. A","done":1,"total":1,"finished":["A"],"changed":false}"#).unwrap();
        assert_eq!((r.done, r.total, r.finished.len()), (1, 1, 1));
    }
}
