//! Scheduled tasks with a check program ([`crate::schedule_check`]): at each time the program runs
//! first, on the task's machine and in its folder, and the agent is started only for items it has not
//! been handed before. Nothing new: no run ID, no post, no line in the run log.
//!
//! - **The Owner allows each program once** ([`Fleet::on_check_click`]): a task added with a check
//!   does not run until the Owner presses "Allow" on the post that asks. The permission is for the
//!   machine, the folder and the command together; when the place it would run in changes, it stops
//!   and asks again. A change to the program's own contents is not asked about.
//! - **The items handed are kept here** (not by the program): only the gateway knows whether the
//!   agent was started and how its run ended, so an item an agent failed on is handed again
//!   (after 10 minutes, an hour, six hours, then it stops and says so).
//! - **Failures are said once**, then once a day while they go on, and once when it works again.
//!   A failing check is tried again a minute later before anything is said.
//! - Everything lives in its own file, [`FILE`] — tasks included — so an older agentgw, which does
//!   not know it, does not run these tasks at all (rather than start the agent at every time).

use super::look::{self, Notice, Seg, bold, text};
use super::{Fleet, Mode, Place, Run, RunState, ScheduleBook, Task, lang_of, now_ms, rlog};
use crate::i18n::Lang;
use crate::schedule_check::{self as sc, CheckSpec, Failure, Ledger, Outcome, RawRun};
use std::collections::BTreeMap;

/// The tasks with a check, their state, and the permissions given, in the state directory.
pub const FILE: &str = "schedule-checks.json";
/// A failed check is tried again this much later, before it is said.
const RETRY_MS: u64 = 60_000;
/// A failure that goes on is said again this often; a machine offline is said only after this long.
const REPEAT_MS: u64 = 24 * 3_600_000;
/// How long the gateway waits beyond the program's own time for its machine's answer.
const ANSWER_SLACK_MS: u64 = 30_000;
/// How many check programs run at once on one machine.
const PER_MACHINE: usize = 4;
/// The button actions on the post that asks the Owner (`perm:<action>:<task ID>`).
pub const ALLOW: &str = "check-allow";
pub const REFUSE: &str = "check-no";

/// The Owner allowed this command to run in this folder on this machine.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Approval {
    pub machine: String,
    pub folder: String,
    pub command: Vec<String>,
    #[serde(default)]
    pub by: String,
    #[serde(default)]
    pub at_ms: u64,
}

/// The post asking the Owner, while it waits.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AskPost {
    pub channel: String,
    pub ts: String,
    pub ja: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LastCheck {
    pub at_ms: u64,
    /// `nothing` / `found` / `failed`.
    pub result: String,
    #[serde(default)]
    pub count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Failing {
    pub since_ms: u64,
    pub count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notified_ms: Option<u64>,
    pub failure: Failure,
}

/// One task's check.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Entry {
    pub spec: CheckSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<Approval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<AskPost>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<LastCheck>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failing: Option<Failing>,
    /// A failed check is tried again at this time, before it is said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stderr_tail: String,
    #[serde(default)]
    pub items: Ledger,
}

/// What [`FILE`] holds.
#[derive(serde::Serialize, serde::Deserialize, Default)]
pub struct Saved {
    #[serde(default)]
    pub tasks: Vec<Task>,
    #[serde(default)]
    pub checks: BTreeMap<String, Entry>,
    #[serde(default)]
    pub approved: Vec<Approval>,
}

/// What the book keeps for checks besides [`Saved`] (memory only).
#[derive(Debug, Default)]
pub struct Live {
    /// Machines that said they run check programs.
    pub capable: std::collections::HashSet<String>,
    /// Tasks whose check runs now (one at a time per task).
    pub running: std::collections::HashSet<String>,
    /// One gate per machine, [`PER_MACHINE`] wide.
    pub gates: std::collections::HashMap<String, std::sync::Arc<tokio::sync::Semaphore>>,
    /// Notices to post (task ID, notice): made where no post can be awaited.
    pub notices: Vec<(String, Notice)>,
    /// Runs whose items stop at once when they fail (they stopped at a permission prompt).
    pub stop_now: std::collections::HashSet<String>,
    /// Why a run failed, in its language, for the notice when its items stop.
    pub reasons: std::collections::HashMap<String, String>,
}

/// A check that came due.
pub struct Job {
    pub task: Task,
    pub spec: CheckSpec,
    pub approval: Approval,
}

// ── The approved lines ──────────────────────────────────────────────────

fn foot(task_id: &str) -> String {
    crate::t!("Scheduled task · ID {}", "定期タスク・番号 {}", task_id)
}

/// "マシン dock の 3d-it フォルダ".
pub fn place_words(machine: &str, folder: &str) -> String {
    let short = folder.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or(folder).to_string();
    if short.is_empty() {
        crate::t!("the home folder on the machine {machine}", "マシン {machine} のホームフォルダ")
    } else {
        crate::t!("the {short} folder on the machine {machine}", "マシン {machine} の {short} フォルダ")
    }
}

