//! Scheduled tasks: instructions the gateway hands to an agent at set times (`schedule_add` and the
//! other `schedule_*` tools, the `schedules` command).
//!
//! The gateway keeps the tasks in memory, read once from [`FILE`] and written back only when they
//! change. [`Fleet::drive_schedules`] sleeps until the nearest run (never longer than [`MAX_SLEEP`]) and
//! wakes early when the book changes. Each run that comes due gets a run ID (`S12-R5`) and goes the way
//! a request between agents goes — held for a machine that is offline — as a
//! [`DeliveryKind::Task`](crate::chat::DeliveryKind::Task) carrying a [`ScheduledMark`].
//!
//! How a run shows ([`Mode`]): a thread with the work in it (a new one, or an existing thread carried
//! on), one post with the result, or nothing. A run of the last two has no Slack thread of its own (a
//! "quiet" run, [`crate::chat::is_quiet`]): its machine keeps everything it does out of Slack and sends
//! its `reply` back here as the result. In an existing thread such a run starts from a copy of the
//! thread's conversation, alongside its session.
//!
//! The runs an agent starts count towards a per-machine cap (`AGENTGW_SCHEDULE_MAX`); a run over it
//! waits for a free slot until the task's next run, then is skipped. Every event of a run is one line in
//! [`RUNS_LOG`] (kept [`KEEP_DAYS`] days), which `schedule_runs` reads back.

use super::{Fleet, held, now_ms, rlog};
use crate::chat::ScheduledMark;
use crate::i18n::Lang;
use crate::schedule::{Timing, When};
use std::collections::HashMap;
use std::sync::Arc;

/// The tasks, in the state directory.
pub const FILE: &str = "schedules.json";
/// One line per run event, in the state directory.
pub const RUNS_LOG: &str = "schedule-runs.jsonl";
/// The longest the watcher sleeps: the clock it sleeps by can drift from the real one (a suspended
/// machine, the clock set again), so the real time is read again at least this often.
const MAX_SLEEP: u64 = 60_000;
/// A run started later than this after its time is "late": its posts say when it ran.
const LATE_AFTER_MS: u64 = 3 * 60_000;
/// Runs missed by more than this (the gateway was stopped) are not run: said instead.
const LATE_LIMIT_MS: u64 = 12 * 3_600_000;
/// A run nobody heard the end of is forgotten after this (it no longer counts towards the cap).
const OPEN_RUN_MS: u64 = 24 * 3_600_000;
/// How long a run waits for a free slot when its task has no next run.
const WAIT_NO_NEXT_MS: u64 = 24 * 3_600_000;
/// The longest name an agent may give.
const NAME_MAX: usize = 40;
/// How many labels a task may have.
const LABELS_MAX: usize = 2;
/// The longest label.
const LABEL_MAX: usize = 20;
/// The longest result kept in the run log.
const RESULT_MAX: usize = 20_000;
/// How long the run log keeps a line.
const KEEP_DAYS: u64 = 90;
/// How many runs `schedule_runs` lists for a task.
const RUNS_SHOWN: usize = 20;
/// The per-machine cap: `3`, or `3,alpha=1,beta=5`.
pub const MAX_KEY: &str = "AGENTGW_SCHEDULE_MAX";
const DEFAULT_MAX: usize = 3;

/// Where a task runs.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Place {
    /// A machine registered with this gateway, in this folder.
    Machine { machine: String, folder: String },
    /// A channel or DM: the machine and folder it is set to.
    Channel { channel: String },
    /// An existing thread.
    Thread { channel: String, thread_ts: String },
}

/// How a run shows in Slack.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Nothing (the result is kept in the run log).
    None,
    /// One post with the result.
    Result,
    /// A thread with the work in it.
    #[default]
    Thread,
}

/// Where a task's posts go instead of where its place puts them: a channel or DM, or (results only)
/// a thread.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PostTo {
    pub channel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_ts: Option<String>,
}

/// What to do with runs missed while the gateway was stopped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Late {
    /// Run once for all of them (unless the last is older than [`LATE_LIMIT_MS`]).
    #[default]
    Once,
    /// Do not run them.
    Skip,
}

/// How a task's latest run went, for the list.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LastRun {
    pub run_id: String,
    /// `done` / `failed` / `gave_up` / `skipped` / `running` / `waiting` / `held` / `replaced` / `ended`.
    pub state: String,
    /// The result's post or the run's thread, for a run that is done.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub link: String,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Task {
    /// `S12`.
    pub id: String,
    pub name: String,
    /// The name was made up here, the agent gave none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub name_auto: bool,
    pub prompt: String,
    pub place: Place,
    pub when: When,
    #[serde(default)]
    pub mode: Mode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_to: Option<PostTo>,
    #[serde(default)]
    pub late: Late,
    pub enabled: bool,
    pub created_ms: u64,
    /// The time (ms) of the last run that came due and was dealt with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_due_ms: Option<u64>,
    /// The number the next run's ID gets (`S12-R5` is run 5).
    #[serde(default = "first_run")]
    pub next_run: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run: Option<LastRun>,
    /// Up to [`LABELS_MAX`] labels to group tasks by.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    /// Fields a later version wrote, kept as they are.
    #[serde(flatten)]
    pub rest: serde_json::Map<String, serde_json::Value>,
}

fn first_run() -> u64 {
    1
}

impl Task {
    /// The run's Claude was started by the run (so it counts towards the cap): every run but one
    /// that carries on an existing thread's own session.
    fn starts_claude(&self) -> bool {
        !(self.mode == Mode::Thread && matches!(self.place, Place::Thread { .. }))
    }

    fn quiet(&self) -> bool {
        self.mode != Mode::Thread
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    /// Over the cap: waits for a free slot until `wait_until`.
    Waiting,
    /// Handed to its machine.
    Running,
}

/// A run under way.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Run {
    pub run_id: String,
    pub task_id: String,
    pub name: String,
    pub due_ms: u64,
    pub machine: String,
    /// The run's thread (a quiet run's made-up one).
    #[serde(default)]
    pub channel: String,
    #[serde(default)]
    pub thread_ts: String,
    /// The message the instruction was handed as, so a reply naming it closes this run.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub msg_ts: String,
    #[serde(default)]
    pub counted: bool,
    pub state: RunState,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session_id: String,
    pub since_ms: u64,
    pub ja: bool,
    #[serde(default)]
    pub wait_until: u64,
}

#[derive(Default, Debug)]
pub struct ScheduleBook {
    loaded: bool,
    next_id: u64,
    pub tasks: Vec<Task>,
    pub runs: Vec<Run>,
    /// When the run log was last trimmed.
    trimmed_ms: u64,
    /// Wakes the watcher when the book changes.
    pub wake: Arc<tokio::sync::Notify>,
    /// The tasks' check programs, by task ID (kept in [`checks::FILE`] with their tasks).
    pub checks: std::collections::BTreeMap<String, checks::Entry>,
    /// The check programs the Owner allowed, each in its place.
    pub approved: Vec<checks::Approval>,
    pub live: checks::Live,
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Saved {
    #[serde(default)]
    next_id: u64,
    #[serde(default)]
    tasks: Vec<Task>,
    #[serde(default)]
    runs: Vec<Run>,
}

fn lang_of(ja: bool) -> Lang {
    if ja { Lang::Ja } else { Lang::En }
}

/// The run's times in its task's zone, or Japan time when its `when` no longer reads (or its task is gone).
fn timing_of(when: Option<&When>) -> Timing {
    when.and_then(|w| w.timing().ok()).unwrap_or_else(Timing::japan)
}

// ── The approved lines ──────────────────────────────────────────────────

pub mod checks;
pub mod look;
use look::{Notice, bold, text};

fn id_foot(run_id: &str) -> String {
    crate::t!("Scheduled task · run ID {}", "定期タスク・実行 ID {}", run_id)
}

fn late_tail(t: &Timing, late_at: Option<u64>) -> String {
    late_at.map_or(String::new(), |at| crate::t!(" (ran late, at {})", "({} に遅れて動きました)", t.late_label(at)))
}

/// "次の回: 12月6日 09:00 JST", when the task has one after `due`.
fn next_line(t: &Timing, due: u64) -> Option<Vec<look::Seg>> {
    t.next_after(due).map(|n| vec![text(crate::t!("Next run: {}", "次の回: {}", t.run_label(n)))])
}

/// A notice that a run did not go as it should: the mark, the name, what happened, then the reason
/// and the next run on their own lines.
fn trouble(mark: &str, name: &str, what: String, why: Vec<look::Seg>, t: &Timing, due: u64, run_id: &str) -> Notice {
    let mut reason = vec![text(crate::t!("Reason: ", "理由: "))];
    reason.extend(why);
    let mut lines = vec![vec![text(format!("{mark} ")), bold(name), text(what)], reason];
    lines.extend(next_line(t, due));
    Notice { lines, quote: None, markdown: None, foot: id_foot(run_id) }
}

/// The first post of a run's thread: the name, the run, and what it was told to do.
pub fn heading(name: &str, prompt: &str, t: &Timing, due: u64, run_id: &str, late_at: Option<u64>) -> Notice {
    let run = t.run_label(due);
    let late = late_tail(t, late_at);
    Notice {
        lines: vec![
            vec![text("⏰ "), bold(name)],
            vec![text(crate::t!("Scheduled task, the {run} run{late}", "定期タスクの {run} の回です{late}"))],
        ],
        quote: Some(look::what_of(prompt)).filter(|q| !q.is_empty()),
        markdown: None,
        foot: id_foot(run_id),
    }
}

/// A result's post: the name, the run, then the result as the agent wrote it.
pub fn result_post(name: &str, t: &Timing, due: u64, run_id: &str, late_at: Option<u64>, result: &str) -> Notice {
    let run = t.run_label(due);
    let late = late_tail(t, late_at);
    Notice {
        lines: vec![
            vec![text("⏰ "), bold(name), text(crate::t!(" — result", "の結果"))],
            vec![text(crate::t!("Scheduled task, the {run} run{late}", "定期タスクの {run} の回{late}"))],
        ],
        quote: None,
        markdown: Some(result.trim().to_string()),
        foot: id_foot(run_id),
    }
}

/// A run that failed. `why` is one of the fixed reasons (it may hold `<#C…>`).
pub fn failed_line(name: &str, t: &Timing, due: u64, run_id: &str, why: &str) -> Notice {
    let run = t.run_label(due);
    trouble("⚠️", name, crate::t!(": the {run} run failed", "の {run} の回が失敗しました"), look::segs_of(why), t, due, run_id)
}

/// A run that could not start: its machine stayed offline.
pub fn offline_line(name: &str, t: &Timing, due: u64, run_id: &str, machine: &str) -> Notice {
    let run = t.run_label(due);
    let why = crate::t!("the machine {machine} stayed offline", "マシン {machine} がオフラインのままでした");
    trouble("⚠️", name, crate::t!(": could not run the {run} run", "の {run} の回を動かせませんでした"), vec![text(why)], t, due, run_id)
}

/// A run missed while the gateway was stopped for too long.
pub fn skipped_line(name: &str, t: &Timing, due: u64, run_id: &str) -> Notice {
    let run = t.run_label(due);
    let why = crate::t!("agentgw had been stopped for more than 12 hours", "agentgw が12時間より長く止まっていました");
    trouble("⏭️", name, crate::t!(": skipped the {run} run", "の {run} の回を見送りました"), vec![text(why)], t, due, run_id)
}

/// A run that waited for a free slot until its task's next run.
pub fn limit_line(name: &str, t: &Timing, due: u64, run_id: &str, machine: &str, max: usize) -> Notice {
    let run = t.run_label(due);
    let why = crate::t!(
        "the machine {machine} was running its limit of {max} scheduled tasks",
        "マシン {machine} で動いている定期タスクが上限の{max}つに達していました"
    );
    trouble("⏭️", name, crate::t!(": skipped the {run} run", "の {run} の回を見送りました"), vec![text(why)], t, due, run_id)
}

/// Why a run failed, from how its machine reported it (`outcome`, `text`), as one fixed line.
pub fn reason(outcome: &str, text: &str, machine: &str) -> String {
    if let Some(path) = text.strip_prefix("the project folder ").and_then(|t| t.strip_suffix(" is missing")) {
        return crate::t!("the folder {path} is not on the machine {machine}", "フォルダ {path} がマシン {machine} にありません");
    }
    if text == crate::chat::SCHEDULED_NO_RECORD {
        return crate::t!(
            "this thread has no conversation record, so it could not be carried on",
            "スレッドの会話の記録が無く、続きから動かせませんでした"
        );
    }
    if text == crate::chat::SCHEDULED_NO_RESULT {
        return crate::t!("Claude ended without writing a result", "Claude が結果を書かずに終わりました");
    }
    if text == "usage limit" {
        return crate::t!("Claude on the machine {machine} is at its usage limit", "マシン {machine} の Claude が利用上限に達しています");
    }
    if text == crate::chat::SCHEDULED_PERMISSION {
        return crate::t!("it stopped at an operation that needs permission", "許可の確認が要る操作で止まりました");
    }
    let t = text.to_lowercase();
    if outcome == "failed" && (t.contains("auth") || t.contains("login") || t.contains("sign")) {
        return crate::t!("Claude's sign-in has expired", "Claude のサインインが切れています");
    }
    crate::t!("Claude stopped with an error", "Claude がエラーで止まりました")
}

fn unregistered(machine: &str) -> String {
    crate::t!("the machine {machine} is not registered with agentgw", "マシン {machine} が agentgw に登録されていません")
}

fn no_machine(place: &Place) -> String {
    match place {
        Place::Channel { channel } | Place::Thread { channel, .. } => {
            crate::t!("no machine is set for <#{channel}>", "<#{channel}> を受け持つマシンが決まっていません")
        }
        Place::Machine { machine, .. } => unregistered(machine),
    }
}

fn too_old(machine: &str) -> String {
    crate::t!(
        "the agentgw on the machine {machine} is too old to run scheduled tasks",
        "マシン {machine} の agentgw が古く、定期タスクを動かせません"
    )
}

fn thread_gone(channel: &str) -> String {
    crate::t!("the thread in <#{channel}> the result goes to was deleted", "結果を出すスレッド(<#{channel}>)が消えていました")
}

fn cannot_post(channel: &str) -> String {
    crate::t!("could not post to <#{channel}>", "<#{channel}> に投稿できませんでした")
}

/// What the agent is told after the task's instruction (English: read by the agent only).
fn instruction(prompt: &str, mode: Mode) -> String {
    let how = match mode {
        Mode::Thread => "Do the work in this thread and post the result here with reply.",
        Mode::Result => {
            "Nobody sees what you do here. When you are done, write the result with one reply (kind done): that reply is posted as the run's result, and nothing else you write is shown."
        }
        Mode::None => {
            "Nobody sees what you do here, and nothing is posted. When you are done, write a short account of what you did with one reply (kind done): it is kept as the run's record."
        }
    };
    format!("{prompt}\n\n({how})")
}

/// The cap for `machine` from the setting: `3`, or `3,alpha=1`.
fn max_for(setting: Option<&str>, machine: &str) -> usize {
    let mut all = DEFAULT_MAX;
    let mut mine = None;
    for part in setting.unwrap_or_default().split(',').map(str::trim).filter(|p| !p.is_empty()) {
        match part.split_once('=') {
            Some((m, n)) if m.trim() == machine => mine = n.trim().parse().ok(),
            Some(_) => {}
            None => all = part.parse().unwrap_or(all),
        }
    }
    mine.unwrap_or(all)
}

/// A name an agent gave, checked. The error is for the agent.
fn check_name(name: &str) -> Result<(), String> {
    let n = name.chars().count();
    if n == 0 || n > NAME_MAX {
        return Err(format!("name: 1 … {NAME_MAX} characters"));
    }
    if name.contains('\n') || name.contains('\r') {
        return Err("name: one line, no line breaks".into());
    }
    if name.contains('<') || name.contains('>') {
        return Err("name: no Slack markup (mentions, channels, links)".into());
    }
    if name.contains('「') || name.contains('」') {
        return Err("name: no 「」 (notices put the name in them)".into());
    }
    if is_id_shaped(name) {
        return Err("name: not shaped like a task ID (S12) or a run ID (S12-R5)".into());
    }
    Ok(())
}

/// A label an agent gave, checked: one word of letters, digits, `-` and `_`.
fn check_label(label: &str) -> Result<(), String> {
    let n = label.chars().count();
    if n == 0 || n > LABEL_MAX {
        return Err(format!("label {label}: 1 … {LABEL_MAX} characters"));
    }
    if !label.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '_') {
        return Err(format!("label {label}: one word of letters, digits, - and _ (no spaces, Slack markup or 「」)"));
    }
    if is_id_shaped(label) {
        return Err(format!("label {label}: not shaped like a task ID (S12) or a run ID (S12-R5)"));
    }
    Ok(())
}

