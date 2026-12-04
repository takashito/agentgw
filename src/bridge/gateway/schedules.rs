//! Scheduled tasks: instructions the gateway hands to an agent at set times (`schedule_add` and the
//! other `schedule_*` tools, the `schedules` command).
//!
//! The gateway keeps them in [`FILE`] and looks every [`ROUND`] for runs that are due. A run goes the
//! way a request between agents goes — [`super::Fleet::hand_ask`]'s path, held for a machine that is
//! offline — as a [`DeliveryKind::Task`](crate::chat::DeliveryKind::Task) carrying a
//! [`ScheduledMark`], so the agent can tell it from a person's answer and the machine keeps only the
//! newest run of a task waiting in a thread. How each run went is one line in [`RUNS_LOG`].
//!
//! Where a run happens: a new thread in a channel (or in the Owner's DM, for a machine and folder),
//! or the conversation of an existing thread. Every time is Japan time.

use super::{Fleet, held, now_ms, rlog};
use crate::chat::ScheduledMark;
use crate::i18n::Lang;
use crate::schedule::{When, from_ms, run_label, time_label, to_ms};
use std::sync::Arc;

/// The tasks, in the state directory.
pub const FILE: &str = "schedules.json";
/// One line per run event, in the state directory.
pub const RUNS_LOG: &str = "schedule-runs.jsonl";
/// How often due runs are looked for.
const ROUND: std::time::Duration = std::time::Duration::from_secs(20);
/// A run started later than this after its time is "late": its heading says when it ran.
const LATE_AFTER_MS: u64 = 3 * 60_000;
/// Runs missed by more than this (the gateway was stopped) are not run: said instead.
const LATE_LIMIT_MS: u64 = 12 * 3_600_000;
/// A run nobody heard the end of is forgotten after this.
const OPEN_RUN_MS: u64 = 24 * 3_600_000;
/// The longest name kept.
const NAME_MAX: usize = 60;

/// Where a task runs.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Place {
    /// A machine registered with this gateway, in this folder. The thread is in the Owner's DM.
    Machine { machine: String, folder: String },
    /// A channel or DM: the machine and folder it is set to.
    Channel { channel: String },
    /// An existing thread: its conversation goes on.
    Thread { channel: String, thread_ts: String },
}

/// What a run shows in Slack.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Output {
    /// Nothing: the instruction says what to post, if anything.
    None,
    /// One post with the result.
    Result,
    /// A thread with the work in it.
    #[default]
    Thread,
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

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Task {
    pub id: u64,
    pub name: String,
    pub prompt: String,
    pub place: Place,
    pub when: When,
    #[serde(default)]
    pub output: Output,
    #[serde(default)]
    pub late: Late,
    pub enabled: bool,
    pub created_ms: u64,
    /// The thread whose agent added it, `channel/thread_ts`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_in: Option<String>,
    /// The time (ms) of the last run that came due and was dealt with (run, held or skipped).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_due_ms: Option<u64>,
    /// Fields a later version wrote, kept as they are.
    #[serde(flatten)]
    pub rest: serde_json::Map<String, serde_json::Value>,
}

/// A run under way: its thread, so how it ends (a reply, a failure) can be told to people.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OpenRun {
    pub task: u64,
    pub name: String,
    pub channel: String,
    pub thread_ts: String,
    pub run_ms: u64,
    pub output: Output,
    pub ja: bool,
    pub since_ms: u64,
}