/// The post asking the Owner to let a task's program run. `moved`: asked again because the place changed.
pub fn ask_notice(task_id: &str, name: &str, when: &str, machine: &str, folder: &str, command: &str, moved: bool) -> Notice {
    let mut lines = vec![vec![text("⏰ "), text(crate::t!("Start ", "")), bold(name), text(crate::t!("?", "を始めてよいですか?"))]];
    if moved {
        lines.push(vec![text(crate::t!("Paused: the place it runs in has changed.", "動く場所が変わったので、止めています。"))]);
    }
    lines.push(vec![text(crate::t!(
        "A program runs at the set times, and Claude starts only when there is something new.",
        "決まった時刻にプログラムを動かし、新しい物があった時だけ Claude を起こします。"
    ))]);
    lines.push(vec![text(crate::t!("When: {when}", "いつ: {when}"))]);
    lines.push(vec![text(crate::t!("Runs in: {}", "動く場所: {}", place_words(machine, folder)))]);
    lines.push(vec![text(crate::t!("Command: ", "コマンド: ")), Seg::Code(command.to_string())]);
    lines.push(vec![text(crate::t!(
        "Once allowed, it runs without asking again, even if the program's contents change.",
        "許可すると、次からは確認なしで動きます。プログラムの中身が変わっても、もう一度は聞きません。"
    ))]);
    Notice { lines, quote: None, markdown: None, foot: foot(task_id) }
}

/// The ask's blocks: the notice and its two buttons.
pub fn ask_blocks(n: &Notice, task_id: &str) -> serde_json::Value {
    let mut blocks = n.blocks().as_array().cloned().unwrap_or_default();
    let button = |words: String, action: &str, primary: bool| {
        let mut b = serde_json::json!({
            "type": "button",
            "text": {"type": "plain_text", "text": words, "emoji": true},
            "action_id": format!("perm:{action}:{task_id}"),
        });
        if primary {
            b["style"] = "primary".into();
        }
        b
    };
    let at = blocks.len().saturating_sub(1);
    blocks.insert(
        at,
        serde_json::json!({"type": "actions", "elements": [
            button(crate::t!("Allow", "許可する"), ALLOW, true),
            button(crate::t!("Don't add", "登録しない"), REFUSE, false),
        ]}),
    );
    serde_json::Value::Array(blocks)
}

/// The ask after the Owner answered: the buttons give way to what was decided.
pub fn answered_blocks(n: &Notice, line: &str) -> serde_json::Value {
    let mut blocks = n.blocks().as_array().cloned().unwrap_or_default();
    let at = blocks.len().saturating_sub(1);
    blocks.insert(at, serde_json::json!({"type": "rich_text", "elements": [{"type": "rich_text_section", "elements": [{"type": "text", "text": line, "style": {"bold": true}}]}]}));
    serde_json::Value::Array(blocks)
}

pub fn allowed_line(next: Option<&str>) -> String {
    match next {
        Some(n) => crate::t!("✅ Allowed. Next check: {n}", "✅ 許可しました。次の確認: {n}"),
        None => crate::t!("✅ Allowed.", "✅ 許可しました。"),
    }
}

pub fn refused_line() -> String {
    crate::t!("Not added.", "登録しませんでした")
}

/// The line added to a run's first post: "新しい物: 定例会議、週次 ほか1件".
pub fn new_items_line(titles: &[String], more: usize) -> String {
    if titles.is_empty() {
        return crate::t!("New: {more} items", "新しい物: {more}件");
    }
    let list = titles.join(&crate::t!(", ", "、"));
    match more {
        0 => crate::t!("New: {list}", "新しい物: {list}"),
        n => crate::t!("New: {list} and {n} more", "新しい物: {list} ほか{n}件"),
    }
}

/// Why a check failed, as one fixed line.
pub fn failure_words(f: &Failure) -> String {
    match f {
        Failure::Said { text } => text.clone(),
        Failure::Exit { code } => crate::t!("the program ended with an error (exit code {code})", "プログラムがエラーで終わりました(終了コード {code})"),
        Failure::Timeout { seconds } => crate::t!("the program did not finish within {seconds} seconds", "プログラムが{seconds}秒以内に終わりませんでした"),
        Failure::Form => crate::t!("the program's output was not in the expected form", "プログラムの出力が決まった形ではありませんでした"),
        Failure::Start => crate::t!("the program could not be started", "プログラムを起動できませんでした"),
        Failure::Offline { machine } => crate::t!("the machine {machine} is offline", "マシン {machine} がオフラインです"),
        Failure::TooOld { machine } => crate::t!("the agentgw on the machine {machine} is too old to run this program", "マシン {machine} の agentgw が古く、このプログラムを動かせません"),
        Failure::NoAnswer { machine } => crate::t!("the machine {machine} did not answer", "マシン {machine} から返事がありませんでした"),
        Failure::NoMachine => crate::t!("no machine is set for the channel the task runs in", "タスクを動かすチャンネルを受け持つマシンが決まっていません"),
        Failure::FolderMissing { folder, machine } => crate::t!("the folder {folder} is not on the machine {machine}", "フォルダ {folder} がマシン {machine} にありません"),
    }
}