/// Labels from the arguments, checked, spelled the way an existing label already is (case aside).
fn read_labels(v: &serde_json::Value, existing: &[String]) -> Result<Vec<String>, String> {
    let list: Vec<String> = match v {
        serde_json::Value::Array(a) => a.iter().map(|x| x.as_str().unwrap_or_default().trim().to_string()).collect(),
        serde_json::Value::String(t) if t.trim_start().starts_with('[') => {
            serde_json::from_str(t).map_err(|_| "labels is a list of up to 2 words".to_string())?
        }
        serde_json::Value::String(t) => t.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect(),
        _ => return Err("labels is a list of up to 2 words".into()),
    };
    if list.len() > LABELS_MAX {
        return Err(format!("labels: up to {LABELS_MAX}"));
    }
    let mut out: Vec<String> = Vec::new();
    for l in list {
        check_label(&l)?;
        let l = existing.iter().find(|e| e.to_lowercase() == l.to_lowercase()).cloned().unwrap_or(l);
        if out.iter().any(|o| o.to_lowercase() == l.to_lowercase()) {
            return Err(format!("labels: {l} is given twice"));
        }
        out.push(l);
    }
    Ok(out)
}

fn is_id_shaped(s: &str) -> bool {
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    let Some(rest) = s.trim().strip_prefix(['S', 's']) else { return false };
    match rest.split_once(['-']) {
        None => digits(rest),
        Some((a, b)) => digits(a) && b.strip_prefix(['R', 'r']).is_some_and(digits),
    }
}

/// The start of an instruction for a name made up here: its first line, Slack markup out, 20 characters.
fn prompt_head(prompt: &str) -> String {
    let line = prompt.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
    let mut plain = String::new();
    let mut inside = false;
    for c in line.chars() {
        match c {
            '<' => inside = true,
            '>' => inside = false,
            c if !inside => plain.push(c),
            _ => {}
        }
    }
    let plain = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    crate::text::truncate_chars(&plain, 20)
}

/// Read a bool, also when an agent sent it as text ("true").
fn flag(v: &serde_json::Value) -> Option<bool> {
    v.as_bool().or_else(|| match v.as_str().map(str::trim) {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    })
}

/// The book, read back from [`FILE`].
fn load(dir: &crate::state_dir::StateDir) -> Saved {
    serde_json::from_value(dir.read_json_or(FILE, serde_json::json!({}))).unwrap_or_default()
}

/// A made-up thread timestamp for a quiet run, shaped like Slack's and unique in this process.
/// What a run came to, from its events (latest last).
fn state_of(events: &[&serde_json::Value]) -> &'static str {
    for e in events.iter().rev() {
        match e["event"].as_str().unwrap_or_default() {
            "done" => return "done",
            "failed" => return "failed",
            "gave_up" => return "gave_up",
            "skipped" => return "skipped",
            "replaced" => return "replaced",
            "ended" | "forgotten" => return "ended",
            "waiting" => return "waiting",
            "held" => return "held",
            "handed" | "started" => return "running",
            _ => {}
        }
    }
    "running"
}