#[derive(Default, Debug)]
pub struct ScheduleBook {
    loaded: bool,
    pub tasks: Vec<Task>,
    pub runs: Vec<OpenRun>,
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Saved {
    #[serde(default)]
    tasks: Vec<Task>,
    #[serde(default)]
    runs: Vec<OpenRun>,
}

fn lang_of(ja: bool) -> Lang {
    if ja { Lang::Ja } else { Lang::En }
}

/// The run's heading: the first post of its thread. Approved wording.
pub fn heading(name: &str, run_ms: u64, late_at: Option<u64>) -> String {
    let run = run_label(from_ms(run_ms));
    let late = late_at.map_or(String::new(), |at| {
        crate::t!(" (ran late at {})", "({} に遅れて動きました)", time_label(from_ms(at)))
    });
    crate::t!("Scheduled task \"{name}\" {run}{late}", "定期タスク「{name}」 {run}{late}")
}

/// A run that failed. Approved wording; `why` is one of [`reason`]'s lines.
pub fn failed_line(name: &str, run_ms: u64, why: &str) -> String {
    let at = time_label(from_ms(run_ms));
    crate::t!("Scheduled task \"{name}\" failed at {at}: {why}", "定期タスク「{name}」が {at} に失敗しました: {why}")
}

/// A run that could not start: its machine stayed offline. Approved wording.
pub fn offline_line(name: &str, run_ms: u64, machine: &str) -> String {
    let at = time_label(from_ms(run_ms));
    crate::t!(
        "Could not run scheduled task \"{name}\" at {at}. The machine {machine} is not connected.",
        "定期タスク「{name}」を {at} に動かせませんでした。マシン {machine} がつながっていません"
    )
}

/// A run missed while the gateway was stopped for too long.
pub fn skipped_line(name: &str, run_ms: u64) -> String {
    let run = run_label(from_ms(run_ms));
    crate::t!(
        "Did not run the {run} run of scheduled task \"{name}\": agentgw had been stopped for more than 12 hours.",
        "定期タスク「{name}」の {run} の回は動かしませんでした。agentgw が12時間より長く止まっていました"
    )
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
    let t = text.to_lowercase();
    if outcome == "failed" && (t.contains("auth") || t.contains("login") || t.contains("sign")) {
        return crate::t!("Claude's sign-in has expired", "Claude のサインインが切れています");
    }
    crate::t!("Claude stopped with an error", "Claude がエラーで止まりました")
}

/// R2: the machine is no longer registered.
fn unregistered(machine: &str) -> String {
    crate::t!("the machine {machine} is not registered with agentgw", "マシン {machine} が agentgw に登録されていません")
}

/// What the agent is told after the task's instruction (English: read by the agent only).
fn instruction(prompt: &str, output: Output) -> String {
    let how = match output {
        Output::Thread => "Do the work in this thread and post the result here with reply.",
        Output::Result => "When you are done, write the result with one reply (kind done): that reply is shown as the result.",
        Output::None => "Post nothing unless the instruction above says to.",
    };
    format!("{prompt}\n\n({how})")
}

/// The book, read back from [`FILE`] the first time.
fn load(dir: &crate::state_dir::StateDir) -> Saved {
    serde_json::from_value(dir.read_json_or(FILE, serde_json::json!({}))).unwrap_or_default()
}

impl Fleet {
    fn schedule_book(&self) -> std::sync::MutexGuard<'_, ScheduleBook> {
        let mut book = self.schedules.lock().unwrap_or_else(|e| e.into_inner());
        if !book.loaded {
            book.loaded = true;
            let saved = load(&self.dir);
            book.tasks = saved.tasks;
            book.runs = saved.runs;
        }
        book
    }

    fn save_schedules(&self, book: &ScheduleBook) {
        let saved = Saved { tasks: book.tasks.clone(), runs: book.runs.clone() };
        let value = serde_json::to_value(&saved).unwrap_or_else(|_| serde_json::json!({}));
        if let Err(e) = self.dir.write_json_atomic(FILE, &value) {
            rlog("error", &format!("schedule: could not write {FILE}: {e}"));
        }
    }