/// A check that failed (`since`: it has not worked since then, for the daily reminder).
pub fn failed_notice(task_id: &str, name: &str, f: &Failure, since: Option<&str>) -> Notice {
    let first = match since {
        None => vec![text("⚠️ "), bold(name), text(crate::t!(": could not check for new items", ": 新しい物があるかを確認できませんでした"))],
        Some(at) => vec![text("⚠️ "), bold(name), text(crate::t!(": has not been able to check since {at}", ": {at} から確認できていません"))],
    };
    let mut reason = vec![text(crate::t!("Reason: ", "理由: "))];
    reason.extend(look::segs_of(&failure_words(f)));
    let lines = vec![first, reason, vec![text(crate::t!("It keeps checking, and will say when it works again.", "直るまで確認を続けます。直ったら知らせます。"))]];
    Notice { lines, quote: None, markdown: None, foot: foot(task_id) }
}

/// A check that works again.
pub fn recovered_notice(task_id: &str, name: &str, since: &str) -> Notice {
    let lines = vec![vec![
        text("✅ "),
        bold(name),
        text(crate::t!(": checking works again (it had stopped since {since})", ": また確認できるようになりました({since} から止まっていました)")),
    ]];
    Notice { lines, quote: None, markdown: None, foot: foot(task_id) }
}

/// Items an agent could not handle after the last retry.
pub fn stopped_notice(task_id: &str, name: &str, items: &[String], reason: &str) -> Notice {
    let list = items.join(&crate::t!(", ", "、"));
    let mut why = vec![text(crate::t!("Reason: ", "理由: "))];
    why.extend(look::segs_of(reason));
    let lines = vec![
        vec![text("⚠️ "), bold(name), text(crate::t!(": found new items, but Claude could not handle them after 3 retries", ": 新しい物を見つけましたが、Claude が3回やり直しても処理できませんでした"))],
        vec![text(crate::t!("Items: {list}", "対象: {list}"))],
        why,
        vec![text(crate::t!(
            "To try again, ask Claude to pause and resume this scheduled task.",
            "もう一度試すには、この定期タスクを止めて再開するよう Claude に頼んでください。"
        ))],
    ];
    Notice { lines, quote: None, markdown: None, foot: foot(task_id) }
}

/// The list's field "Last check".
pub fn last_check_words(last: Option<&LastCheck>) -> String {
    let Some(l) = last else { return crate::t!("not checked yet", "まだ確認していません") };
    let at = crate::schedule::jst_label(l.at_ms - l.at_ms % 60_000);
    match l.result.as_str() {
        "nothing" => crate::t!("{at} (nothing new)", "{at}(新しい物なし)"),
        "found" => crate::t!("{at} ({} new)", "{at}(新しい物 {}件)", l.count),
        _ => crate::t!("{at} (could not check)", "{at}(確認できませんでした)"),
    }
}

pub fn waiting_mark() -> String {
    crate::t!("⏸️ Waiting for the Owner's permission", "⏸️ Owner の許可を待っています")
}

pub fn failing_mark() -> String {
    crate::t!("⚠️ Cannot check", "⚠️ 確認できていません")
}

// ── The book ────────────────────────────────────────────────────────────

impl ScheduleBook {
    /// Hand on what a run's end does to its items; a notice is queued when some stop for good.
    pub(super) fn check_settled(&mut self, task_id: &str, run_id: &str, state: &str) {
        let now = now_ms();
        let stop_now = self.live.stop_now.remove(run_id);
        let reason = self.live.reasons.remove(run_id);
        let name = self.tasks.iter().find(|t| t.id == task_id).map(|t| t.name.clone()).unwrap_or_default();
        let Some(entry) = self.checks.get_mut(task_id) else { return };
        if !entry.items.has_run(run_id) {
            return;
        }
        match state {
            "done" | "ended" => entry.items.done(run_id),
            "failed" | "gave_up" | "skipped" | "replaced" => {
                let why = reason.unwrap_or_else(|| crate::t!("Claude stopped with an error", "Claude がエラーで止まりました"));
                let s = entry.items.failed(run_id, &why, now, stop_now);
                if !s.stopped.is_empty() {
                    let n = stopped_notice(task_id, &name, &s.stopped, &s.reason);
                    self.live.notices.push((task_id.to_string(), n));
                }
            }
            _ => {}
        }
    }
}

// ── The gateway ─────────────────────────────────────────────────────────

impl Fleet {
    /// Whether a task has a check.
    pub(super) fn is_check_task(&self, task_id: &str) -> bool {
        self.schedule_book().checks.contains_key(task_id)
    }

    /// A machine said it runs check programs.
    pub(crate) fn checks_capable(&self, machine: &str, yes: bool) {
        let mut book = self.schedule_book();
        if yes {
            book.live.capable.insert(machine.to_string());
        } else {
            book.live.capable.remove(machine);
        }
    }

    /// The run's items failing: stopped at once (`stop`) and/or with this reason in the notice.
    pub(super) fn check_run_failing(&self, run_id: &str, stop: bool, why: &str) {
        let mut book = self.schedule_book();
        if stop {
            book.live.stop_now.insert(run_id.to_string());
        }
        if !why.is_empty() {
            book.live.reasons.insert(run_id.to_string(), why.to_string());
        }
    }