impl Fleet {
    pub(super) fn schedule_book(&self) -> std::sync::MutexGuard<'_, ScheduleBook> {
        let mut book = self.schedules.lock().unwrap_or_else(|e| e.into_inner());
        if !book.loaded {
            book.loaded = true;
            let saved = load(&self.dir);
            let top = saved.tasks.iter().filter_map(|t| t.id.trim_start_matches('S').parse::<u64>().ok()).max().unwrap_or(0);
            // The tasks with a check live in a file of their own, which an older agentgw does not read
            let with_checks: checks::Saved = serde_json::from_value(self.dir.read_json_or(checks::FILE, serde_json::json!({}))).unwrap_or_default();
            let top_checks = with_checks.tasks.iter().filter_map(|t| t.id.trim_start_matches('S').parse::<u64>().ok()).max().unwrap_or(0);
            book.next_id = saved.next_id.max(top + 1).max(top_checks + 1);
            book.tasks = saved.tasks;
            book.tasks.retain(|t| !with_checks.checks.contains_key(&t.id));
            book.tasks.extend(with_checks.tasks.into_iter().filter(|t| with_checks.checks.contains_key(&t.id)));
            book.checks = with_checks.checks;
            book.approved = with_checks.approved;
            book.runs = saved.runs;
        }
        book
    }

    fn save_schedules(&self, book: &ScheduleBook) {
        let (with, plain): (Vec<Task>, Vec<Task>) = book.tasks.iter().cloned().partition(|t| book.checks.contains_key(&t.id));
        let saved = Saved { next_id: book.next_id, tasks: plain, runs: book.runs.clone() };
        let value = serde_json::to_value(&saved).unwrap_or_else(|_| serde_json::json!({}));
        if let Err(e) = self.dir.write_json_atomic(FILE, &value) {
            rlog("error", &format!("schedule: could not write {FILE}: {e}"));
        }
        // Written once there is anything to write, so a gateway without checks has no such file
        if !book.checks.is_empty() || !book.approved.is_empty() || self.dir.path().join(checks::FILE).exists() {
            let c = checks::Saved { tasks: with, checks: book.checks.clone(), approved: book.approved.clone() };
            let value = serde_json::to_value(&c).unwrap_or_else(|_| serde_json::json!({}));
            if let Err(e) = self.dir.write_json_atomic(checks::FILE, &value) {
                rlog("error", &format!("schedule: could not write {}: {e}", checks::FILE));
            }
        }
        book.wake.notify_one();
    }

    /// One line in [`RUNS_LOG`]: `fields` are added to the run's ID, task and event.
    fn log_run(&self, run: (&str, &str, &str), event: &str, fields: serde_json::Value) {
        let (task_id, run_id, name) = run;
        let mut line = serde_json::json!({
            "at": crate::clock::iso8601_shown(now_ms()),
            "at_ms": now_ms(),
            "task_id": task_id,
            "run_id": run_id,
            "name": name,
            "event": event,
        });
        if let (Some(obj), serde_json::Value::Object(more)) = (line.as_object_mut(), fields) {
            obj.extend(more);
        }
        let short: String = line.to_string().chars().take(300).collect();
        rlog("info", &format!("schedule: run={run_id} {event} {short}"));
        let written = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.path().join(RUNS_LOG))
            .and_then(|mut f| std::io::Write::write_all(&mut f, format!("{line}\n").as_bytes()));
        if let Err(e) = written {
            rlog("error", &format!("schedule: could not write {RUNS_LOG}: {e}"));
        }
    }

    /// Every line of the run log.
    fn read_run_log(&self) -> Vec<serde_json::Value> {
        std::fs::read_to_string(self.dir.path().join(RUNS_LOG))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    /// Drop the run log's lines older than [`KEEP_DAYS`] (once a day).
    fn trim_run_log(&self, now: u64) {
        {
            let mut book = self.schedule_book();
            if now.saturating_sub(book.trimmed_ms) < 24 * 3_600_000 {
                return;
            }
            book.trimmed_ms = now;
        }
        let cut = now.saturating_sub(KEEP_DAYS * 24 * 3_600_000);
        let path = self.dir.path().join(RUNS_LOG);
        let Ok(text) = std::fs::read_to_string(&path) else { return };
        let kept: Vec<&str> = text
            .lines()
            .filter(|l| serde_json::from_str::<serde_json::Value>(l).ok().and_then(|v| v["at_ms"].as_u64()).is_none_or(|at| at >= cut))
            .collect();
        if kept.len() == text.lines().count() {
            return;
        }
        let body = if kept.is_empty() { String::new() } else { format!("{}\n", kept.join("\n")) };
        if let Err(e) = self.dir.write_atomic(RUNS_LOG, &body) {
            rlog("error", &format!("schedule: could not trim {RUNS_LOG}: {e}"));
        }
    }

    /// Note how a task's latest run went (for the list).
    fn set_last(&self, task_id: &str, run_id: &str, state: &str, link: &str) {
        let mut book = self.schedule_book();
        if let Some(t) = book.tasks.iter_mut().find(|t| t.id == task_id) {
            // An older run ending late does not hide the newest one
            let newer = t.last_run.as_ref().is_some_and(|l| run_no(&l.run_id) > run_no(run_id));
            if !newer {
                t.last_run = Some(LastRun { run_id: run_id.into(), state: state.into(), link: link.into() });
            }
        }
        // A run that carried items its check found: they are done, or wait to be handed again
        book.check_settled(task_id, run_id, state);
        self.save_schedules(&book);
    }

    pub(crate) async fn drive_schedules(self: Arc<Self>) {
        let wake = self.schedule_book().wake.clone();
        loop {
            let now = now_ms();
            self.schedule_round(now).await;
            // Each check runs apart: a slow program holds up no other task
            for job in self.checks_due(now) {
                let fleet = self.clone();
                tokio::spawn(async move { fleet.run_check(job).await });
            }
            self.trim_run_log(now);
            let next = self.schedule_next_wake(now_ms());
            let sleep = next.saturating_sub(now_ms()).min(MAX_SLEEP);
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_millis(sleep)) => {}
                _ = wake.notified() => {}
            }
        }
    }

    /// The next moment anything is due: a task's run, a waiting run's last chance, a run to forget.
    pub(crate) fn schedule_next_wake(&self, now: u64) -> u64 {
        let book = self.schedule_book();
        let mut next = now + MAX_SLEEP;
        for t in book.tasks.iter().filter(|t| t.enabled) {
            if let Ok(timing) = t.when.timing()
                && let Some(n) = timing.next_after(t.last_due_ms.unwrap_or(t.created_ms).max(now.saturating_sub(1)))
            {
                next = next.min(n);
            }
        }
        for r in &book.runs {
            if r.state == RunState::Waiting {
                next = next.min(r.wait_until);
            }
        }
        if let Some(r) = book.checks.values().filter_map(|e| e.retry_at_ms).min() {
            next = next.min(r);
        }
        next.max(now)
    }

    /// One look: start the runs that came due, skip those missed for too long, give up on waits.
    pub(crate) async fn schedule_round(&self, now: u64) {
        self.release_ended_runs_asks().await;
        self.flush_check_notices().await;
        struct Due {
            task: Task,
            run_id: String,
            due: u64,
            count: u64,
        }
        let (due, expired, forgotten) = {
            let mut book = self.schedule_book();
            let mut due = Vec::new();
            let with_checks: std::collections::HashSet<String> = book.checks.keys().cloned().collect();
            // A task with a check runs its program first ([`Fleet::checks_due`])
            for t in book.tasks.iter_mut().filter(|t| t.enabled && !with_checks.contains(&t.id)) {
                let Ok(timing) = t.when.timing() else { continue };
                let base = t.last_due_ms.unwrap_or(t.created_ms);
                if let Some((count, latest)) = timing.due(base, now) {
                    t.last_due_ms = Some(latest);
                    let run_id = format!("{}-R{}", t.id, t.next_run);
                    t.next_run += 1;
                    due.push(Due { task: t.clone(), run_id, due: latest, count: count as u64 });
                }
            }
            let (expired, keep): (Vec<Run>, Vec<Run>) =
                book.runs.drain(..).partition(|r| r.state == RunState::Waiting && r.wait_until <= now);
            let (forgotten, keep): (Vec<Run>, Vec<Run>) =
                keep.into_iter().partition(|r| r.state == RunState::Running && now.saturating_sub(r.since_ms) >= OPEN_RUN_MS);
            book.runs = keep;
            if !due.is_empty() || !expired.is_empty() || !forgotten.is_empty() {
                self.save_schedules(&book);
            }
            (due, expired, forgotten)
        };
        for r in &forgotten {
            self.log_run((&r.task_id, &r.run_id, &r.name), "forgotten", serde_json::json!({"detail": "no end heard for 24 hours"}));
            // A run with items, with no thread to show it, that never ended: its items are handed again
            let failed = crate::chat::is_quiet(&r.channel) && self.is_check_task(&r.task_id);
            self.set_last(&r.task_id, &r.run_id, if failed { "failed" } else { "ended" }, "");
            if crate::chat::is_quiet(&r.channel) {
                self.thread_routes.lock().await.remove(&r.thread_ts);
            }
        }
        if forgotten.iter().any(|r| r.counted) {
            self.start_waiting(now).await;
        }
        for r in &expired {
            let max = max_for(self.setting(&[MAX_KEY]).as_deref(), &r.machine);
            self.log_run((&r.task_id, &r.run_id, &r.name), "skipped", serde_json::json!({"detail": "no free slot before the next run", "machine": r.machine}));
            let why = crate::i18n::with(lang_of(r.ja), || {
                crate::t!(
                    "the machine {} was running its limit of {max} scheduled tasks",
                    "マシン {} で動いている定期タスクが上限の{max}つに達していました",
                    r.machine
                )
            });
            self.check_run_failing(&r.run_id, false, &why);
            self.set_last(&r.task_id, &r.run_id, "skipped", "");
            if let Some(task) = self.task_by_id(&r.task_id) {
                let t = timing_of(Some(&task.when));
                let line = crate::i18n::with(lang_of(r.ja), || limit_line(&r.name, &t, r.due_ms, &r.run_id, &r.machine, max));
                self.say_for(&task, None, &line).await;
            }
        }
        for d in due {
            let task = &d.task;
            let ja = self.task_ja(task);
            let late_by = now.saturating_sub(d.due);
            let fields = serde_json::json!({"due": crate::clock::iso8601_shown(d.due), "due_ms": d.due, "count": d.count});
            if late_by > LATE_AFTER_MS && task.late == Late::Skip {
                self.log_run((&task.id, &d.run_id, &task.name), "skipped", serde_json::json!({"due_ms": d.due, "detail": "missed while agentgw was stopped (late: skip)"}));
                self.set_last(&task.id, &d.run_id, "skipped", "");
                continue;
            }
            if late_by > LATE_LIMIT_MS {
                self.log_run((&task.id, &d.run_id, &task.name), "skipped", serde_json::json!({"due_ms": d.due, "detail": "missed by more than 12 hours"}));
                self.set_last(&task.id, &d.run_id, "skipped", "");
                let t = timing_of(Some(&task.when));
                let line = crate::i18n::with(lang_of(ja), || skipped_line(&task.name, &t, d.due, &d.run_id));
                self.say_for(task, None, &line).await;
                continue;
            }
            self.log_run((&task.id, &d.run_id, &task.name), "due", fields);
            let run = Run {
                run_id: d.run_id.clone(),
                task_id: task.id.clone(),
                name: task.name.clone(),
                due_ms: d.due,
                machine: String::new(),
                channel: String::new(),
                thread_ts: String::new(),
                msg_ts: String::new(),
                counted: false,
                state: RunState::Waiting,
                session_id: String::new(),
                since_ms: now,
                ja,
                wait_until: 0,
            };
            self.try_start(task, run, now).await;
        }
    }

    fn task_by_id(&self, id: &str) -> Option<Task> {
        self.schedule_book().tasks.iter().find(|t| t.id == id).cloned()
    }

    /// The task behind a quiet run's channel ([`crate::chat::quiet_run`]), while it is registered.
    fn task_of_run(&self, channel: &str) -> Option<Task> {
        let run = crate::chat::quiet_run(channel)?;
        let (task, _) = run.rsplit_once("-R")?;
        self.task_by_id(task)
    }

    /// The name of the task behind a quiet run's channel, for the lines that name who asked.
    pub(super) fn run_task_name(&self, channel: &str) -> Option<String> {
        self.task_of_run(channel).map(|t| t.name)
    }

    /// A quiet run's own channel: the one its task runs with (or the one its existing thread is in).
    /// An ask from the run into it is a task of that channel's own, linked to nothing.
    pub(super) fn run_own_channel(&self, channel: &str) -> Option<String> {
        match self.task_of_run(channel)?.place {
            Place::Channel { channel } | Place::Thread { channel, .. } => Some(channel),
            Place::Machine { .. } => None,
        }
    }

    /// Whether a quiet run's channel still has its run under way (waiting, held or running).
    pub(super) fn run_live(&self, channel: &str) -> bool {
        crate::chat::quiet_run(channel).is_some_and(|run| self.schedule_book().runs.iter().any(|r| r.run_id == run))
    }

    /// Unlink the asks made by quiet runs that are over: the asked threads carry on as tasks of their
    /// own (a run ending never stops what it asked for), and their later answers reach nobody.
    async fn release_ended_runs_asks(&self) {
        let ended: std::collections::BTreeSet<String> = {
            let asks = self.asks.lock().await;
            asks.values().map(|(_, r)| r.channel.clone()).filter(|c| crate::chat::is_quiet(c)).collect()
        };
        for channel in ended.into_iter().filter(|c| !self.run_live(c)) {
            self.release_asks_of(&channel).await;
        }
    }

    /// Whether a task's posts are in Japanese: an existing thread's language, otherwise the
    /// instruction's (any Japanese letter).
    fn task_ja(&self, task: &Task) -> bool {
        let thread = match (&task.place, &task.post_to) {
            (_, Some(PostTo { channel, thread_ts: Some(ts) })) => Some((channel, ts)),
            (Place::Thread { channel, thread_ts }, _) => Some((channel, thread_ts)),
            _ => None,
        };
        if let Some((channel, ts)) = thread
            && let Some(l) = crate::bridge::thread_lang::recorded(channel, ts)
        {
            return l == Lang::Ja;
        }
        crate::bridge::thread_lang::detect(&task.prompt) == Some(Lang::Ja)
    }

    /// The Owner's DM with the bot.
    async fn owner_dm(&self) -> Result<String, String> {
        let owner = self.owner().ok_or("no Owner is set")?;
        self.api.open_dm(&owner).await
    }

    /// The machine a task's runs go to.
    async fn task_machine(&self, task: &Task) -> Option<String> {
        match &task.place {
            Place::Machine { machine, .. } => Some(machine.clone()),
            Place::Channel { channel } => self.route_of(channel, None).await.bridge_id(&self.self_id),
            Place::Thread { channel, thread_ts } => self.route_of(channel, Some(thread_ts)).await.bridge_id(&self.self_id),
        }
    }

    /// Where a task's result goes: the channel, and the thread when it goes in one. `None` = the
    /// Owner's DM could not be opened.
    async fn result_place(&self, task: &Task) -> Option<(String, Option<String>)> {
        if let Some(p) = &task.post_to {
            return Some((p.channel.clone(), p.thread_ts.clone()));
        }
        match &task.place {
            Place::Channel { channel } => Some((channel.clone(), None)),
            Place::Thread { channel, thread_ts } => Some((channel.clone(), Some(thread_ts.clone()))),
            Place::Machine { .. } => self.owner_dm().await.ok().map(|dm| (dm, None)),
        }
    }

    /// Post a notice where a task tells people about itself: home for a task that posts nothing;
    /// otherwise the run's thread (`run`) when it has one, else where its results or new threads go —
    /// home again when that place refuses the post.
    async fn say_for(&self, task: &Task, run: Option<(&str, &str)>, notice: &Notice) {
        if task.mode == Mode::None {
            self.home_notice(notice).await;
            return;
        }
        if let Some((ch, th)) = run {
            self.post_notice(ch, Some(th), notice).await;
            return;
        }
        let Some((ch, th)) = self.result_place(task).await else {
            self.home_notice(notice).await;
            return;
        };
        // A new-thread task's notices go to the channel its threads go in, not into an old thread
        let th = if task.mode == Mode::Thread && !matches!(task.place, Place::Thread { .. }) { None } else { th };
        if let Err(e) = self.api.post_blocks(&ch, &notice.text(), notice.blocks(), th.as_deref()).await {
            rlog("error", &format!("schedule: could not post to {ch} ({e}); saying it at home"));
            self.home_notice(notice).await;
        }
    }

    /// Post a notice; a refused post is logged.
    async fn post_notice(&self, channel: &str, thread: Option<&str>, notice: &Notice) {
        if let Err(e) = self.api.post_blocks(channel, &notice.text(), notice.blocks(), thread).await {
            rlog("error", &format!("schedule: could not post to {channel}: {e}"));
        }
    }

    /// A notice to home (logged when there is no home).
    async fn home_notice(&self, notice: &Notice) {
        match self.home() {
            Some(home) => self.post_notice(&home, None, notice).await,
            None => rlog("info", &format!("home notice not posted (no home channel set yet): {}", notice.text())),
        }
    }

    /// Start a run, or keep it waiting when its machine is at the cap.
    async fn try_start(&self, task: &Task, mut run: Run, now: u64) {
        let Some(machine) = self.task_machine(task).await else {
            let why = crate::i18n::with(lang_of(run.ja), || no_machine(&task.place));
            self.run_failed(task, &run, None, "failed", "no machine for this channel", &why).await;
            return;
        };
        run.machine = machine.clone();
        if task.starts_claude() {
            let max = max_for(self.setting(&[MAX_KEY]).as_deref(), &machine);
            let busy = self.schedule_book().runs.iter().filter(|r| r.counted && r.machine == machine).count();
            if busy >= max {
                // A run with items its check found waits up to a day: its next time only checks again
                let next = if self.is_check_task(&task.id) { None } else { task.when.timing().ok().and_then(|t| t.next_after(now)) };
                run.wait_until = next.unwrap_or(now + WAIT_NO_NEXT_MS);
                run.state = RunState::Waiting;
                self.log_run(
                    (&task.id, &run.run_id, &task.name),
                    "waiting",
                    serde_json::json!({"machine": machine, "running": busy, "max": max, "until": crate::clock::iso8601_shown(run.wait_until)}),
                );
                self.set_last(&task.id, &run.run_id, "waiting", "");
                let mut book = self.schedule_book();
                book.runs.push(run);
                self.save_schedules(&book);
                return;
            }
        }
        self.start_run(task, run, now).await;
    }

    /// Start the runs waiting for a slot, oldest first, as far as their machines have room.
    async fn start_waiting(&self, now: u64) {
        loop {
            let next = {
                let book = self.schedule_book();
                let setting = self.setting(&[MAX_KEY]);
                let mut waiting: Vec<&Run> = book.runs.iter().filter(|r| r.state == RunState::Waiting).collect();
                waiting.sort_by_key(|r| r.due_ms);
                waiting
                    .into_iter()
                    .find(|w| {
                        let busy = book.runs.iter().filter(|r| r.counted && r.machine == w.machine).count();
                        busy < max_for(setting.as_deref(), &w.machine)
                    })
                    .cloned()
            };
            let Some(run) = next else { return };
            {
                let mut book = self.schedule_book();
                book.runs.retain(|r| r.run_id != run.run_id);
                self.save_schedules(&book);
            }
            let Some(task) = self.task_by_id(&run.task_id) else { continue };
            self.start_run(&task, run, now).await;
        }
    }

    /// Start one run: post its heading where it shows, then hand the instruction over (held while
    /// its machine is offline).
    async fn start_run(&self, task: &Task, mut run: Run, now: u64) {
        let lang = lang_of(run.ja);
        let t = timing_of(Some(&task.when));
        let late_at = (now.saturating_sub(run.due_ms) > LATE_AFTER_MS).then_some(now);
        let machine = run.machine.clone();
        if let Place::Machine { machine, .. } = &task.place
            && machine != &self.self_id
            && !self.access().machines.contains_key(machine)
        {
            let why = crate::i18n::with(lang, || unregistered(machine));
            self.run_failed(task, &run, None, "failed", &format!("machine {machine} is not registered"), &why).await;
            return;
        }
        if machine != self.self_id
            && self.links.connected().contains(&machine)
            && !self.schedule_capable.lock().unwrap_or_else(|e| e.into_inner()).contains(&machine)
        {
            let why = crate::i18n::with(lang, || too_old(&machine));
            self.run_failed(task, &run, None, "failed", &format!("machine {machine} runs an agentgw without scheduled tasks"), &why).await;
            return;
        }
        // Items its check found: after the instruction for the agent, and one line in its first post
        let extras = crate::i18n::with(lang, || self.check_extras(&task.id, &run.run_id));
        let with_items = |mut n: Notice| {
            if let Some((_, line)) = &extras {
                n.lines.push(vec![text(line.clone())]);
            }
            n
        };
        let mut mark = ScheduledMark {
            task_id: task.id.clone(),
            run_id: run.run_id.clone(),
            name: task.name.clone(),
            due: crate::clock::iso8601_shown(run.due_ms),
            resume_only: false,
            folder: None,
            fork_from: None,
            folder_of: None,
        };
        // The run's thread, and the post the instruction is shown as
        let (channel, root, ts) = if task.quiet() {
            let ts = crate::chat::made_up_ts(now);
            match &task.place {
                Place::Machine { folder, .. } => mark.folder = Some(folder.clone()),
                Place::Channel { channel } => mark.folder_of = Some(channel.clone()),
                Place::Thread { thread_ts, .. } => mark.fork_from = Some(thread_ts.clone()),
            }
            // Routed in memory only (no threads.json row): the route goes when the run closes
            self.thread_routes.lock().await.insert(ts.clone(), machine.clone());
            (crate::chat::quiet_channel(&run.run_id), ts.clone(), ts)
        } else if let Place::Thread { channel, thread_ts } = &task.place {
            mark.resume_only = true;
            let text = crate::i18n::with(lang, || with_items(heading(&task.name, &task.prompt, &t, run.due_ms, &run.run_id, late_at)));
            let Some(ts) = self.post_heading(task, &run, channel, Some(thread_ts), &text).await else { return };
            (channel.clone(), thread_ts.clone(), ts)
        } else {
            // A new thread: where `post_to` says, else the place's channel (the Owner's DM for a machine)
            let at = match (&task.post_to, &task.place) {
                (Some(p), _) => Ok(p.channel.clone()),
                (None, Place::Channel { channel }) => Ok(channel.clone()),
                (None, _) => self.owner_dm().await,
            };
            let at = match at {
                Ok(at) => at,
                Err(e) => {
                    self.run_failed(task, &run, None, "failed", &format!("no DM to the Owner: {e}"), "").await;
                    return;
                }
            };
            let text = crate::i18n::with(lang, || with_items(heading(&task.name, &task.prompt, &t, run.due_ms, &run.run_id, late_at)));
            let Some(root) = self.post_heading(task, &run, &at, None, &text).await else { return };
            match &task.place {
                Place::Machine { folder, .. } => {
                    mark.folder = Some(folder.clone());
                    self.remember_route(&root, &machine).await;
                }
                Place::Channel { channel } if *channel != at => {
                    mark.folder_of = Some(channel.clone());
                    self.remember_route(&root, &machine).await;
                }
                _ => {}
            }
            crate::bridge::thread_lang::set(&at, &root, lang);
            (at, root.clone(), root)
        };
        run.msg_ts = ts.clone();
        let d = crate::bridge::asks::AgentDelivery {
            channel: channel.clone(),
            thread_ts: root.clone(),
            ts,
            text: match &extras {
                Some((block, _)) => instruction(&format!("{}\n\n{block}", task.prompt), task.mode),
                None => instruction(&task.prompt, task.mode),
            },
            origin_channel: None,
            origin_thread: None,
            kind: crate::chat::DeliveryKind::Task,
            needs_human: false,
            quotes: Default::default(),
            auto_title: None,
            scheduled: Some(mark),
            files: Vec::new(),
        };
        // A machine offline: kept until the next run (or the hold time)
        let next = task.when.timing().ok().and_then(|t| t.next_after(now));
        let until = next.map_or(now + self.hold_ms(), |n| n.min(now + self.hold_ms()));
        let replace = !task.starts_claude();
        let fields = |extra: serde_json::Value| {
            let mut v = serde_json::json!({
                "machine": machine,
                "folder": match &task.place { Place::Machine { folder, .. } => folder.clone(), _ => String::new() },
                "channel": channel,
                "thread_ts": root,
                "quiet": task.quiet(),
            });
            if let (Some(o), serde_json::Value::Object(m)) = (v.as_object_mut(), extra) {
                o.extend(m);
            }
            v
        };
        run.channel = channel.clone();
        run.thread_ts = root.clone();
        run.since_ms = now;
        if replace {
            self.replace_held(&task.id, &d.channel, &d.thread_ts).await;
        }
        match self.hand_ask(d, Some(until)).await {
            Ok(None) => {
                run.state = RunState::Running;
                run.counted = task.starts_claude();
                self.log_run((&task.id, &run.run_id, &task.name), "handed", fields(serde_json::json!({"late_at": late_at})));
                self.set_last(&task.id, &run.run_id, "running", "");
            }
            Ok(Some((off, _))) => {
                // Kept for the machine, and holding its slot there: it starts as soon as the machine is back
                run.state = RunState::Running;
                run.counted = task.starts_claude();
                self.log_run((&task.id, &run.run_id, &task.name), "held", fields(serde_json::json!({"detail": format!("{off} is offline")})));
                self.set_last(&task.id, &run.run_id, "held", "");
            }
            Err(e) => {
                let thread = (!task.quiet()).then_some((channel.as_str(), root.as_str()));
                let why = crate::i18n::with(lang, || reason("failed", &e, &machine));
                self.run_failed(task, &run, thread, "failed", &e, &why).await;
                return;
            }
        }
        let mut book = self.schedule_book();
        book.runs.retain(|r| r.run_id != run.run_id);
        book.runs.push(run);
        self.save_schedules(&book);
    }

    /// Post a run's heading; on failure the run fails (said at home: the place refused the post).
    async fn post_heading(&self, task: &Task, run: &Run, channel: &str, thread: Option<&str>, notice: &Notice) -> Option<String> {
        match self.api.post_blocks(channel, &notice.text(), notice.blocks(), thread).await {
            Ok(ts) => Some(ts),
            Err(e) => {
                let why = crate::i18n::with(lang_of(run.ja), || cannot_post(channel));
                let t = timing_of(Some(&task.when));
                self.log_run((&task.id, &run.run_id, &task.name), "failed", serde_json::json!({"detail": format!("could not post the heading to {channel}: {e}")}));
                self.set_last(&task.id, &run.run_id, "failed", "");
                let line = crate::i18n::with(lang_of(run.ja), || failed_line(&task.name, &t, run.due_ms, &run.run_id, &why));
                self.home_notice(&line).await;
                None
            }
        }
    }

    /// A run that failed: logged, closed, and said (in its thread when it has one). `why` empty =
    /// the plain "stopped with an error".
    async fn run_failed(&self, task: &Task, run: &Run, thread: Option<(&str, &str)>, outcome: &str, detail: &str, why: &str) {
        let lang = lang_of(run.ja);
        self.log_run((&task.id, &run.run_id, &task.name), "failed", serde_json::json!({"detail": format!("{outcome}: {detail}"), "machine": run.machine}));
        let why = if why.is_empty() { crate::i18n::with(lang, || reason(outcome, detail, &run.machine)) } else { why.to_string() };
        // A run stopped at a permission prompt would stop there again: its items are not handed again
        self.check_run_failing(&run.run_id, detail == crate::chat::SCHEDULED_PERMISSION, &why);
        self.set_last(&task.id, &run.run_id, "failed", "");
        let t = timing_of(Some(&task.when));
        let line = crate::i18n::with(lang, || failed_line(&task.name, &t, run.due_ms, &run.run_id, &why));
        self.say_for(task, thread, &line).await;
    }

    /// Drop the runs of task `task` still kept for the thread and not yet written to a link: a newer
    /// run stands for them.
    async fn replace_held(&self, task: &str, channel: &str, thread: &str) {
        let dropped = {
            let mut book = self.held.lock().unwrap_or_else(|e| e.into_inner());
            let gone = book.drop_thread(channel, thread, |h| {
                h.sent.is_none() && h.delivery.scheduled.as_ref().is_some_and(|m| m.task_id == task)
            });
            if !gone.is_empty() {
                book.save(&self.dir);
            }
            gone
        };
        for m in dropped.iter().filter_map(|h| h.delivery.scheduled.as_ref()) {
            self.log_run((&m.task_id, &m.run_id, &m.name), "replaced", serde_json::json!({"detail": "a newer run of the task replaced it while it was held"}));
            self.close_run(&m.run_id).await;
            self.set_last(&m.task_id, &m.run_id, "replaced", "");
        }
    }

    /// Take a run out of the open runs; it is returned when it was there.
    async fn close_run(&self, run_id: &str) -> Option<Run> {
        let run = {
            let mut book = self.schedule_book();
            let i = book.runs.iter().position(|r| r.run_id == run_id)?;
            let run = book.runs.remove(i);
            self.save_schedules(&book);
            run
        };
        // A quiet run's made-up thread was routed in memory only: it goes with the run
        if crate::chat::is_quiet(&run.channel) {
            self.thread_routes.lock().await.remove(&run.thread_ts);
        }
        Some(run)
    }

    /// A held run was handed over to its machine that came back.
    pub(super) fn schedule_handed(&self, h: &held::Held) {
        let Some(m) = &h.delivery.scheduled else { return };
        let counted = self.task_by_id(&m.task_id).is_some_and(|t| t.starts_claude());
        {
            let mut book = self.schedule_book();
            if let Some(r) = book.runs.iter_mut().find(|r| r.run_id == m.run_id) {
                r.state = RunState::Running;
                r.counted = counted;
                r.since_ms = now_ms();
            }
            self.save_schedules(&book);
        }
        self.log_run((&m.task_id, &m.run_id, &m.name), "handed", serde_json::json!({"machine": h.machine, "detail": "the machine came back"}));
        self.set_last(&m.task_id, &m.run_id, "running", "");
    }

    /// A held run was given up: its machine stayed offline until the next run (or the hold time).
    pub(super) async fn schedule_gave_up(&self, h: &held::Held) {
        let Some(m) = &h.delivery.scheduled else { return };
        let run = self.close_run(&m.run_id).await;
        self.log_run((&m.task_id, &m.run_id, &m.name), "gave_up", serde_json::json!({"machine": h.machine, "detail": format!("{} stayed offline", h.machine)}));
        let ja = run.as_ref().is_some_and(|r| r.ja);
        let why = crate::i18n::with(lang_of(ja), || crate::t!("the machine {} stayed offline", "マシン {} がオフラインのままでした", h.machine));
        self.check_run_failing(&m.run_id, false, &why);
        self.set_last(&m.task_id, &m.run_id, "gave_up", "");
        let due = run.as_ref().map_or(0, |r| r.due_ms);
        if run.as_ref().is_some_and(|r| r.counted) {
            self.start_waiting(now_ms()).await;
        }
        match self.task_by_id(&m.task_id) {
            Some(task) => {
                let t = timing_of(Some(&task.when));
                let line = crate::i18n::with(lang_of(ja), || offline_line(&m.name, &t, due, &m.run_id, &h.machine));
                // A new thread's heading was posted already: said in it
                let thread = (!task.quiet()).then(|| (h.delivery.channel.clone(), h.delivery.thread_ts.clone()));
                self.say_for(&task, thread.as_ref().map(|(c, t)| (c.as_str(), t.as_str())), &line).await;
            }
            None => {
                let t = timing_of(None);
                let line = crate::i18n::with(lang_of(ja), || offline_line(&m.name, &t, due, &m.run_id, &h.machine));
                self.home_notice(&line).await;
            }
        }
    }

    /// A machine says a run reached its agent (`started`, with its Claude Code session) or was
    /// replaced by a newer run of its task waiting in the same thread.
    pub(super) async fn schedule_event(&self, machine: &str, run_id: &str, event: &str, session_id: &str) {
        let found = self.schedule_book().runs.iter().find(|r| r.run_id == run_id).cloned();
        let (task_id, name) = match &found {
            Some(r) => (r.task_id.clone(), r.name.clone()),
            None => (run_id.split("-R").next().unwrap_or_default().to_string(), String::new()),
        };
        match event {
            "started" => {
                {
                    let mut book = self.schedule_book();
                    if let Some(r) = book.runs.iter_mut().find(|r| r.run_id == run_id) {
                        r.session_id = session_id.to_string();
                    }
                    self.save_schedules(&book);
                }
                self.log_run((&task_id, run_id, &name), "started", serde_json::json!({"machine": machine, "session_id": session_id}));
            }
            "replaced" => {
                self.close_run(run_id).await;
                self.log_run((&task_id, run_id, &name), "replaced", serde_json::json!({"machine": machine, "detail": "a newer run of the task replaced it in the thread's queue"}));
                self.set_last(&task_id, run_id, "replaced", "");
            }
            _ => {}
        }
    }

    /// How a run's thread answered (`AgentReply`). Only a run's own thread is read here; anything
    /// else is left to the asks. Several runs can be under way in one existing thread: the reply
    /// settles each run whose message it `covers`, or the oldest one when it names none of them.
    pub(super) async fn schedule_reply(&self, channel: &str, thread: &str, text: &str, outcome: &str, kind: &str, covers: &[String]) {
        let running: Vec<Run> =
            self.schedule_book().runs.iter().filter(|r| r.channel == channel && r.thread_ts == thread && r.state == RunState::Running).cloned().collect();
        let named: Vec<Run> = running.iter().filter(|r| !r.msg_ts.is_empty() && covers.contains(&r.msg_ts)).cloned().collect();
        let runs = if named.is_empty() { running.into_iter().take(1).collect() } else { named };
        for run in runs {
            self.reply_settles(run, channel, thread, text, outcome, kind).await;
        }
    }

    async fn reply_settles(&self, run: Run, channel: &str, thread: &str, text: &str, outcome: &str, kind: &str) {
        let Some(task) = self.task_by_id(&run.task_id) else {
            self.close_run(&run.run_id).await;
            if run.counted {
                self.start_waiting(now_ms()).await;
            }
            return;
        };
        let ids = (run.task_id.as_str(), run.run_id.as_str(), run.name.as_str());
        let quiet = crate::chat::is_quiet(channel);
        let ended = match outcome {
            // A progress report or a question ends nothing
            "reply" if matches!(kind, "progress") => false,
            "reply" if !quiet && kind == "question" => false,
            "reply" if quiet => {
                self.close_run(&run.run_id).await;
                self.quiet_result(&task, &run, text).await;
                true
            }
            // A run whose result was wanted, ended without one
            "no_reply" if quiet && task.mode == Mode::Result => {
                self.close_run(&run.run_id).await;
                self.run_failed(&task, &run, None, "failed", crate::chat::SCHEDULED_NO_RESULT, "").await;
                true
            }
            "reply" | "no_reply" | "quiet_end" => {
                self.close_run(&run.run_id).await;
                let link = self.api.get_permalink(channel, thread).await.unwrap_or_default();
                let done_text = if quiet { String::new() } else { cut(text) };
                self.log_run(ids, "done", serde_json::json!({"detail": outcome, "result": done_text, "thread_link": link}));
                self.set_last(ids.0, ids.1, "done", if quiet { "" } else { &link });
                true
            }
            "failed" | "refused" => {
                self.close_run(&run.run_id).await;
                // A run that posts nothing ending without its record is not a failure
                if quiet && task.mode == Mode::None && text == crate::chat::SCHEDULED_NO_RESULT {
                    self.log_run(ids, "done", serde_json::json!({"detail": "ended without a record"}));
                    self.set_last(ids.0, ids.1, "done", "");
                } else {
                    let thread = (!quiet).then_some((channel, thread));
                    self.run_failed(&task, &run, thread, outcome, text, "").await;
                }
                true
            }
            // A person closed or deleted it: not a failure
            "closed" | "deleted" | "cancelled" | "exited" | "stopped" => {
                self.close_run(&run.run_id).await;
                self.log_run(ids, "ended", serde_json::json!({"detail": outcome}));
                self.set_last(ids.0, ids.1, "ended", "");
                true
            }
            _ => false,
        };
        if ended && run.counted {
            self.start_waiting(now_ms()).await;
        }
    }

    /// A quiet run's result: posted where the task's results go (unless it posts nothing), and kept.
    async fn quiet_result(&self, task: &Task, run: &Run, text: &str) {
        let ids = (run.task_id.as_str(), run.run_id.as_str(), run.name.as_str());
        let result = cut(text);
        if task.mode == Mode::None {
            self.log_run(ids, "done", serde_json::json!({"result": result, "session_id": run.session_id}));
            self.set_last(ids.0, ids.1, "done", "");
            return;
        }
        let lang = lang_of(run.ja);
        let t = timing_of(Some(&task.when));
        let late_at = (run.since_ms.saturating_sub(run.due_ms) > LATE_AFTER_MS).then_some(run.since_ms);
        let fail = |why: String| crate::i18n::with(lang, || failed_line(&task.name, &t, run.due_ms, &run.run_id, &why));
        let Some((channel, thread)) = self.result_place(task).await else {
            self.log_run(ids, "failed", serde_json::json!({"result": result, "detail": "no DM to the Owner for the result"}));
            self.set_last(ids.0, ids.1, "failed", "");
            self.home_notice(&fail(crate::i18n::with(lang, || reason("failed", "", "")))).await;
            return;
        };
        if let Some(th) = &thread
            && self.api.thread_root_gone(&channel, th).await
        {
            self.log_run(ids, "failed", serde_json::json!({"result": result, "detail": format!("the thread {channel}/{th} is gone")}));
            self.set_last(ids.0, ids.1, "failed", "");
            self.home_notice(&fail(crate::i18n::with(lang, || thread_gone(&channel)))).await;
            return;
        }
        let post = crate::i18n::with(lang, || result_post(&task.name, &t, run.due_ms, &run.run_id, late_at, text));
        match self.api.post_blocks(&channel, &post.text(), post.blocks(), thread.as_deref()).await {
            Ok(ts) => {
                let link = self.api.get_permalink(&channel, &ts).await.unwrap_or_default();
                self.log_run(
                    ids,
                    "done",
                    serde_json::json!({"result": result, "session_id": run.session_id, "posted_in": channel, "message_ts": ts, "message_link": link}),
                );
                self.set_last(ids.0, ids.1, "done", &link);
            }
            Err(e) => {
                self.log_run(ids, "failed", serde_json::json!({"result": result, "detail": format!("could not post the result to {channel}: {e}")}));
                self.set_last(ids.0, ids.1, "failed", "");
                self.home_notice(&fail(crate::i18n::with(lang, || cannot_post(&channel)))).await;
            }
        }
    }
}