    /// One line in [`RUNS_LOG`].
    fn log_run(&self, task: u64, name: &str, run_ms: u64, event: &str, place: &str, detail: &str) {
        let line = serde_json::json!({
            "at": crate::clock::iso8601_shown(now_ms()),
            "task": task,
            "name": name,
            "run": run_label(from_ms(run_ms)),
            "event": event,
            "where": place,
            "detail": detail,
        });
        rlog("info", &format!("schedule: task {task} \"{name}\" run {}: {event} {place} {detail}", run_label(from_ms(run_ms))));
        let written = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.path().join(RUNS_LOG))
            .and_then(|mut f| std::io::Write::write_all(&mut f, format!("{line}\n").as_bytes()));
        if let Err(e) = written {
            rlog("error", &format!("schedule: could not write {RUNS_LOG}: {e}"));
        }
    }

    pub(crate) async fn drive_schedules(self: Arc<Self>) {
        let mut tick = tokio::time::interval(ROUND);
        loop {
            tick.tick().await;
            self.schedule_round(now_ms()).await;
        }
    }

    /// One look: start the runs that came due, skip the ones missed for too long.
    pub(crate) async fn schedule_round(&self, now: u64) {
        let due: Vec<(Task, u64, u64)> = {
            let mut book = self.schedule_book();
            let mut due = Vec::new();
            for t in book.tasks.iter_mut().filter(|t| t.enabled) {
                let Ok(timing) = t.when.timing() else { continue };
                let base = t.last_due_ms.unwrap_or(t.created_ms);
                if let Some((_, latest)) = timing.due(from_ms(base), from_ms(now)) {
                    let latest_ms = to_ms(latest);
                    t.last_due_ms = Some(latest_ms);
                    due.push((t.clone(), latest_ms, now.saturating_sub(latest_ms)));
                }
            }
            // Runs nobody heard the end of are dropped after a day
            book.runs.retain(|r| now.saturating_sub(r.since_ms) < OPEN_RUN_MS);
            if !due.is_empty() {
                self.save_schedules(&book);
            }
            due
        };
        for (task, run_ms, late_by) in due {
            let ja = self.task_ja(&task);
            if late_by > LATE_AFTER_MS && task.late == Late::Skip {
                self.log_run(task.id, &task.name, run_ms, "skipped", "", "missed while agentgw was stopped (late: skip)");
                continue;
            }
            if late_by > LATE_LIMIT_MS {
                self.log_run(task.id, &task.name, run_ms, "skipped", "", "missed by more than 12 hours");
                let line = crate::i18n::with(lang_of(ja), || skipped_line(&task.name, run_ms));
                self.say_for(&task, None, &line).await;
                continue;
            }
            let late_at = (late_by > LATE_AFTER_MS).then_some(now);
            self.start_run(&task, run_ms, late_at, ja, now).await;
        }
    }

    /// Whether a task's posts are in Japanese: the thread's language for a thread, otherwise the
    /// instruction's (any Japanese letter).
    fn task_ja(&self, task: &Task) -> bool {
        if let Place::Thread { channel, thread_ts } = &task.place
            && let Some(l) = crate::bridge::thread_lang::recorded(channel, thread_ts)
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

    /// Post `text` where a task tells people about itself: the thread of the run (`run`) when its
    /// work shows in a thread, otherwise where its new threads go; the home channel when it shows nothing.
    async fn say_for(&self, task: &Task, run: Option<(&str, &str)>, text: &str) {
        if task.output == Output::None {
            self.post_home(text).await;
            return;
        }
        if let Some((ch, th)) = run {
            self.post(ch, Some(th), text).await;
            return;
        }
        match &task.place {
            Place::Thread { channel, thread_ts } => self.post(channel, Some(thread_ts), text).await,
            Place::Channel { channel } => self.post(channel, None, text).await,
            Place::Machine { .. } => match self.owner_dm().await {
                Ok(dm) => self.post(&dm, None, text).await,
                Err(e) => {
                    rlog("error", &format!("schedule: no DM to the Owner ({e}); posting at home instead"));
                    self.post_home(text).await;
                }
            },
        }
    }

    /// Start one run: post its heading where it goes, then hand the instruction over (held while
    /// its machine is offline).
    async fn start_run(&self, task: &Task, run_ms: u64, late_at: Option<u64>, ja: bool, now: u64) {
        let lang = lang_of(ja);
        let fail = |why: String| crate::i18n::with(lang, || failed_line(&task.name, run_ms, &why));
        // Where the run's thread is, and the machine and folder for a machine's task
        let (channel, root, folder) = match &task.place {
            Place::Machine { machine, folder } => {
                if machine != &self.self_id && !self.access().machines.contains_key(machine) {
                    self.log_run(task.id, &task.name, run_ms, "failed", "", &format!("machine {machine} is not registered"));
                    let why = crate::i18n::with(lang, || unregistered(machine));
                    self.say_for(task, None, &fail(why)).await;
                    return;
                }
                let dm = match self.owner_dm().await {
                    Ok(dm) => dm,
                    Err(e) => {
                        self.log_run(task.id, &task.name, run_ms, "failed", "", &format!("no DM to the Owner: {e}"));
                        self.post_home(&fail(crate::i18n::with(lang, || reason("failed", "", "")))).await;
                        return;
                    }
                };
                let text = crate::i18n::with(lang, || heading(&task.name, run_ms, late_at));
                let Some(root) = self.post_heading(task, run_ms, &dm, None, &text).await else { return };
                // The thread goes to the machine, whatever the DM is set to
                self.remember_route(&root, machine).await;
                (dm, root, Some(folder.clone()))
            }
            Place::Channel { channel } => {
                let text = crate::i18n::with(lang, || heading(&task.name, run_ms, late_at));
                let Some(root) = self.post_heading(task, run_ms, channel, None, &text).await else { return };
                (channel.clone(), root, None)
            }
            Place::Thread { channel, thread_ts } => (channel.clone(), thread_ts.clone(), None),
        };
        if task.output != Output::None {
            crate::bridge::thread_lang::set(&channel, &root, lang);
        }
        // The post the instruction is shown as: the heading (a new thread's root, or a line in the thread)
        let ts = match &task.place {
            Place::Thread { .. } if task.output == Output::Thread => {
                let text = crate::i18n::with(lang, || heading(&task.name, run_ms, late_at));
                match self.post_heading(task, run_ms, &channel, Some(&root), &text).await {
                    Some(ts) => ts,
                    None => return,
                }
            }
            Place::Thread { .. } => super::stop_ts(),
            _ => root.clone(),
        };
        let mark = ScheduledMark {
            id: task.id,
            name: task.name.clone(),
            run: crate::i18n::with(lang, || run_label(from_ms(run_ms))),
            resume_only: matches!(task.place, Place::Thread { .. }),
            folder,
        };
        let d = crate::bridge::asks::AgentDelivery {
            channel: channel.clone(),
            thread_ts: root.clone(),
            ts,
            text: instruction(&task.prompt, task.output),
            origin_channel: None,
            origin_thread: None,
            kind: crate::chat::DeliveryKind::Task,
            needs_human: false,
            quotes: Default::default(),
            auto_title: None,
            scheduled: Some(mark),
        };
        let place = format!("{channel}/{root}");
        // Waits no longer than the next run (or the hold time)
        let next = task.when.timing().ok().and_then(|t| t.next_after(from_ms(now))).map(to_ms);
        let until = next.map_or(now + self.hold_ms(), |n| n.min(now + self.hold_ms()));
        match self.hand_scheduled(d, now, until).await {
            Ok(None) => self.log_run(task.id, &task.name, run_ms, "started", &place, ""),
            Ok(Some(machine)) => self.log_run(task.id, &task.name, run_ms, "held", &place, &format!("{machine} is offline")),
            Err(e) => {
                self.log_run(task.id, &task.name, run_ms, "failed", &place, &e);
                let why = crate::i18n::with(lang, || reason("failed", &e, ""));
                self.say_for(task, Some((&channel, &root)), &fail(why)).await;
                return;
            }
        }
        let mut book = self.schedule_book();
        book.runs.retain(|r| !(r.channel == channel && r.thread_ts == root));
        book.runs.push(OpenRun {
            task: task.id,
            name: task.name.clone(),
            channel,
            thread_ts: root,
            run_ms,
            output: task.output,
            ja,
            since_ms: now,
        });
        self.save_schedules(&book);
    }

    /// Post a run's heading; on failure the run is logged as failed and `None` returned.
    async fn post_heading(&self, task: &Task, run_ms: u64, channel: &str, thread: Option<&str>, text: &str) -> Option<String> {
        match self.api.post_message_no_unfurl(channel, text, thread).await {
            Ok(ts) => Some(ts),
            Err(e) => {
                self.log_run(task.id, &task.name, run_ms, "failed", channel, &format!("could not post the heading: {e}"));
                if task.output != Output::None {
                    // Said at home: the place itself refused the post
                    let lang = lang_of(self.task_ja(task));
                    let why = crate::i18n::with(lang, || reason("failed", &e, ""));
                    self.post_home(&crate::i18n::with(lang, || failed_line(&task.name, run_ms, &why))).await;
                }
                None
            }
        }
    }

    /// Hand a run to its thread's machine, or hold it until `until` while that machine is offline
    /// (an earlier run of the same task still held is dropped: this one stands for it).
    /// `Ok(None)` = handed over, `Ok(Some(machine))` = held.
    async fn hand_scheduled(&self, d: crate::bridge::asks::AgentDelivery, now: u64, until: u64) -> Result<Option<String>, String> {
        let task = d.scheduled.as_ref().map_or(0, |m| m.id);
        let dropped = {
            let mut book = self.held.lock().unwrap_or_else(|e| e.into_inner());
            let gone = book.drop_scheduled(task);
            if !gone.is_empty() {
                book.save(&self.dir);
            }
            gone
        };
        for h in &dropped {
            let run = h.delivery.scheduled.as_ref().map(|m| m.run.clone()).unwrap_or_default();
            rlog("info", &format!("schedule: task {task}: the held run {run} is replaced by a newer one"));
        }
        if let Some(machine) = self.offline_machine(&d.channel, &d.thread_ts).await {
            self.remember_route(&d.thread_ts, &machine).await;
            let mut book = self.held.lock().unwrap_or_else(|e| e.into_inner());
            let id = book.hold(&machine, d, now, false);
            book.set_until(id, until);
            book.save(&self.dir);
            return Ok(Some(machine));
        }
        let (decision, to) = self.agent_route(&d.channel, &d.thread_ts).await?;
        self.remember_route(&d.thread_ts, &to).await;
        if matches!(decision, super::Delivery::Local) {
            self.msg_tx.send(d.into()).await.map_err(|_| "this Bridge is shutting down".to_string())?;
            return Ok(None);
        }
        let held = {
            let mut book = self.held.lock().unwrap_or_else(|e| e.into_inner());
            let id = book.hold(&to, d, now, false);
            book.set_until(id, until);
            book.save(&self.dir);
            book.to_send_one(id)
        };
        let Some(held) = held else { return Ok(None) };
        if self.send_held(&to, &held) {
            return Ok(None);
        }
        Ok(Some(to))
    }

    /// A held run was handed over to its machine that came back.
    pub(super) fn schedule_handed(&self, h: &held::Held) {
        let Some(m) = &h.delivery.scheduled else { return };
        let run_ms = self.schedule_book().runs.iter().find(|r| r.task == m.id && r.thread_ts == h.delivery.thread_ts).map_or(0, |r| r.run_ms);
        self.log_run(m.id, &m.name, run_ms, "handed", &format!("{}/{}", h.delivery.channel, h.delivery.thread_ts), &h.machine);
    }

    /// A held run was given up: its machine stayed offline until the next run (or the hold time).
    pub(super) async fn schedule_gave_up(&self, h: &held::Held) {
        let Some(m) = &h.delivery.scheduled else { return };
        let (ch, th) = (h.delivery.channel.clone(), h.delivery.thread_ts.clone());
        let found = {
            let mut book = self.schedule_book();
            let run = book.runs.iter().position(|r| r.channel == ch && r.thread_ts == th).map(|i| book.runs.remove(i));
            let task = book.tasks.iter().find(|t| t.id == m.id).cloned();
            self.save_schedules(&book);
            (run, task)
        };
        let (run, task) = found;
        let run_ms = run.as_ref().map_or(0, |r| r.run_ms);
        self.log_run(m.id, &m.name, run_ms, "gave_up", &format!("{ch}/{th}"), &format!("{} stayed offline", h.machine));
        let ja = run.as_ref().map_or(false, |r| r.ja);
        let line = crate::i18n::with(lang_of(ja), || offline_line(&m.name, run_ms, &h.machine));
        match task {
            Some(task) => self.say_for(&task, Some((&ch, &th)), &line).await,
            None => self.post_home(&line).await,
        }
    }

    /// How a run's thread answered (`AgentReply`). Only a run's own thread is read here; anything
    /// else is left to the asks.
    pub(super) async fn schedule_reply(&self, channel: &str, thread: &str, text: &str, outcome: &str) {
        let found = {
            let book = self.schedule_book();
            book.runs.iter().find(|r| r.channel == channel && r.thread_ts == thread).cloned().map(|r| {
                let task = book.tasks.iter().find(|t| t.id == r.task).cloned();
                (r, task)
            })
        };
        let Some((run, task)) = found else { return };
        let place = format!("{channel}/{thread}");
        let close = |fleet: &Fleet| {
            let mut book = fleet.schedule_book();
            book.runs.retain(|r| !(r.channel == channel && r.thread_ts == thread));
            fleet.save_schedules(&book);
        };
        match outcome {
            "reply" | "no_reply" => {
                self.log_run(run.task, &run.name, run.run_ms, "done", &place, outcome);
                close(self);
            }
            "failed" | "refused" => {
                self.log_run(run.task, &run.name, run.run_ms, "failed", &place, &format!("{outcome}: {text}"));
                close(self);
                let machine = self.thread_routes.lock().await.get(thread).cloned().unwrap_or_else(|| self.self_id.clone());
                let lang = lang_of(run.ja);
                let line = crate::i18n::with(lang, || failed_line(&run.name, run.run_ms, &reason(outcome, text, &machine)));
                match task {
                    Some(task) => self.say_for(&task, Some((channel, thread)), &line).await,
                    None => self.post_home(&line).await,
                }
            }
            // A person closed or deleted it: not a failure
            "closed" | "deleted" | "cancelled" | "exited" | "stopped" => {
                self.log_run(run.task, &run.name, run.run_ms, "ended", &place, outcome);
                close(self);
            }
            _ => {}
        }
    }
}