    /// The machine and folder a task's check runs in now.
    async fn check_place(&self, task: &Task) -> Result<(String, String), Failure> {
        let machine = self.task_machine(task).await.ok_or(Failure::NoMachine)?;
        let folder = match &task.place {
            Place::Machine { folder, .. } => folder.clone(),
            Place::Channel { channel } => {
                let (path, home) = self.access().repo_path(channel, "");
                if home { String::new() } else { path }
            }
            Place::Thread { .. } => String::new(),
        };
        Ok((machine, folder))
    }

    /// `schedule_add`'s `check`, read and checked against the rest of the task. The error is for the agent.
    pub(super) async fn read_check(&self, args: &serde_json::Value, task: &Task) -> Result<Option<(CheckSpec, String, String)>, String> {
        if args["check"].is_null() {
            return Ok(None);
        }
        let spec = CheckSpec::read(&args["check"])?;
        if !task.when.at.is_empty() || task.when.every.is_empty() {
            return Err("a task with check repeats (when.every only, no when.at): a one-off run would have no later check if it failed".into());
        }
        if matches!(task.place, Place::Thread { .. }) {
            return Err("a task with check runs in a channel or in a machine's folder, not in an existing thread (each conversation may work in another folder); to post its results in a thread, use post_to".into());
        }
        if !args["late"].is_null() {
            return Err("late does not go with check: after agentgw was stopped, the check runs once when it starts again".into());
        }
        let (machine, folder) = self.check_place(task).await.map_err(|f| crate::i18n::with(Lang::En, || failure_words(&f)))?;
        Ok(Some((spec, machine, folder)))
    }

    /// A task with a check was added: allowed already (the same program in the same place was
    /// allowed before), or ask the Owner where it was added. What the agent is told.
    pub(super) async fn check_added(&self, task: &Task, spec: CheckSpec, machine: String, folder: String, from: (&str, &str)) -> String {
        let known = {
            let mut book = self.schedule_book();
            let known = book.approved.iter().find(|a| a.machine == machine && a.folder == folder && a.command == spec.command).cloned();
            book.checks.insert(
                task.id.clone(),
                Entry { spec: spec.clone(), approval: known.clone(), ask: None, last: None, failing: None, retry_at_ms: None, stderr_tail: String::new(), items: Ledger::default() },
            );
            self.save_schedules(&book);
            known
        };
        if known.is_some() {
            return "the Owner allowed this command in this place before, so it runs from its next time".into();
        }
        match self.ask_owner_for_check(task, &spec, &machine, &folder, from, false).await {
            Ok(()) => "it does not run until the Owner presses Allow on the post that asks (put in this thread); tell the person so".into(),
            Err(e) => format!("the post asking the Owner could not be put in this thread ({e}); it was put at home"),
        }
    }

    /// Post the ask with its buttons where the task was added (home for a run with no thread).
    async fn ask_owner_for_check(&self, task: &Task, spec: &CheckSpec, machine: &str, folder: &str, from: (&str, &str), moved: bool) -> Result<(), String> {
        let (mut channel, mut thread) = (from.0.to_string(), Some(from.1.to_string()).filter(|t| !t.is_empty()));
        if crate::chat::is_quiet(&channel) || channel.is_empty() {
            channel = self.home().unwrap_or_default();
            thread = None;
        }
        let lang = if channel.is_empty() { Lang::En } else { crate::bridge::thread_lang::of(&channel, thread.as_deref().unwrap_or_default(), None).await };
        let now = now_ms();
        let when = crate::i18n::with(lang, || task.when.timing().map(|t| t.describe(now)).unwrap_or_default());
        let n = crate::i18n::with(lang, || ask_notice(&task.id, &task.name, &when, machine, folder, &spec.shown(), moved));
        let blocks = crate::i18n::with(lang, || ask_blocks(&n, &task.id));
        let mut posted = self.api.post_blocks(&channel, &n.text(), blocks.clone(), thread.as_deref()).await;
        let mut err = None;
        if let Err(e) = &posted {
            err = Some(e.clone());
            if let Some(home) = self.home() {
                channel = home;
                posted = self.api.post_blocks(&channel, &n.text(), blocks, None).await;
            }
        }
        let ts = posted.map_err(|e| err.clone().unwrap_or(e))?;
        rlog("info", &format!("schedule check {}: asked the Owner in {channel} ({ts})", task.id));
        let mut book = self.schedule_book();
        if let Some(e) = book.checks.get_mut(&task.id) {
            e.ask = Some(AskPost { channel, ts, ja: lang == Lang::Ja });
        }
        self.save_schedules(&book);
        err.map_or(Ok(()), Err)
    }