/// A result cut to [`RESULT_MAX`] characters, saying so when it was.
fn cut(text: &str) -> String {
    let kept = crate::text::truncate_chars(text, RESULT_MAX);
    if kept == text { kept } else { format!("{kept}\n[cut at {RESULT_MAX} characters]") }
}

/// The run number of `S12-R5` (5).
fn run_no(run_id: &str) -> u64 {
    run_id.rsplit("-R").next().and_then(|n| n.parse().ok()).unwrap_or(0)
}

// ── The tools ───────────────────────────────────────────────────────────

impl Fleet {
    /// The task an agent points at by `task` (ID or name; `id` / `name` from older definitions).
    fn find_task(book: &ScheduleBook, args: &serde_json::Value) -> Result<usize, String> {
        let pick = |k: &str| args[k].as_str().map(str::trim).filter(|v| !v.is_empty()).map(str::to_string).or_else(|| args[k].as_u64().map(|n| format!("S{n}")));
        let key = pick("task").or_else(|| pick("id")).or_else(|| pick("name")).ok_or("task (its ID like S12, or its name) is required")?;
        let as_id = if key.bytes().all(|b| b.is_ascii_digit()) { format!("S{key}") } else { key.to_uppercase() };
        book.tasks
            .iter()
            .position(|t| t.id == as_id)
            .or_else(|| book.tasks.iter().position(|t| t.name == key))
            .ok_or_else(|| format!("no scheduled task {key} (see schedule_list)"))
    }