/// Read `args[key]` as a bool, also when an agent sent it as text ("true").
fn flag(v: &serde_json::Value) -> Option<bool> {
    v.as_bool().or_else(|| match v.as_str().map(str::trim) {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    })
}

/// A task's name from the start of its instruction, when none was given.
fn name_from(prompt: &str) -> String {
    prompt.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default().chars().take(20).collect()
}

impl Fleet {
    /// The task an agent names by `id` (number or text) or `name`.
    fn find_task(book: &ScheduleBook, args: &serde_json::Value) -> Result<usize, String> {
        let id = args["id"].as_u64().or_else(|| args["id"].as_str().and_then(|t| t.trim().parse().ok()));
        let name = args["name"].as_str().map(str::trim).filter(|n| !n.is_empty());
        book.tasks
            .iter()
            .position(|t| Some(t.id) == id || name.is_some_and(|n| n == t.name))
            .ok_or_else(|| "no scheduled task with that id or name (see schedule_list)".to_string())
    }

    /// The `schedule_*` tools. Results and errors are for the agent (English).
    pub(crate) async fn schedule_tool(&self, from_channel: &str, from_thread: &str, action: &str, args: &serde_json::Value) -> Result<serde_json::Value, String> {
        let now = now_ms();
        match action {
            "add" => {
                let task = self.new_task(from_channel, from_thread, args, now).await?;
                let next = task.when.timing().ok().and_then(|t| t.next_after(from_ms(now)));
                let line = crate::i18n::with(Lang::En, || async { self.list_line(&task, now).await });
                let line = line.await;
                let out = serde_json::json!({
                    "id": task.id,
                    "name": task.name,
                    "next_run": next.map(|t| crate::i18n::with(Lang::En, || run_label(t))),
                    "line": line,
                });
                let mut book = self.schedule_book();
                book.tasks.push(task.clone());
                self.save_schedules(&book);
                drop(book);
                self.log_run(task.id, &task.name, 0, "added", &format!("{from_channel}/{from_thread}"), "");
                Ok(out)
            }
            "remove" => {
                let mut book = self.schedule_book();
                let i = Self::find_task(&book, args)?;
                let t = book.tasks.remove(i);
                self.save_schedules(&book);
                drop(book);
                self.log_run(t.id, &t.name, 0, "removed", &format!("{from_channel}/{from_thread}"), "");
                Ok(serde_json::json!({"removed": t.id, "name": t.name}))
            }
            "enable" => {
                let enabled = flag(&args["enabled"]).ok_or("enabled (true or false) is required")?;
                let mut book = self.schedule_book();
                let i = Self::find_task(&book, args)?;
                book.tasks[i].enabled = enabled;
                // Turned back on: runs that came due while it was off are not run
                if enabled {
                    book.tasks[i].last_due_ms = Some(now);
                }
                let (id, name) = (book.tasks[i].id, book.tasks[i].name.clone());
                self.save_schedules(&book);
                drop(book);
                self.log_run(id, &name, 0, if enabled { "enabled" } else { "disabled" }, &format!("{from_channel}/{from_thread}"), "");
                Ok(serde_json::json!({"id": id, "name": name, "enabled": enabled}))
            }
            "list" => {
                let tasks = self.schedule_book().tasks.clone();
                let mut out = Vec::new();
                for t in &tasks {
                    let line = crate::i18n::with(Lang::En, || async { self.list_line(t, now).await }).await;
                    let next = t.when.timing().ok().and_then(|w| w.next_after(from_ms(now)));
                    out.push(serde_json::json!({
                        "id": t.id,
                        "name": t.name,
                        "enabled": t.enabled,
                        "line": line,
                        "next_run": next.map(|n| crate::i18n::with(Lang::En, || run_label(n))),
                        "prompt": t.prompt,
                    }));
                }
                Ok(serde_json::json!({"tasks": out}))
            }
            other => Err(format!("unknown scheduled task action {other}")),
        }
    }