    /// The Owner (or someone else) pressed a button on the ask.
    pub(crate) async fn on_check_click(&self, click: crate::chat::slack::PermClick) {
        let task_id = click.req_id.clone();
        let owner = self.owner().as_deref() == Some(click.by.as_str());
        rlog("info", &format!("schedule check {task_id}: button {} pressed by {}{}", click.action, click.by, if owner { "" } else { " — not the Owner, ignored" }));
        if !owner {
            return;
        }
        let Some(task) = self.task_by_id(&task_id) else { return };
        let (entry, now) = (self.schedule_book().checks.get(&task_id).cloned(), now_ms());
        let Some(entry) = entry else { return };
        let Some(ask) = entry.ask.clone() else { return };
        let lang = lang_of(ask.ja);
        let place = self.check_place(&task).await;
        let when = crate::i18n::with(lang, || task.when.timing().map(|t| t.describe(now)).unwrap_or_default());
        let (machine, folder) = place.clone().unwrap_or_default();
        let n = crate::i18n::with(lang, || ask_notice(&task.id, &task.name, &when, &machine, &folder, &entry.spec.shown(), false));
        let line = if click.action == ALLOW {
            let Ok((machine, folder)) = place else { return };
            let approval = Approval { machine, folder, command: entry.spec.command.clone(), by: click.by.clone(), at_ms: now };
            {
                let mut book = self.schedule_book();
                if !book.approved.iter().any(|a| a.machine == approval.machine && a.folder == approval.folder && a.command == approval.command) {
                    book.approved.push(approval.clone());
                }
                if let Some(e) = book.checks.get_mut(&task_id) {
                    e.approval = Some(approval);
                    e.ask = None;
                }
                if let Some(t) = book.tasks.iter_mut().find(|t| t.id == task_id) {
                    t.last_due_ms = Some(now);
                }
                self.save_schedules(&book);
            }
            self.log_run((&task.id, "", &task.name), "check_allowed", serde_json::json!({"by": click.by}));
            let next = task.when.timing().ok().and_then(|t| t.next_after(now));
            crate::i18n::with(lang, || allowed_line(next.map(crate::schedule::jst_label).as_deref()))
        } else if click.action == REFUSE {
            {
                let mut book = self.schedule_book();
                book.tasks.retain(|t| t.id != task_id);
                book.checks.remove(&task_id);
                self.save_schedules(&book);
            }
            self.log_run((&task.id, "", &task.name), "removed", serde_json::json!({"by": click.by, "detail": "the Owner did not allow its check program"}));
            crate::i18n::with(lang, refused_line)
        } else {
            return;
        };
        let blocks = answered_blocks(&n, &line);
        if let Err(e) = self.api.update_blocks(&ask.channel, &ask.ts, &format!("{}\n{line}", n.text()), blocks).await {
            rlog("error", &format!("schedule check {task_id}: could not update the ask: {e}"));
        }
    }

    /// The checks that came due (marked running), for [`Fleet::run_check`].
    pub(crate) fn checks_due(&self, now: u64) -> Vec<Job> {
        let mut book = self.schedule_book();
        let mut jobs = Vec::new();
        let mut changed = false;
        let ids: Vec<String> = book.checks.keys().cloned().collect();
        for id in ids {
            let Some(i) = book.tasks.iter().position(|t| t.id == id) else { continue };
            if !book.tasks[i].enabled {
                continue;
            }
            let mut due = false;
            if let Ok(timing) = book.tasks[i].when.timing() {
                let base = book.tasks[i].last_due_ms.unwrap_or(book.tasks[i].created_ms);
                if let Some((_, latest)) = timing.due(base, now) {
                    book.tasks[i].last_due_ms = Some(latest);
                    due = true;
                    changed = true;
                }
            }
            let entry = book.checks.get_mut(&id).expect("listed above");
            if entry.retry_at_ms.is_some_and(|r| r <= now) {
                entry.retry_at_ms = None;
                due = true;
                changed = true;
            }
            let Some(approval) = entry.approval.clone().filter(|_| due) else { continue };
            let spec = entry.spec.clone();
            // One check at a time for a task: a time that comes while it runs is let go
            if !book.live.running.insert(id.clone()) {
                rlog("info", &format!("schedule check {id}: the last check still runs; this time is let go"));
                continue;
            }
            jobs.push(Job { task: book.tasks[i].clone(), spec, approval });
        }
        if changed {
            self.save_schedules(&book);
        }
        jobs
    }

    /// Run one check that came due, and act on what it found.
    pub(crate) async fn run_check(&self, job: Job) {
        let id = job.task.id.clone();
        let started = now_ms();
        let got = self.check_once(&job).await;
        let took = now_ms().saturating_sub(started);
        match got {
            Ok(Some(outcome)) => self.checked(&job.task, outcome, took).await,
            Ok(None) => {}
            Err(f) => self.checked(&job.task, Outcome::Failed(f), took).await,
        }
        self.schedule_book().live.running.remove(&id);
    }