    /// The `schedule_*` tools. Results and errors are for the agent (English).
    pub(crate) async fn schedule_tool(&self, from_channel: &str, from_thread: &str, action: &str, args: &serde_json::Value) -> Result<serde_json::Value, String> {
        let now = now_ms();
        let from = serde_json::json!({"from": format!("{from_channel}/{from_thread}")});
        match action {
            "add" => {
                let task = self.new_task(args, now).await?;
                let check = self.read_check(args, &task).await?;
                let next = task.when.timing().ok().and_then(|t| t.next_after(now));
                let line = crate::i18n::scoped(Lang::En, self.list_line(&task, now)).await;
                let task = {
                    let mut book = self.schedule_book();
                    // The ID is taken under the same lock the task goes in with
                    let mut task = task;
                    task.id = format!("S{}", book.next_id);
                    book.next_id += 1;
                    book.tasks.push(task.clone());
                    self.save_schedules(&book);
                    task
                };
                self.log_run((&task.id, "", &task.name), "added", from);
                let check = match check {
                    Some((spec, machine, folder)) => Some(self.check_added(&task, spec, machine, folder, (from_channel, from_thread)).await),
                    None => None,
                };
                Ok(serde_json::json!({
                    "check": check,
                    "task_id": task.id,
                    "name": task.name,
                    "name_made_up": task.name_auto,
                    "next_run": next.map(|n| crate::i18n::with(Lang::En, || crate::schedule::jst_label(n))),
                    "line": format!("{} {}", task.id, line.split_once(' ').map_or(line.as_str(), |(_, rest)| rest)),
                }))
            }
            "remove" => {
                let t = {
                    let mut book = self.schedule_book();
                    let i = Self::find_task(&book, args)?;
                    let t = book.tasks.remove(i);
                    book.checks.remove(&t.id);
                    self.save_schedules(&book);
                    t
                };
                self.log_run((&t.id, "", &t.name), "removed", from);
                Ok(serde_json::json!({"removed": t.id, "name": t.name}))
            }
            "enable" => {
                let enabled = flag(&args["enabled"]).ok_or("enabled (true or false) is required")?;
                let (id, name) = {
                    let mut book = self.schedule_book();
                    let i = Self::find_task(&book, args)?;
                    book.tasks[i].enabled = enabled;
                    // Turned back on: runs that came due while it was off are not run
                    if enabled {
                        book.tasks[i].last_due_ms = Some(now);
                    }
                    let out = (book.tasks[i].id.clone(), book.tasks[i].name.clone());
                    self.save_schedules(&book);
                    out
                };
                if enabled {
                    self.check_enabled(&id);
                }
                self.log_run((&id, "", &name), if enabled { "enabled" } else { "disabled" }, from);
                Ok(serde_json::json!({"task_id": id, "name": name, "enabled": enabled}))
            }
            "update" => {
                let id = {
                    let book = self.schedule_book();
                    book.tasks[Self::find_task(&book, args)?].id.clone()
                };
                let name = args["name"].as_str().map(str::trim).filter(|v| !v.is_empty()).map(str::to_string);
                if let Some(n) = &name {
                    check_name(n)?;
                    if let Some(t) = self.schedule_book().tasks.iter().find(|t| t.name == *n && t.id != id) {
                        return Err(format!("a scheduled task named {n} exists already ({})", t.id));
                    }
                }
                let labels = match &args["labels"] {
                    serde_json::Value::Null => None,
                    v => {
                        // Its own labels do not set the spelling it is changing
                        let others: Vec<String> = {
                            let book = self.schedule_book();
                            book.tasks.iter().filter(|t| t.id != id).flat_map(|t| t.labels.clone()).collect()
                        };
                        Some(read_labels(v, &others)?)
                    }
                };
                if name.is_none() && labels.is_none() {
                    return Err("give what to change: name, labels (or both)".into());
                }
                let t = {
                    let mut book = self.schedule_book();
                    let t = book.tasks.iter_mut().find(|t| t.id == id).ok_or("the task is gone")?;
                    if let Some(n) = name {
                        t.name = n;
                        t.name_auto = false;
                    }
                    if let Some(l) = labels {
                        t.labels = l;
                    }
                    let t = t.clone();
                    self.save_schedules(&book);
                    t
                };
                let mut f = from;
                f["labels"] = t.labels.clone().into();
                self.log_run((&t.id, "", &t.name), "updated", f);
                Ok(serde_json::json!({"task_id": t.id, "name": t.name, "labels": t.labels}))
            }
            "list" => {
                let label = args["label"].as_str().map(str::trim).filter(|v| !v.is_empty()).map(str::to_lowercase);
                let tasks: Vec<Task> = self
                    .schedule_book()
                    .tasks
                    .iter()
                    .filter(|t| label.as_ref().is_none_or(|l| t.labels.iter().any(|x| x.to_lowercase() == *l)))
                    .cloned()
                    .collect();
                let mut out = Vec::new();
                for t in &tasks {
                    let line = crate::i18n::scoped(Lang::En, self.list_line(t, now)).await;
                    let next = t.when.timing().ok().and_then(|w| w.next_after(now));
                    out.push(serde_json::json!({
                        "task_id": t.id,
                        "name": t.name,
                        "enabled": t.enabled,
                        "line": line,
                        "next_run": next.map(|n| crate::i18n::with(Lang::En, || crate::schedule::jst_label(n))),
                        "last_run": t.last_run,
                        "labels": t.labels,
                        "prompt": t.prompt,
                        "check": self.check_summary(&t.id),
                    }));
                }
                Ok(serde_json::json!({"tasks": out}))
            }
            "runs" => self.schedule_runs(args).await,
            other => Err(format!("unknown scheduled task action {other}")),
        }
    }