    /// A task from `schedule_add`'s arguments, checked.
    async fn new_task(&self, from_channel: &str, from_thread: &str, args: &serde_json::Value, now: u64) -> Result<Task, String> {
        let s = |k: &str| args[k].as_str().map(str::trim).filter(|v| !v.is_empty()).map(str::to_string);
        let prompt = s("prompt").ok_or("prompt is required: the instruction the agent is given at each run")?;
        let name: String = s("name").unwrap_or_else(|| name_from(&prompt)).chars().take(NAME_MAX).collect();
        let when: When = match &args["when"] {
            serde_json::Value::String(t) => serde_json::from_str(t),
            v => serde_json::from_value(v.clone()),
        }
        .map_err(|e| format!("when: {e}"))?;
        let timing = when.timing().map_err(|e| format!("when: {e}"))?;
        if timing.finished(from_ms(now)) {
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
                if !crate::chat::slack::SlackId::is_dm(&channel) && !self.api.is_member(&channel).await.unwrap_or(false) {
                    return Err(format!("the bot is not in {channel}: invite it first, or pick another channel"));
                }
                match thread_ts {
                    Some(thread_ts) => Place::Thread { channel, thread_ts },
                    None => Place::Channel { channel },
                }
            }
            (Some(_), None, ..) | (None, Some(_), ..) => return Err("machine and folder go together".into()),
            (None, None, None, Some(_)) => return Err("thread_ts goes with channel".into()),
            _ => return Err("give one place: machine with folder, or channel (with thread_ts for an existing thread)".into()),
        };
        let output = match s("output").as_deref() {
            None | Some("thread") => Output::Thread,
            Some("result") | Some("none") => {
                return Err("output result and none are not available yet: use thread (the default)".into());
            }
            Some(other) => return Err(format!("output is none, result or thread, not {other}")),
        };
        let late = match s("late").as_deref() {
            None | Some("once") => Late::Once,
            Some("skip") => Late::Skip,
            Some(other) => return Err(format!("late is once or skip, not {other}")),
        };
        let enabled = flag(&args["enabled"]).unwrap_or(true);
        let book = self.schedule_book();
        if book.tasks.iter().any(|t| t.name == name) {
            return Err(format!("a scheduled task named {name} exists already: pick another name, or remove that one"));
        }
        let id = book.tasks.iter().map(|t| t.id).max().map_or(1, |m| m + 1);
        drop(book);
        Ok(Task {
            id,
            name,
            prompt,
            place,
            when,
            output,
            late,
            enabled,
            created_ms: now,
            created_in: Some(format!("{from_channel}/{from_thread}")),
            last_due_ms: None,
            rest: Default::default(),
        })
    }

    /// One line of the list, in the current language: "name — daily 09:00 JST (except weekends) —
    /// new thread in #agentops — on". Approved wording.
    async fn list_line(&self, t: &Task, now: u64) -> String {
        let timing = t.when.timing();
        let when = timing.as_ref().map(|w| w.describe()).unwrap_or_else(|e| e.clone());
        let link = |ch: &str, ts: &str| {
            let (ch, ts) = (ch.to_string(), ts.to_string());
            async move { self.api.get_permalink(&ch, &ts).await.unwrap_or(ts) }
        };
        let dm = |ch: &str| crate::chat::slack::SlackId::is_dm(ch);
        let out = match (&t.output, &t.place) {
            (Output::None, _) => crate::t!("nothing posted", "出さない"),
            (Output::Thread, Place::Thread { channel, thread_ts }) => {
                let l = link(channel, thread_ts).await;
                crate::t!("continues thread {l}", "スレッド {l} の続き")
            }
            (Output::Result, Place::Thread { channel, thread_ts }) => {
                let l = link(channel, thread_ts).await;
                crate::t!("result only in thread {l}", "スレッド {l} に結果だけ")
            }
            (Output::Thread, Place::Channel { channel }) if !dm(channel) => {
                crate::t!("new thread in <#{channel}>", "<#{channel}> の新しいスレッド")
            }
            (Output::Result, Place::Channel { channel }) if !dm(channel) => {
                crate::t!("result only in <#{channel}>", "<#{channel}> に結果だけ")
            }
            (Output::Thread, _) => crate::t!("new thread in the Owner's DM", "Owner への DM の新しいスレッド"),
            (Output::Result, _) => crate::t!("result only in the Owner's DM", "Owner への DM に結果だけ"),
        };
        let state = if timing.as_ref().is_ok_and(|w| w.finished(from_ms(now))) {
            crate::t!("finished", "終わった")
        } else if t.enabled {
            crate::t!("on", "有効")
        } else {
            crate::t!("off", "無効")
        };
        format!("{} — {when} — {out} — {state}", t.name)
    }

    /// The answer to `schedules`: one line per task, oldest first.
    pub(super) async fn schedules_text(&self) -> String {
        let tasks = self.schedule_book().tasks.clone();
        if tasks.is_empty() {
            return crate::t!("No scheduled tasks are registered.", "登録してある定期タスクはありません");
        }
        let now = now_ms();
        let mut lines = Vec::new();
        for t in &tasks {
            lines.push(format!("• {}", self.list_line(t, now).await));
        }
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{Lang, with};

    #[test]
    fn the_approved_lines() {
        // 2026-12-05 09:00 JST
        let run = 1_796_428_800_000u64;
        with(Lang::Ja, || {
            assert_eq!(heading("後日確認", run, None), "定期タスク「後日確認」 12月5日 09:00 JST");
            assert_eq!(failed_line("後日確認", run, "Claude がエラーで止まりました"), "定期タスク「後日確認」が 09:00 JST に失敗しました: Claude がエラーで止まりました");
            assert_eq!(offline_line("後日確認", run, "nucbox"), "定期タスク「後日確認」を 09:00 JST に動かせませんでした。マシン nucbox がつながっていません");
            assert_eq!(heading("x", run, Some(run + 72 * 60_000)), "定期タスク「x」 12月5日 09:00 JST(10:12 JST に遅れて動きました)");
            assert_eq!(skipped_line("x", run), "定期タスク「x」の 12月5日 09:00 JST の回は動かしませんでした。agentgw が12時間より長く止まっていました");
        });
        with(Lang::En, || assert_eq!(heading("check", run, None), "Scheduled task \"check\" Dec 5 09:00 JST"));
    }

    #[test]
    fn failure_reasons_are_fixed_lines() {
        with(Lang::Ja, || {
            assert_eq!(reason("refused", "the project folder /x/y is missing", "pve"), "フォルダ /x/y がマシン pve にありません");
            assert_eq!(reason("refused", crate::chat::SCHEDULED_NO_RECORD, "pve"), "スレッドの会話の記録が無く、続きから動かせませんでした");
            assert_eq!(reason("failed", "authentication_failed", "pve"), "Claude のサインインが切れています");
            assert_eq!(reason("failed", "server_error", "pve"), "Claude がエラーで止まりました");
            assert_eq!(unregistered("pve"), "マシン pve が agentgw に登録されていません");
        });
    }
}