    /// Ask the task's machine to run the program. `Ok(None)`: not run (the place moved, asked again).
    async fn check_once(&self, job: &Job) -> Result<Option<Outcome>, Failure> {
        let task = &job.task;
        let (machine, folder) = self.check_place(task).await?;
        if machine != job.approval.machine || folder != job.approval.folder {
            rlog("info", &format!("schedule check {}: its place moved to {machine}:{folder}; asking the Owner again", task.id));
            {
                let mut book = self.schedule_book();
                if let Some(e) = book.checks.get_mut(&task.id) {
                    e.approval = None;
                }
                self.save_schedules(&book);
            }
            let from = match self.result_place(task).await {
                Some((c, t)) => (c, t.unwrap_or_default()),
                None => (String::new(), String::new()),
            };
            let from = if task.mode == Mode::None { (String::new(), String::new()) } else { from };
            if let Err(e) = self.ask_owner_for_check(task, &job.spec, &machine, &folder, (&from.0, &from.1), true).await {
                rlog("error", &format!("schedule check {}: could not ask again: {e}", task.id));
            }
            return Ok(None);
        }
        if machine != self.self_id {
            if !self.links.connected().contains(&machine) {
                return Err(Failure::Offline { machine });
            }
            if !self.schedule_book().live.capable.contains(&machine) {
                return Err(Failure::TooOld { machine });
            }
        }
        let gate = {
            let mut book = self.schedule_book();
            book.live.gates.entry(machine.clone()).or_insert_with(|| std::sync::Arc::new(tokio::sync::Semaphore::new(PER_MACHINE))).clone()
        };
        let _permit = gate.acquire_owned().await;
        let wait = std::time::Duration::from_millis(job.spec.timeout_seconds * 1000 + ANSWER_SLACK_MS);
        let (f, command, timeout_seconds) = (folder.clone(), job.spec.command.clone(), job.spec.timeout_seconds);
        let answer = self.read_on_within(&machine, wait, |req_id| super::super::link::LinkFrame::RunCheck { req_id, folder: f, command, timeout_seconds }).await;
        let Some(v) = answer else { return Err(Failure::NoAnswer { machine }) };
        let raw: RawRun = serde_json::from_value(v).map_err(|_| Failure::NoAnswer { machine: machine.clone() })?;
        if raw.start_error.as_deref() == Some(crate::bridge::check_run::FOLDER_MISSING) {
            return Err(Failure::FolderMissing { folder, machine });
        }
        if let Some(e) = &raw.start_error {
            rlog("info", &format!("schedule check {}: the program did not start: {}", task.id, crate::bridge::activity::redact(e)));
        }
        let tail = raw.stderr_tail.clone();
        {
            let mut book = self.schedule_book();
            if let Some(e) = book.checks.get_mut(&task.id) {
                e.stderr_tail = tail;
            }
        }
        Ok(Some(sc::outcome(&raw, job.spec.timeout_seconds)))
    }

    /// Act on a check's outcome: nothing new, new items (a run), or a failure.
    async fn checked(&self, task: &Task, outcome: Outcome, took_ms: u64) {
        let now = now_ms();
        let found = match outcome {
            Outcome::Found(f) => f,
            Outcome::Failed(f) => return self.check_failed(task, f, now, took_ms).await,
        };
        let picked = {
            let mut book = self.schedule_book();
            let Some(e) = book.checks.get_mut(&task.id) else { return };
            e.items.pick(&found, now)
        };
        let batch = match picked {
            Ok(b) => b,
            Err(f) => return self.check_failed(task, f, now, took_ms).await,
        };
        let recovered = {
            let mut book = self.schedule_book();
            let Some(e) = book.checks.get_mut(&task.id) else { return };
            e.retry_at_ms = None;
            let recovered = e.failing.take().filter(|f| f.notified_ms.is_some());
            e.last = Some(LastCheck { at_ms: now, result: if batch.items.is_empty() { "nothing" } else { "found" }.into(), count: batch.items.len() });
            self.save_schedules(&book);
            recovered
        };
        rlog(
            "info",
            &format!("schedule check {}: {} returned, {} new, in {took_ms} ms", task.id, found.len(), batch.items.len()),
        );
        if let Some(f) = recovered {
            let ja = self.task_ja(task);
            let since = crate::schedule::jst_label(f.since_ms - f.since_ms % 60_000);
            let n = crate::i18n::with(lang_of(ja), || recovered_notice(&task.id, &task.name, &since));
            self.log_run((&task.id, "", &task.name), "check_recovered", serde_json::json!({"since": crate::clock::iso8601_shown(f.since_ms)}));
            self.say_for(task, None, &n).await;
        }
        if batch.items.is_empty() {
            return;
        }
        // Something new: a run of its own, the way a scheduled run goes
        let (run_id, task_now) = {
            let mut book = self.schedule_book();
            let Some(t) = book.tasks.iter_mut().find(|t| t.id == task.id) else { return };
            let run_id = format!("{}-R{}", t.id, t.next_run);
            t.next_run += 1;
            let t = t.clone();
            if let Some(e) = book.checks.get_mut(&task.id) {
                e.items.handing(&batch, &run_id);
            }
            self.save_schedules(&book);
            (run_id, t)
        };
        let ids: Vec<&str> = batch.items.iter().map(|f| f.id.as_str()).collect();
        self.log_run(
            (&task.id, &run_id, &task.name),
            "due",
            serde_json::json!({"due": crate::clock::iso8601_shown(now), "due_ms": now, "count": 1, "found": batch.items.len(), "items": ids, "attempt": batch.tries + 1}),
        );
        let run = Run {
            run_id,
            task_id: task.id.clone(),
            name: task.name.clone(),
            due_ms: now,
            machine: String::new(),
            channel: String::new(),
            thread_ts: String::new(),
            msg_ts: String::new(),
            counted: false,
            state: RunState::Waiting,
            session_id: String::new(),
            since_ms: now,
            ja: self.task_ja(task),
            wait_until: 0,
        };
        self.try_start(&task_now, run, now).await;
    }