    /// `schedule_runs`: a task's latest runs, or one run in full.
    async fn schedule_runs(&self, args: &serde_json::Value) -> Result<serde_json::Value, String> {
        let log = self.read_run_log();
        let run_arg = args["run"].as_str().map(str::trim).filter(|v| !v.is_empty()).map(str::to_uppercase);
        if let Some(run_id) = run_arg {
            let events: Vec<&serde_json::Value> = log.iter().filter(|e| e["run_id"] == run_id.as_str()).collect();
            if events.is_empty() {
                return Err(format!("no run {run_id} in the run log (runs are kept {KEEP_DAYS} days)"));
            }
            let last = |k: &str| events.iter().rev().find_map(|e| e[k].as_str().filter(|v| !v.is_empty()).map(str::to_string));
            let first_at = |ev: &[&str]| events.iter().find(|e| ev.contains(&e["event"].as_str().unwrap_or_default())).and_then(|e| e["at"].as_str().map(str::to_string));
            let state = state_of(&events);
            let ended = matches!(state, "done" | "failed" | "gave_up" | "skipped" | "replaced" | "ended");
            let mut out = serde_json::json!({
                "run_id": run_id,
                "task_id": events[0]["task_id"],
                "name": events[0]["name"],
                "due": events.iter().find_map(|e| e["due"].as_str().map(str::to_string)),
                "runs_merged": events.iter().find_map(|e| e["count"].as_u64()).unwrap_or(1),
                "state": state,
                "started_at": first_at(&["handed", "started"]),
                "ended_at": if ended { events.last().and_then(|e| e["at"].as_str().map(str::to_string)) } else { None },
                "machine": last("machine"),
                "folder": last("folder"),
                "session_id": last("session_id"),
                "reason": if matches!(state, "failed" | "gave_up" | "skipped") { last("detail") } else { None },
                "result": last("result"),
                "message_ts": last("message_ts"),
                "message_link": last("message_link"),
                "thread_ts": if events.iter().any(|e| e["quiet"] == false) { last("thread_ts") } else { None },
                "thread_link": last("thread_link"),
                "events": events.iter().map(|e| serde_json::json!({"at": e["at"], "event": e["event"], "detail": e["detail"]})).collect::<Vec<_>>(),
            });
            if flag(&args["transcript"]) == Some(true) {
                out["transcript"] = match (last("session_id"), last("machine")) {
                    (Some(sid), Some(machine)) => self.read_transcript_on(&machine, &sid).await,
                    _ => serde_json::json!({"error": "this run has no Claude Code session (it never started)"}),
                };
            }
            return Ok(out);
        }
        let task = {
            let book = self.schedule_book();
            book.tasks[Self::find_task(&book, args)?].clone()
        };
        let mut order: Vec<&str> = Vec::new();
        let mut by_run: HashMap<&str, Vec<&serde_json::Value>> = HashMap::new();
        for e in log.iter().filter(|e| e["task_id"] == task.id.as_str()) {
            let Some(r) = e["run_id"].as_str().filter(|r| !r.is_empty()) else { continue };
            if !by_run.contains_key(r) {
                order.push(r);
            }
            by_run.entry(r).or_default().push(e);
        }
        let runs: Vec<serde_json::Value> = order
            .iter()
            .rev()
            .take(RUNS_SHOWN)
            .map(|r| {
                let events = &by_run[r];
                let last = |k: &str| events.iter().rev().find_map(|e| e[k].as_str().filter(|v| !v.is_empty()).map(str::to_string));
                serde_json::json!({
                    "run_id": r,
                    "due": events.iter().find_map(|e| e["due"].as_str().map(str::to_string)),
                    "state": state_of(events),
                    "result_at": last("message_link").or_else(|| last("thread_link")).or_else(|| last("result").map(|_| "kept in the run log (schedule_runs with run)".to_string())),
                })
            })
            .collect();
        Ok(serde_json::json!({"task_id": task.id, "name": task.name, "runs": runs, "check": self.check_summary(&task.id)}))
    }

    /// Ask `machine` (this one included) for an excerpt of a Claude Code session's record.
    async fn read_transcript_on(&self, machine: &str, session_id: &str) -> serde_json::Value {
        if machine != self.self_id && !self.links.connected().iter().any(|c| c == machine) {
            return serde_json::json!({"error": format!("the machine {machine} is not connected, so its conversation record cannot be read")});
        }
        let session_id = session_id.to_string();
        self.read_on(machine, |req_id| super::link::LinkFrame::ReadTranscript { req_id, session_id })
            .await
            .unwrap_or_else(|| serde_json::json!({"error": format!("the machine {machine} did not answer in time")}))
    }

    /// A task from `schedule_add`'s arguments, checked (its ID is given when it is kept).
    async fn new_task(&self, args: &serde_json::Value, now: u64) -> Result<Task, String> {
        let s = |k: &str| args[k].as_str().map(str::trim).filter(|v| !v.is_empty()).map(str::to_string);
        let prompt = s("prompt").ok_or("prompt is required: the instruction the agent is given at each run")?;
        let when: When = match &args["when"] {
            serde_json::Value::String(t) => serde_json::from_str(t),
            v => serde_json::from_value(v.clone()),
        }
        .map_err(|e| format!("when: {e}"))?;
        let timing = when.timing().map_err(|e| format!("when: {e}"))?;
        let never = timing.rules_never_running(now);
        if !never.is_empty() {
            let list = never.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(", ");
            return Err(format!("when: the exceptions leave no run for every rule number {list} (counting from 1) within a year"));
        }
        if timing.finished(now) {
            return Err("when: every time given is already past".into());
        }
        let place = match (s("machine"), s("folder"), s("channel"), s("thread_ts")) {
            (Some(machine), Some(folder), None, None) => {
                if machine != self.self_id && !self.access().machines.contains_key(&machine) {
                    let mut known: Vec<String> = self.access().machines.keys().cloned().collect();
                    known.push(self.self_id.clone());
                    return Err(format!("{machine} is not a machine registered with agentgw (known: {})", known.join(", ")));
                }
                Place::Machine { machine, folder }
            }
            (None, None, Some(channel), thread_ts) => {
                self.check_postable(&channel, thread_ts.as_deref()).await?;
                match thread_ts {
                    Some(thread_ts) => Place::Thread { channel, thread_ts },
                    None => Place::Channel { channel },
                }
            }
            (Some(_), None, ..) | (None, Some(_), ..) => return Err("machine and folder go together".into()),
            (None, None, None, Some(_)) => return Err("thread_ts goes with channel".into()),
            _ => return Err("give one place: machine with folder, or channel (with thread_ts for an existing thread)".into()),
        };
        let mode = match s("mode").as_deref() {
            None | Some("thread") => Mode::Thread,
            Some("result") => Mode::Result,
            Some("none") => Mode::None,
            Some(other) => return Err(format!("mode is none, result or thread, not {other}")),
        };
        let post_to = match &args["post_to"] {
            serde_json::Value::Null => None,
            v => {
                let channel = v["channel"].as_str().map(str::trim).filter(|c| !c.is_empty()).ok_or("post_to needs channel")?.to_string();
                let thread_ts = v["thread_ts"].as_str().map(str::trim).filter(|c| !c.is_empty()).map(str::to_string);
                match (mode, &place, &thread_ts) {
                    (Mode::None, ..) => return Err("post_to does not go with mode none (nothing is posted)".into()),
                    (Mode::Thread, Place::Thread { .. }, _) => {
                        return Err("post_to does not go with mode thread in an existing thread: the run carries on in that thread".into());
                    }
                    (Mode::Thread, _, Some(_)) => {
                        return Err("for mode thread, post_to is a channel only (a new thread is started there); to carry on an existing thread, make it the place".into());
                    }
                    _ => {}
                }
                self.check_postable(&channel, thread_ts.as_deref()).await?;
                Some(PostTo { channel, thread_ts })
            }
        };
        let late = match s("late").as_deref() {
            None | Some("once") => Late::Once,
            Some("skip") => Late::Skip,
            Some(other) => return Err(format!("late is once or skip, not {other}")),
        };
        let enabled = flag(&args["enabled"]).unwrap_or(true);
        let labels = match &args["labels"] {
            serde_json::Value::Null => Vec::new(),
            v => read_labels(v, &self.all_labels())?,
        };
        let given = s("name");
        let (name, name_auto) = match given {
            Some(name) => {
                check_name(&name)?;
                if let Some(t) = self.schedule_book().tasks.iter().find(|t| t.name == name) {
                    return Err(format!("a scheduled task named {name} exists already ({}): give another name", t.id));
                }
                (name, false)
            }
            None => {
                let lang = crate::bridge::thread_lang::detect(&prompt).unwrap_or(Lang::En);
                let base = crate::i18n::with(lang, || format!("{} {}", timing.short_when(now), prompt_head(&prompt)));
                let book = self.schedule_book();
                let mut name = base.clone();
                let mut n = 2;
                while book.tasks.iter().any(|t| t.name == name) {
                    name = format!("{base} ({n})");
                    n += 1;
                }
                (name, true)
            }
        };
        Ok(Task {
            id: String::new(),
            name,
            name_auto,
            prompt,
            place,
            when,
            mode,
            post_to,
            late,
            enabled,
            created_ms: now,
            last_due_ms: None,
            next_run: 1,
            last_run: None,
            labels,
            rest: Default::default(),
        })
    }

    /// Every label in use, in name order (case aside).
    fn all_labels(&self) -> Vec<String> {
        let mut all: Vec<String> = Vec::new();
        for l in self.schedule_book().tasks.iter().flat_map(|t| t.labels.iter()) {
            if !all.iter().any(|a| a.to_lowercase() == l.to_lowercase()) {
                all.push(l.clone());
            }
        }
        all.sort_by_key(|l| l.to_lowercase());
        all
    }

    /// Refuse a channel the bot cannot post in, or a thread whose first post is gone.
    async fn check_postable(&self, channel: &str, thread_ts: Option<&str>) -> Result<(), String> {
        if !crate::chat::slack::SlackId::is_dm(channel) && !self.api.is_member(channel).await.unwrap_or(false) {
            return Err(format!("the bot is not in {channel}: invite it first, or pick another channel"));
        }
        if let Some(ts) = thread_ts
            && self.api.thread_root_gone(channel, ts).await
        {
            return Err(format!("there is no thread {ts} in {channel}"));
        }
        Ok(())
    }

    /// One task of the list, in the current language: its name and how it stands, what it does,
    /// and its fields.
    async fn list_item(&self, t: &Task, now: u64, last_at: &HashMap<String, u64>) -> look::Item {
        use look::{Seg, channel, link, text};
        let timing = t.when.timing();
        let when = timing.as_ref().map(|w| w.describe(now)).unwrap_or_else(|e| e.clone());
        let permalink = |ch: &str, ts: &str| {
            let (ch, ts) = (ch.to_string(), ts.to_string());
            async move { self.api.get_permalink(&ch, &ts).await.unwrap_or_default() }
        };
        let is_dm = |ch: &str| crate::chat::slack::SlackId::is_dm(ch);
        // "#ch の[スレッド]": the thread as a link with words, after its channel
        let thread_of = |ch: &str, url: String, words: String| -> Vec<Seg> {
            let mut v = if is_dm(ch) { vec![text(crate::t!("a DM, ", "DM の"))] } else { vec![channel(ch), text(crate::t!(", ", "の"))] };
            v.push(if url.is_empty() { text(words) } else { link(url, words) });
            v
        };
        let place_of = |ch: &str| -> Vec<Seg> { if is_dm(ch) { vec![text(crate::t!("the Owner's DM", "Owner への DM"))] } else { vec![channel(ch)] } };
        let machine = self.task_machine(t).await;
        let on_machine = |m: &Option<String>| m.as_ref().map_or(String::new(), |m| crate::t!(" (machine {m})", "(マシン {m})"));

        // Where it runs
        let runs: Vec<Seg> = match &t.place {
            Place::Machine { machine, folder } => {
                let short = folder.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or(folder).to_string();
                vec![text(crate::t!("the {short} folder on the machine {machine}", "マシン {machine} の {short} フォルダ"))]
            }
            Place::Channel { channel: ch } => {
                let mut v = vec![text(crate::t!("the folder of ", ""))];
                v.extend(place_of(ch));
                v.push(text(crate::t!("{}", "のフォルダ{}", on_machine(&machine))));
                v
            }
            Place::Thread { channel: ch, thread_ts } => {
                let mut v = vec![text(crate::t!("carrying on ", ""))];
                v.extend(thread_of(ch, permalink(ch, thread_ts).await, crate::t!("a thread's conversation", "スレッドの会話")));
                v.push(text(crate::t!("{}", "の続き{}", on_machine(&machine))));
                v
            }
        };

        // Where the results go
        let one = || crate::t!("one post with the result", "結果を1件投稿する");
        let ja = crate::i18n::lang() == Lang::Ja;
        let same_thread = |ch: &str, ts: &str| matches!(&t.place, Place::Thread { channel, thread_ts } if channel == ch && thread_ts == ts);
        let posts: Vec<Seg> = match (t.mode, &t.post_to, &t.place) {
            (Mode::None, ..) => vec![text(crate::t!(
                "not posted to Slack",
                "Slack には出さない"
            ))],
            (Mode::Result, Some(PostTo { channel: ch, thread_ts: Some(ts) }), _) | (Mode::Result, None, Place::Thread { channel: ch, thread_ts: ts }) => {
                if same_thread(ch, ts) {
                    vec![text(crate::t!("{}, in the same thread", "同じスレッドに{}", one()))]
                } else {
                    let mut v = vec![text(if ja { String::new() } else { format!("{}, in ", one()) })];
                    v.extend(thread_of(ch, permalink(ch, ts).await, crate::t!("a thread", "スレッド")));
                    v.push(text(if ja { format!("に{}", one()) } else { String::new() }));
                    v
                }
            }
            (Mode::Result, Some(PostTo { channel: ch, thread_ts: None }), _) | (Mode::Result, None, Place::Channel { channel: ch }) => {
                let mut v = vec![text(if ja { String::new() } else { format!("{}, in ", one()) })];
                v.extend(place_of(ch));
                v.push(text(if ja { format!("に{}", one()) } else { String::new() }));
                v
            }
            (Mode::Result, None, Place::Machine { .. }) => vec![text(crate::t!("{}, in the Owner's DM", "Owner への DM に{}", one()))],
            (Mode::Thread, _, Place::Thread { .. }) => {
                vec![text(crate::t!("works on in the same thread", "同じスレッドで続けて作業する"))]
            }
            (Mode::Thread, Some(PostTo { channel: ch, .. }), _) | (Mode::Thread, None, Place::Channel { channel: ch }) => {
                let mut v = vec![text(crate::t!("a new thread each run, in ", "毎回 "))];
                v.extend(place_of(ch));
                v.push(text(crate::t!("", "に新しいスレッドを立てて作業する")));
                v
            }
            (Mode::Thread, None, Place::Machine { .. }) => vec![text(crate::t!(
                "a new thread each run, in the Owner's DM",
                "毎回 Owner への DM に新しいスレッドを立てて作業する"
            ))],
        };

        // The last run
        let last: Vec<Seg> = match &t.last_run {
            None => vec![text(crate::t!("not run yet", "まだ動いていません"))],
            Some(l) => {
                let at = last_at.get(&l.run_id).map(|ms| crate::schedule::jst_label(ms - ms % 60_000)).unwrap_or_default();
                let mut v = vec![text(last_said(&l.state, &at))];
                if !l.link.is_empty() {
                    let words = if t.mode == Mode::Thread { crate::t!("open the thread", "スレッドを開く") } else { crate::t!("see the result", "結果を見る") };
                    v.push(text(crate::t!(" (", "(")));
                    v.push(link(l.link.clone(), words));
                    v.push(text(crate::t!(")", ")")));
                }
                v
            }
        };

        let state = if timing.as_ref().is_ok_and(|w| w.finished(now)) {
            crate::t!("☑️ All its runs are over", "☑️ 予定の回は全部終わりました")
        } else if !t.enabled {
            crate::t!("⏸️ Stopped", "⏸️ 止めています")
        } else if let Some(mark) = self.check_list_parts(&t.id).and_then(|(_, m)| m) {
            mark
        } else {
            t.last_run.as_ref().map(|l| last_mark(&l.state)).unwrap_or_default()
        };
        let mut foot = vec![crate::t!("ID {}", "番号 {}", t.id)];
        if !t.labels.is_empty() {
            foot.push(crate::t!("label {}", "ラベル {}", t.labels.join(&crate::t!(", ", "・"))));
        }
        if let Some(l) = &t.last_run {
            foot.push(crate::t!("last run ID {}", "最後の実行 ID {}", l.run_id));
        }
        let mut fields = vec![
            (crate::t!("When", "いつ"), vec![text(when)]),
            (crate::t!("Runs in", "動く場所"), runs),
            (crate::t!("Results", "結果の出し先"), posts),
        ];
        if let Some((more, _)) = self.check_list_parts(&t.id) {
            fields.extend(more);
        }
        fields.push((crate::t!("Last result", "最後の結果"), last));
        look::Item {
            name: t.name.clone(),
            state,
            what: look::what_of(&t.prompt),
            fields,
            foot: foot.join(&crate::t!(" · ", "・")),
        }
    }

    /// Set a task's last run as if it had gone that way (for the samples).
    #[cfg(test)]
    pub(super) fn test_last(&self, task_id: &str, run: u64, state: &str, link: &str) {
        let run_id = format!("{task_id}-R{run}");
        self.log_run((task_id, &run_id, ""), state, serde_json::json!({}));
        self.set_last(task_id, &run_id, state, link);
    }

    /// One task on one line, in the current language (for the agent's tool results).
    async fn list_line(&self, t: &Task, now: u64) -> String {
        self.list_item(t, now, &self.last_event_times()).await.line()
    }

    /// When each run last had something happen, from the run log.
    fn last_event_times(&self) -> HashMap<String, u64> {
        let mut at = HashMap::new();
        for e in self.read_run_log() {
            if let (Some(id), Some(ms)) = (e["run_id"].as_str().filter(|s| !s.is_empty()), e["at_ms"].as_u64()) {
                at.insert(id.to_string(), ms);
            }
        }
        at
    }

    /// The answer to `schedules` (with a label: that label's tasks only) as posts, oldest task first.
    pub(super) async fn schedules_posts(&self, label: Option<&str>) -> Vec<(String, serde_json::Value)> {
        let tasks = self.schedule_book().tasks.clone();
        let labels = self.all_labels();
        let now = now_ms();
        let has = |t: &Task, l: &str| t.labels.iter().any(|x| x.to_lowercase() == l.to_lowercase());
        let one = |s: String| vec![(s.clone(), serde_json::json!([{"type": "section", "text": {"type": "plain_text", "text": s}}]))];
        let mut sub = None;
        let (heading, picked): (String, Vec<&Task>) = match label.map(str::trim).filter(|l| !l.is_empty()) {
            Some(want) => {
                let Some(l) = labels.iter().find(|l| l.to_lowercase() == want.to_lowercase()) else {
                    return one(if labels.is_empty() {
                        crate::t!(
                            "No scheduled tasks have the label \"{want}\". No scheduled task has a label yet.",
                            "ラベル「{want}」の定期タスクはありません。ラベルの付いた定期タスクはまだありません"
                        )
                    } else {
                        let list = labels.join(&crate::t!(", ", "・"));
                        crate::t!("No scheduled tasks have the label \"{want}\". Labels now: {list}", "ラベル「{want}」の定期タスクはありません。今あるラベル: {list}")
                    });
                };
                let group: Vec<&Task> = tasks.iter().filter(|t| has(t, l)).collect();
                let n = group.len();
                sub = Some(crate::t!("Only those with the label {l}", "ラベル {l} の物だけ"));
                (crate::t!("Scheduled tasks ({n})", "定期タスク({n}件)"), group)
            }
            None => {
                if tasks.is_empty() {
                    return one(crate::t!("No scheduled tasks are registered.", "登録してある定期タスクはありません"));
                }
                let n = tasks.len();
                (crate::t!("Scheduled tasks ({n})", "定期タスク({n}件)"), tasks.iter().collect())
            }
        };
        let last_at = self.last_event_times();
        let mut items = Vec::new();
        for t in picked {
            items.push(self.list_item(t, now, &last_at).await);
        }
        look::list_posts(&heading, sub.as_deref(), &items)
    }