    /// A check failed: tried again in a minute, then said (once, and again each day it goes on).
    async fn check_failed(&self, task: &Task, f: Failure, now: u64, took_ms: u64) {
        rlog("info", &format!("schedule check {}: failed in {took_ms} ms: {f:?}", task.id));
        enum Say {
            Nothing,
            First,
            Again(u64),
        }
        let say = {
            let mut book = self.schedule_book();
            let Some(e) = book.checks.get_mut(&task.id) else { return };
            e.last = Some(LastCheck { at_ms: now, result: "failed".into(), count: 0 });
            let say = match &mut e.failing {
                // The first failure: once more in a minute before anything is said
                None => {
                    e.failing = Some(Failing { since_ms: now, count: 1, notified_ms: None, failure: f.clone() });
                    e.retry_at_ms = Some(now + RETRY_MS);
                    Say::Nothing
                }
                Some(fl) => {
                    fl.count += 1;
                    fl.failure = f.clone();
                    match fl.notified_ms {
                        None if f.is_offline() && now.saturating_sub(fl.since_ms) < REPEAT_MS => Say::Nothing,
                        None => {
                            fl.notified_ms = Some(now);
                            Say::First
                        }
                        Some(at) if now.saturating_sub(at) >= REPEAT_MS => {
                            fl.notified_ms = Some(now);
                            Say::Again(fl.since_ms)
                        }
                        Some(_) => Say::Nothing,
                    }
                }
            };
            self.save_schedules(&book);
            say
        };
        let lang = lang_of(self.task_ja(task));
        let n = match say {
            Say::Nothing => return,
            Say::First => {
                let detail = crate::i18n::with(Lang::En, || failure_words(&f));
                self.log_run((&task.id, "", &task.name), "check_failed", serde_json::json!({"detail": detail}));
                crate::i18n::with(lang, || failed_notice(&task.id, &task.name, &f, None))
            }
            Say::Again(since) => {
                let at = crate::schedule::jst_label(since - since % 60_000);
                crate::i18n::with(lang, || failed_notice(&task.id, &task.name, &f, Some(&at)))
            }
        };
        self.say_for(task, None, &n).await;
    }

    /// Post the notices queued where none could be awaited.
    pub(super) async fn flush_check_notices(&self) {
        let queued: Vec<(String, Notice)> = std::mem::take(&mut self.schedule_book().live.notices);
        for (task_id, n) in queued {
            match self.task_by_id(&task_id) {
                Some(task) => {
                    self.log_run((&task.id, "", &task.name), "check_stopped", serde_json::json!({"detail": n.text()}));
                    self.say_for(&task, None, &n).await;
                }
                None => self.home_notice(&n).await,
            }
        }
    }

    /// The text added to a run's instruction, and the line added to its first post, when the run
    /// carries items its check found.
    pub(super) fn check_extras(&self, task_id: &str, run_id: &str) -> Option<(String, String)> {
        let book = self.schedule_book();
        let e = book.checks.get(task_id)?;
        let items = e.items.of_run(run_id);
        if items.is_empty() {
            return None;
        }
        let batch = sc::Batch {
            items: items
                .iter()
                .map(|(id, i)| sc::Found {
                    id: id.clone(),
                    title: i.title.clone(),
                    line: if i.line.is_empty() { serde_json::json!({"id": id}).to_string() } else { i.line.clone() },
                })
                .collect(),
            tries: items.iter().map(|(_, i)| i.tries).max().unwrap_or(0),
            failed_run: items.iter().max_by_key(|(_, i)| i.tries).map(|(_, i)| i.failed_run.clone()).unwrap_or_default(),
        };
        let titled: Vec<(Option<String>, String)> = items.iter().map(|(id, i)| (i.title.clone(), id.clone())).collect();
        let (titles, more) = sc::titles(&titled, 2);
        Some((sc::found_block(&batch), new_items_line(&titles, more)))
    }

    /// The `check` part of `schedule_list` / `schedule_runs` for a task.
    pub(super) fn check_summary(&self, task_id: &str) -> Option<serde_json::Value> {
        let book = self.schedule_book();
        let e = book.checks.get(task_id)?;
        let (retry, stopped) = e.items.counts();
        let iso = |ms: u64| crate::clock::iso8601_shown(ms);
        Some(serde_json::json!({
            "command": e.spec.command,
            "timeout_seconds": e.spec.timeout_seconds,
            "allowed": e.approval.as_ref().map(|a| serde_json::json!({"machine": a.machine, "folder": a.folder, "at": iso(a.at_ms)})),
            "waiting_for_owner": e.approval.is_none(),
            "last_check": e.last.as_ref().map(|l| serde_json::json!({"at": iso(l.at_ms), "result": l.result, "new": l.count})),
            "failing": e.failing.as_ref().map(|f| serde_json::json!({
                "since": iso(f.since_ms),
                "times": f.count,
                "reason": crate::i18n::with(Lang::En, || failure_words(&f.failure)),
            })),
            "stderr_tail": e.stderr_tail,
            "items_waiting_for_a_retry": retry,
            "items_stopped": stopped,
        }))
    }