    /// The list's posts as text (the notification, then the blocks), for tests.
    #[cfg(test)]
    pub(super) async fn schedules_text(&self, label: Option<&str>) -> String {
        self.schedules_posts(label).await.into_iter().map(|(t, b)| format!("{t}\n{b}")).collect::<Vec<_>>().join("\n")
    }
}

/// How the last run went, as a sentence with its time: "12月5日 09:00 JST に終わりました".
fn last_said(state: &str, at: &str) -> String {
    let ja = crate::i18n::lang() == Lang::Ja;
    let (en, jp, going) = match state {
        "done" => ("finished", "終わりました", false),
        "failed" => ("failed", "失敗しました", false),
        "gave_up" => ("could not run (its machine was offline)", "マシンがオフラインで、動かせませんでした", false),
        "skipped" | "replaced" => ("skipped", "見送りました", false),
        "ended" => ("stopped by a person before the end", "途中で人が止めました", false),
        "waiting" => ("waiting for a free slot on its machine", "いまマシンの空きを待っています", true),
        "held" => ("waiting for its machine to come online", "いまマシンがオンラインになるのを待っています", true),
        _ => ("running now", "いま動いています", true),
    };
    match (at.is_empty(), going, ja) {
        (true, _, true) => jp.to_string(),
        (true, _, false) => sentence(en),
        (false, false, true) => format!("{at} に{jp}"),
        (false, false, false) => format!("{} at {at}", sentence(en)),
        (false, true, true) => format!("{jp}({at} から)"),
        (false, true, false) => format!("{} (since {at})", sentence(en)),
    }
}

/// The mark after a task's name in the list, from how its last run went.
fn last_mark(state: &str) -> String {
    match state {
        "done" => crate::t!("✅ Last run finished", "✅ 前回は終わりました"),
        "failed" => crate::t!("⚠️ Last run failed", "⚠️ 前回は失敗しました"),
        "gave_up" => crate::t!("⚠️ Last run could not start", "⚠️ 前回は動かせませんでした"),
        "skipped" | "replaced" => crate::t!("⏭️ Last run skipped", "⏭️ 前回は見送りました"),
        "ended" => crate::t!("Last run stopped by a person", "前回は人が止めました"),
        "waiting" | "held" => crate::t!("⏳ Waiting to run", "⏳ 動くのを待っています"),
        _ => crate::t!("⏳ Running now", "⏳ いま動いています"),
    }
}

fn sentence(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{Lang, with};

    fn jst() -> Timing {
        When { at: vec!["2030-01-01 00:00".into()], ..Default::default() }.timing().unwrap()
    }

    fn london() -> Timing {
        When { at: vec!["2030-01-01 00:00".into()], time_zone: Some("Europe/London".into()), ..Default::default() }.timing().unwrap()
    }

    /// A notice as its notification reads, with the small line under it.
    fn shown(n: Notice) -> String {
        format!("{}\n[{}]", n.text(), n.foot)
    }

    #[test]
    fn the_approved_lines() {
        // 2026-12-05 09:00 JST
        let run = 1_796_428_800_000u64;
        let t = jst();
        with(Lang::Ja, || {
            assert_eq!(
                shown(heading("後日確認", "## 後日確認の Issue を見る\n詳しく", &t, run, "S12-R5", None)),
                "⏰ 後日確認\n定期タスクの 12月5日 09:00 JST の回です\n[定期タスク・実行 ID S12-R5]"
            );
            assert_eq!(
                shown(heading("x", "", &t, run, "S1-R1", Some(run + 72 * 60_000))),
                "⏰ x\n定期タスクの 12月5日 09:00 JST の回です(10:12 JST に遅れて動きました)\n[定期タスク・実行 ID S1-R1]"
            );
            assert_eq!(
                shown(result_post("後日確認", &t, run, "S12-R5", None, " **晴れ** \n")),
                "⏰ 後日確認の結果\n定期タスクの 12月5日 09:00 JST の回\n晴れ\n[定期タスク・実行 ID S12-R5]"
            );
            assert_eq!(
                shown(failed_line("後日確認", &t, run, "S12-R5", "<#C1> に投稿できませんでした")),
                "⚠️ 後日確認の 12月5日 09:00 JST の回が失敗しました\n理由: <#C1> に投稿できませんでした\n次の回: 1月1日 00:00 JST\n[定期タスク・実行 ID S12-R5]"
            );
            assert_eq!(
                shown(offline_line("後日確認", &t, run, "S12-R5", "nucbox")),
                "⚠️ 後日確認の 12月5日 09:00 JST の回を動かせませんでした\n理由: マシン nucbox がオフラインのままでした\n次の回: 1月1日 00:00 JST\n[定期タスク・実行 ID S12-R5]"
            );
            assert_eq!(
                shown(skipped_line("x", &t, run, "S12-R5")),
                "⏭️ xの 12月5日 09:00 JST の回を見送りました\n理由: agentgw が12時間より長く止まっていました\n次の回: 1月1日 00:00 JST\n[定期タスク・実行 ID S12-R5]"
            );
            assert_eq!(
                shown(limit_line("x", &t, run, "S12-R5", "nucbox", 3)),
                "⏭️ xの 12月5日 09:00 JST の回を見送りました\n理由: マシン nucbox で動いている定期タスクが上限の3つに達していました\n次の回: 1月1日 00:00 JST\n[定期タスク・実行 ID S12-R5]"
            );
        });
        with(Lang::En, || {
            assert_eq!(
                shown(heading("check", "Look at the issues", &t, run, "S12-R5", None)),
                "⏰ check\nScheduled task, the Dec 5 09:00 JST run\n[Scheduled task · run ID S12-R5]"
            )
        });
    }

    #[test]
    fn lines_for_a_task_in_another_zone_add_japan_time() {
        // 2026-12-05 09:00 in London = 18:00 JST
        let run = 1_796_461_200_000u64;
        let t = london();
        with(Lang::Ja, || {
            assert!(heading("x", "", &t, run, "S12-R5", None).text().contains("12月5日 09:00 ロンドン時間(18:00 JST) の回です"));
            assert!(
                heading("x", "", &t, run, "S12-R5", Some(run + 72 * 60_000)).text().contains("(10:12 ロンドン時間・19:12 JST に遅れて動きました)")
            );
        });
    }

    #[test]
    fn failure_reasons_are_fixed_lines() {
        with(Lang::Ja, || {
            assert_eq!(reason("refused", "the project folder /x/y is missing", "pve"), "フォルダ /x/y がマシン pve にありません");
            assert_eq!(reason("refused", crate::chat::SCHEDULED_NO_RECORD, "pve"), "スレッドの会話の記録が無く、続きから動かせませんでした");
            assert_eq!(reason("failed", crate::chat::SCHEDULED_NO_RESULT, "pve"), "Claude が結果を書かずに終わりました");
            assert_eq!(reason("failed", crate::chat::SCHEDULED_PERMISSION, "pve"), "許可の確認が要る操作で止まりました");
            assert_eq!(reason("failed", "authentication_failed", "pve"), "Claude のサインインが切れています");
            assert_eq!(reason("failed", "server_error", "pve"), "Claude がエラーで止まりました");
            assert_eq!(unregistered("pve"), "マシン pve が agentgw に登録されていません");
            assert_eq!(thread_gone("C1"), "結果を出すスレッド(<#C1>)が消えていました");
        });
    }

    #[test]
    fn the_cap_is_per_machine() {
        assert_eq!(max_for(None, "pve"), 3);
        assert_eq!(max_for(Some("5"), "pve"), 5);
        assert_eq!(max_for(Some("3,3dwin=1,nucbox=5"), "3dwin"), 1);
        assert_eq!(max_for(Some("3,3dwin=1,nucbox=5"), "nucbox"), 5);
        assert_eq!(max_for(Some("3,3dwin=1"), "dock"), 3);
        assert_eq!(max_for(Some("3dwin=1"), "dock"), DEFAULT_MAX);
    }

    #[test]
    fn names_are_checked() {
        assert!(check_name("OPS-109 の後日確認").is_ok());
        assert!(check_name("").is_err());
        assert!(check_name(&"あ".repeat(41)).is_err());
        assert!(check_name(&"あ".repeat(40)).is_ok());
        assert!(check_name("a\nb").is_err());
        assert!(check_name("<#C1> の見張り").is_err());
        assert!(check_name("「後日」確認").is_err());
        assert!(check_name("S12").is_err());
        assert!(check_name("S12-R5").is_err());
        assert!(check_name("S12 の続き").is_ok());
    }

    #[test]
    fn labels_are_checked_and_spelled_alike() {
        assert!(check_label("後日確認").is_ok());
        assert!(check_label("ops-109_a").is_ok());
        assert!(check_label("two words").is_err());
        assert!(check_label("「x」").is_err());
        assert!(check_label("<#C1>").is_err());
        assert!(check_label("S12").is_err());
        assert!(check_label(&"a".repeat(21)).is_err());
        let existing = vec!["OPS".to_string()];
        assert_eq!(read_labels(&serde_json::json!(["ops", "nucbox"]), &existing).unwrap(), vec!["OPS", "nucbox"]);
        assert!(read_labels(&serde_json::json!(["a", "b", "c"]), &[]).is_err(), "two at most");
        assert!(read_labels(&serde_json::json!(["a", "A"]), &[]).is_err(), "the same label twice");
        assert_eq!(read_labels(&serde_json::json!([]), &[]).unwrap(), Vec::<String>::new());
        assert_eq!(read_labels(&serde_json::json!("[\"x\"]"), &[]).unwrap(), vec!["x"], "a list sent as text");
    }

    #[test]
    fn a_made_up_name_starts_with_the_instruction() {
        assert_eq!(prompt_head("OPS-109 の後日確認をして、残っている作業を CoS に知らせる"), "OPS-109 の後日確認をして、残って…");
        assert_eq!(prompt_head("\n  <@U1> check   <#C1|x> disk\nmore"), "check disk");
        assert_eq!(prompt_head("short"), "short");
    }

    #[test]
    fn run_numbers_and_states() {
        assert_eq!(run_no("S12-R5"), 5);
        assert_eq!(run_no("S3-R14"), 14);
        let ev = |e: &str| serde_json::json!({"event": e});
        let (a, b, c) = (ev("due"), ev("handed"), ev("done"));
        assert_eq!(state_of(&[&a, &b]), "running");
        assert_eq!(state_of(&[&a, &b, &c]), "done");
        let w = ev("waiting");
        assert_eq!(state_of(&[&a, &w]), "waiting");
    }

    #[test]
    fn results_are_cut_at_the_limit() {
        assert_eq!(cut("short"), "short");
        let long = "あ".repeat(RESULT_MAX + 10);
        let c = cut(&long);
        assert!(c.starts_with(&"あ".repeat(RESULT_MAX)));
        assert!(c.ends_with("[cut at 20000 characters]"));
    }

    #[test]
    fn what_counts_towards_the_cap() {
        let task = |mode, place| Task {
            id: "S1".into(),
            name: "x".into(),
            name_auto: false,
            prompt: "p".into(),
            place,
            when: When::default(),
            mode,
            post_to: None,
            late: Late::Once,
            enabled: true,
            created_ms: 0,
            last_due_ms: None,
            next_run: 1,
            last_run: None,
            labels: Vec::new(),
            rest: Default::default(),
        };
        let thread = Place::Thread { channel: "C1".into(), thread_ts: "1.0".into() };
        let chan = Place::Channel { channel: "C1".into() };
        assert!(!task(Mode::Thread, thread.clone()).starts_claude(), "carrying on a thread's own session");
        assert!(task(Mode::Result, thread).starts_claude(), "a copy of the thread's conversation");
        assert!(task(Mode::Thread, chan.clone()).starts_claude());
        assert!(task(Mode::None, chan).starts_claude());
    }
}