    /// What the list adds for a task with a check: its fields and the mark after its name.
    pub(super) fn check_list_parts(&self, task_id: &str) -> Option<(Vec<(String, Vec<Seg>)>, Option<String>)> {
        let book = self.schedule_book();
        let e = book.checks.get(task_id)?;
        let fields = vec![
            (crate::t!("Checks first with", "先に動かすプログラム"), vec![Seg::Code(e.spec.shown())]),
            (crate::t!("Last check", "最後の確認"), vec![text(last_check_words(e.last.as_ref()))]),
        ];
        let mark = if e.approval.is_none() {
            Some(waiting_mark())
        } else if e.failing.as_ref().is_some_and(|f| f.notified_ms.is_some()) {
            Some(failing_mark())
        } else {
            None
        };
        Some((fields, mark))
    }

    /// The task was turned on again: items it stopped on are handed again.
    pub(super) fn check_enabled(&self, task_id: &str) {
        let mut book = self.schedule_book();
        if let Some(e) = book.checks.get_mut(task_id) {
            e.items.restart_stopped();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::with;

    fn shown(n: Notice) -> String {
        format!("{}\n[{}]", n.text(), n.foot)
    }

    #[test]
    fn the_approved_lines() {
        with(Lang::Ja, || {
            assert_eq!(
                shown(ask_notice("S12", "録音の見回り", "10分ごと", "dock", "/home/u/dev/3d-it", "python3 tools/x.py", false)),
                "⏰ 録音の見回りを始めてよいですか?\n決まった時刻にプログラムを動かし、新しい物があった時だけ Claude を起こします。\nいつ: 10分ごと\n動く場所: マシン dock の 3d-it フォルダ\nコマンド: python3 tools/x.py\n許可すると、次からは確認なしで動きます。プログラムの中身が変わっても、もう一度は聞きません。\n[定期タスク・番号 S12]"
            );
            assert!(ask_notice("S12", "x", "w", "dock", "", "c", true).text().contains("\n動く場所が変わったので、止めています。\n"));
            assert!(ask_notice("S12", "x", "w", "dock", "", "c", false).text().contains("マシン dock のホームフォルダ"));
            assert_eq!(allowed_line(Some("12月21日 10:20 JST")), "✅ 許可しました。次の確認: 12月21日 10:20 JST");
            assert_eq!(new_items_line(&["定例会議".into(), "週次".into()], 1), "新しい物: 定例会議、週次 ほか1件");
            assert_eq!(new_items_line(&[], 3), "新しい物: 3件");
            assert_eq!(
                shown(failed_notice("S12", "録音の見回り", &Failure::Said { text: "Plaud のサインインが切れています".into() }, None)),
                "⚠️ 録音の見回り: 新しい物があるかを確認できませんでした\n理由: Plaud のサインインが切れています\n直るまで確認を続けます。直ったら知らせます。\n[定期タスク・番号 S12]"
            );
            assert!(failed_notice("S12", "x", &Failure::Exit { code: 1 }, Some("12月21日 10:20 JST")).text().starts_with("⚠️ x: 12月21日 10:20 JST から確認できていません\n理由: プログラムがエラーで終わりました(終了コード 1)"));
            assert_eq!(failure_words(&Failure::Timeout { seconds: 60 }), "プログラムが60秒以内に終わりませんでした");
            assert_eq!(recovered_notice("S12", "x", "12月21日 10:20 JST").text(), "✅ x: また確認できるようになりました(12月21日 10:20 JST から止まっていました)");
            assert!(stopped_notice("S12", "x", &["定例会議".into()], "r").text().contains("Claude が3回やり直しても処理できませんでした\n対象: 定例会議\n理由: r\n"));
            assert_eq!(last_check_words(Some(&LastCheck { at_ms: 1_796_428_800_000, result: "nothing".into(), count: 0 })), "12月5日 09:00 JST(新しい物なし)");
        });
        with(Lang::En, || {
            assert!(ask_notice("S12", "x", "every 10 minutes", "dock", "/d/3d-it", "c", false).text().starts_with("⏰ Start x?\nA program runs at the set times"));
            assert_eq!(new_items_line(&["a".into()], 2), "New: a and 2 more");
            assert_eq!(failure_words(&Failure::Offline { machine: "dock".into() }), "the machine dock is offline");
            assert_eq!(last_check_words(Some(&LastCheck { at_ms: 1_796_428_800_000, result: "found".into(), count: 2 })), "Dec 5 09:00 JST (2 new)");
        });
    }
}
