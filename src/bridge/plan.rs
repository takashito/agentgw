//! The asked agent's plan: its task list, read off the task-list tools it calls, so the thread that
//! asked hears at each step without the agent having to remember to write a report.
//!
//! Claude Code keeps the list with one of two sets of tools, depending on its version and mode:
//! `TaskCreate` (one item per call; the result says `Task #<id> created successfully`) with
//! `TaskUpdate` (`taskId`, and `status` = `pending` / `in_progress` / `completed` / `deleted`), or
//! `TodoWrite` (the whole list each call: `todos` = `[{content, status, activeForm}]`). The Bridge
//! sees both through the `PostToolUse` hook.
//!
//! **A report is owed when an item is finished or the plan changes** (an item added or taken away).
//! Starting the next item alone is not news. Changes come in runs (three `TaskCreate` calls for a
//! new plan; `completed` for one item and `in_progress` for the next), so the report is not sent at
//! once: it is taken ([`PlanBook::take_report`]) when the agent turns to other work (another tool)
//! or its turn ends, and carries the whole run.
//!
//! Pure state, like [`crate::bridge::mirror`], kept in memory. **After a restart** the plan is
//! learned again: `TodoWrite` carries the whole list, and for `TaskCreate` / `TaskUpdate` the items
//! are read back from the list Claude Code saves on disk ([`saved_for`]), so the next
//! report still counts every item rather than only those touched since the restart. Without that
//! file an update for an item never seen is taken as it comes.

use crate::chat::ThreadKey;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The list Claude Code saved for `session_id`, already holding this `TaskCreate` / `TaskUpdate`
/// call — or None. Tried in [`task_dirs`] order; a folder counts only when the item the call
/// touched is in it as the call left it (the short folder name may be shared by two sessions
/// started within the same minute).
pub fn saved_for(session_id: &str, transcript: Option<&str>, tool: &str, input: &Value, response: &Value) -> Option<Vec<Item>> {
    task_dirs(session_id, transcript).iter().filter_map(|d| read_saved(d)).find(|items| holds_call(items, tool, input, response))
}

/// Whether `items` shows the item this task-list call touched as the call left it.
fn holds_call(items: &[Item], tool: &str, input: &Value, response: &Value) -> bool {
    match tool {
        "TaskCreate" => {
            let subject = input["subject"].as_str().map(str::trim).unwrap_or_default();
            created_id(response).is_some_and(|id| items.iter().any(|i| i.id == id && i.subject == subject))
        }
        "TaskUpdate" => {
            let Some(id) = input["taskId"].as_str().map(str::to_string).or_else(|| input["taskId"].as_u64().map(|n| n.to_string())) else {
                return false;
            };
            let Some(it) = items.iter().find(|i| i.id == id) else { return false };
            Status::of(input["status"].as_str().unwrap_or_default()).is_none_or(|s| s == it.status)
        }
        _ => false,
    }
}

/// Where Claude Code may save `session_id`'s task list: one `<id>.json` per item in
/// `<config>/tasks/<session id>/` (seen on Linux) or `<config>/tasks/session-<first 8 of the
/// id>/` (seen on Windows), the config folder being the agent's own: the one its transcript
/// (`<config>/projects/…`) is in — an agent on another account has its own — else
/// `CLAUDE_CONFIG_DIR` or `~/.claude`. Empty in tests (never the real user's files) or for an id
/// that is not a plain name.
pub fn task_dirs(session_id: &str, transcript: Option<&str>) -> Vec<PathBuf> {
    let Some(tasks) = tasks_root(session_id, transcript) else { return Vec::new() };
    let short: String = session_id.chars().take(8).collect();
    vec![tasks.join(session_id), tasks.join(format!("session-{short}"))]
}

fn tasks_root(session_id: &str, transcript: Option<&str>) -> Option<PathBuf> {
    if cfg!(test) || session_id.is_empty() || !session_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return None;
    }
    if let Some(config) = transcript.and_then(config_of_transcript) {
        return Some(config.join("tasks"));
    }
    let config = match std::env::var("CLAUDE_CONFIG_DIR").ok().filter(|d| !d.is_empty()) {
        Some(d) => PathBuf::from(d),
        None => PathBuf::from(crate::state_dir::home_env()?).join(".claude"),
    };
    Some(config.join("tasks"))
}

/// The list Claude Code saved for `session_id` under the config folder `config` (the thread's
/// record keeps both), whatever call made it. None in tests or without one.
pub fn saved_in(config: Option<&str>, session_id: &str) -> Option<Vec<Item>> {
    let config = config.filter(|c| !c.is_empty())?;
    let fake = format!("{config}/projects/x.jsonl");
    task_dirs(session_id, Some(&fake)).iter().find_map(|d| read_saved(d))
}

/// The config folder a transcript `<config>/projects/<folder>/<id>.jsonl` is in.
fn config_of_transcript(path: &str) -> Option<PathBuf> {
    Path::new(path).ancestors().find(|a| a.file_name().is_some_and(|n| n == "projects")).and_then(Path::parent).map(Path::to_path_buf)
}

/// The task list saved in `dir` (`{"id", "subject", "status", …}` per file), in id order. None
/// when there is no such folder or no item could be read.
pub fn read_saved(dir: &Path) -> Option<Vec<Item>> {
    let mut items: Vec<Item> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| {
            let v: Value = serde_json::from_str(&std::fs::read_to_string(e.path()).ok()?).ok()?;
            let id = v["id"].as_str().map(str::to_string).or_else(|| v["id"].as_u64().map(|n| n.to_string()))?;
            let subject = v["subject"].as_str()?.trim().to_string();
            let status = Status::of(v["status"].as_str().unwrap_or("pending"))?;
            Some(Item { id, subject, status })
        })
        .collect();
    items.sort_by(|a, b| (a.id.parse::<u64>().unwrap_or(u64::MAX), &a.id).cmp(&(b.id.parse::<u64>().unwrap_or(u64::MAX), &b.id)));
    (!items.is_empty()).then_some(items)
}

/// Whether a tool is one of the task-list tools this reads.
pub fn is_task_tool(name: &str) -> bool {
    matches!(name, "TaskCreate" | "TaskUpdate" | "TodoWrite")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Status {
    Pending,
    InProgress,
    Completed,
}

impl Status {
    fn of(s: &str) -> Option<Status> {
        match s {
            "pending" => Some(Status::Pending),
            "in_progress" => Some(Status::InProgress),
            "completed" => Some(Status::Completed),
            _ => None,
        }
    }

    fn mark(self) -> &'static str {
        match self {
            Status::Completed => "✓",
            Status::InProgress => "▶",
            Status::Pending => "○",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Item {
    pub id: String,
    pub subject: String,
    pub status: Status,
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Plan {
    items: Vec<Item>,
    /// Items finished for an **earlier request** in the same thread: left out of the plan shown and
    /// reported, and of `done` / `total` (Claude Code keeps them in its list, and ✓ beside the
    /// current request's items read as work done for it).
    /// Matched by id and words (by words alone for `TodoWrite`, whose ids are positions).
    earlier: Vec<Item>,
    /// Items finished when the last request came that did not name a new issue: they become
    /// `earlier` once the agent adds an item to its list (a new piece of work, not an answer).
    maybe_earlier: Vec<Item>,
    /// The issue the last request in this thread led with.
    issue: Option<String>,
    /// The list was last written with `TodoWrite` (items are matched by their words).
    by_words: bool,
    /// Items finished since the last report, by subject.
    finished: Vec<String>,
    /// Items added or taken away since the last report.
    changed: bool,
}

/// A report to send: the plan as it stands and what is new in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    /// The whole plan, one item per line (see [`render`]).
    pub plan: String,
    pub done: usize,
    pub total: usize,
    /// Items finished since the last report.
    pub finished: Vec<String>,
    /// Items were added or taken away since the last report.
    pub changed: bool,
}

/// The file the plans are kept in across restarts, in the state directory.
pub const FILE: &str = "plans.json";

/// Each asked thread's plan. **Kept in [`FILE`] across restarts**: reading Claude Code's saved
/// list back is not enough, since Claude Code deletes it once every item is finished — the last
/// item finished right after a restart then made the whole plan `1/1 — ✓ 1. #4`.
#[derive(Debug, Default)]
pub struct PlanBook {
    plans: HashMap<ThreadKey, Plan>,
}

impl PlanBook {
    /// The plans saved in `dir`, or none.
    pub fn load(dir: &crate::state_dir::StateDir) -> PlanBook {
        let plans = std::fs::read_to_string(dir.join(FILE)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        PlanBook { plans }
    }

    /// The plans as they are saved.
    pub fn saved_form(&self) -> String {
        let kept: std::collections::BTreeMap<&ThreadKey, &Plan> = self.plans.iter().collect();
        serde_json::to_string(&kept).unwrap_or_default()
    }

    /// A task-list tool went through in `key`'s thread (`PostToolUse`). False when nothing in the
    /// plan changed (another tool, or a call that changed nothing).
    pub fn apply(&mut self, key: &ThreadKey, tool: &str, input: &Value, response: &Value) -> bool {
        self.apply_saved(key, tool, input, response, None)
    }

    /// [`apply`](Self::apply), with the list Claude Code saved on disk (already holding this call).
    /// When this thread's plan is not known — the Bridge restarted since it was made — the plan
    /// starts from the saved list, minus the item this call touches (so finishing it is still news),
    /// and keeps the saved order.
    pub fn apply_saved(&mut self, key: &ThreadKey, tool: &str, input: &Value, response: &Value, saved: Option<&[Item]>) -> bool {
        let plan = self.plans.entry(key.clone()).or_default();
        let saved = saved.filter(|_| matches!(tool, "TaskCreate" | "TaskUpdate"));
        if let Some(saved) = saved.filter(|_| plan.items.is_empty()) {
            let touched = match tool {
                "TaskCreate" => created_id(response),
                _ => input["taskId"].as_str().map(str::to_string).or_else(|| input["taskId"].as_u64().map(|n| n.to_string())),
            };
            plan.items = saved.iter().filter(|i| Some(&i.id) != touched.as_ref()).cloned().collect();
        }
        let before = plan.items.clone();
        let mut added = false;
        match tool {
            "TodoWrite" => {
                let Some(todos) = input["todos"].as_array() else { return false };
                plan.items = todos
                    .iter()
                    .enumerate()
                    .filter_map(|(i, t)| {
                        let subject = t["content"].as_str().or(t["subject"].as_str())?.trim().to_string();
                        let status = Status::of(t["status"].as_str().unwrap_or("pending")).unwrap_or(Status::Pending);
                        Some(Item { id: t["id"].as_str().map(str::to_string).unwrap_or_else(|| (i + 1).to_string()), subject, status })
                    })
                    .collect();
                // An item is the same item by its words: TodoWrite has no ids
                let old: Vec<&str> = before.iter().map(|i| i.subject.as_str()).collect();
                let new: Vec<&str> = plan.items.iter().map(|i| i.subject.as_str()).collect();
                added = new.iter().any(|s| !old.contains(s));
                if added || old.iter().any(|s| !new.contains(s)) {
                    plan.changed = true;
                }
                plan.by_words = true;
                for it in &plan.items {
                    let was_done = before.iter().any(|b| b.subject == it.subject && b.status == Status::Completed);
                    if it.status == Status::Completed && !was_done && old.contains(&it.subject.as_str()) {
                        plan.finished.push(it.subject.clone());
                    }
                }
            }
            "TaskCreate" => {
                let Some(subject) = input["subject"].as_str().map(str::trim).filter(|s| !s.is_empty()) else { return false };
                let id = created_id(response).unwrap_or_else(|| next_id(&plan.items));
                plan.items.retain(|i| i.id != id);
                plan.items.push(Item { id, subject: subject.to_string(), status: Status::Pending });
                plan.changed = true;
                plan.by_words = false;
                added = true;
            }
            "TaskUpdate" => {
                let Some(id) = input["taskId"].as_str().map(str::to_string).or_else(|| input["taskId"].as_u64().map(|n| n.to_string())) else {
                    return false;
                };
                let status = input["status"].as_str().unwrap_or_default();
                plan.by_words = false;
                if status == "deleted" {
                    let n = plan.items.len();
                    plan.items.retain(|i| i.id != id);
                    plan.changed |= plan.items.len() != n;
                } else {
                    let pos = match plan.items.iter().position(|i| i.id == id) {
                        Some(p) => p,
                        None => {
                            // An item from before a restart: taken as it comes, named from the saved list
                            let subject = input["subject"]
                                .as_str()
                                .map(str::to_string)
                                .or_else(|| saved.and_then(|s| s.iter().find(|i| i.id == id)).map(|i| i.subject.clone()))
                                .unwrap_or_else(|| format!("#{id}"));
                            plan.items.push(Item { id: id.clone(), subject, status: Status::Pending });
                            plan.items.len() - 1
                        }
                    };
                    let it = &mut plan.items[pos];
                    if let Some(s) = input["subject"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        it.subject = s.to_string();
                    }
                    if let Some(s) = Status::of(status) {
                        if s == Status::Completed && it.status != Status::Completed {
                            plan.finished.push(it.subject.clone());
                        }
                        it.status = s;
                    }
                }
            }
            _ => return false,
        }
        if let Some(saved) = saved {
            // **Claude Code clears its list once every item is finished.** A finished item it no
            // longer holds, while it holds work still to do, was cleared with an earlier request's
            // list. (Not while every item it holds is finished: it may be clearing that list now.)
            if saved.iter().any(|i| i.status != Status::Completed) {
                plan.items.retain(|i| i.status != Status::Completed || saved.iter().any(|s| s.id == i.id));
            }
            let at = |i: &Item| saved.iter().position(|s| s.id == i.id).unwrap_or(usize::MAX);
            plan.items.sort_by_key(at);
        }
        // A new item after a request that named no new issue: the request was new work, so what
        // was finished when it came belongs to the request before
        if added && !plan.maybe_earlier.is_empty() {
            let moved = std::mem::take(&mut plan.maybe_earlier);
            plan.earlier.extend(moved);
        }
        plan.items != before
    }

    /// A request came into `key`'s thread from another channel's agent (`issue` = the issue it
    /// leads with). Items already finished then belong to an earlier request: at once when it names
    /// another issue than the request before; when it names none, once the agent adds an item (an
    /// answer to a question adds none). A request on the same issue changes nothing.
    pub fn new_request(&mut self, key: &ThreadKey, issue: Option<&str>) {
        let plan = self.plans.entry(key.clone()).or_default();
        let finished: Vec<Item> = plan.items.iter().filter(|i| i.status == Status::Completed && !plan.is_earlier(i)).cloned().collect();
        match issue {
            Some(id) if plan.issue.as_deref() == Some(id) => {}
            Some(id) => {
                plan.earlier.extend(finished);
                plan.maybe_earlier.clear();
                plan.issue = Some(id.to_string());
            }
            None => plan.maybe_earlier = finished,
        }
    }

    /// The report owed for `key`'s thread, if an item finished or the plan changed since the last one.
    pub fn take_report(&mut self, key: &ThreadKey) -> Option<Report> {
        let plan = self.plans.get_mut(key)?;
        if plan.finished.is_empty() && !plan.changed {
            return None;
        }
        let finished = std::mem::take(&mut plan.finished);
        let changed = std::mem::replace(&mut plan.changed, false);
        if plan.items.is_empty() && finished.is_empty() {
            return None;
        }
        let current = plan.current();
        if current.is_empty() && finished.is_empty() {
            return None;
        }
        Some(Report {
            plan: render(&current),
            done: current.iter().filter(|i| i.status == Status::Completed).count(),
            total: current.len(),
            finished,
            changed,
        })
    }

    /// The plan as it stands, for the copy in the asking thread. None without one.
    pub fn shown(&self, key: &ThreadKey) -> Option<String> {
        self.plans.get(key).map(Plan::current).filter(|c| !c.is_empty()).map(|c| render(&c))
    }

    /// [`shown`](Self::shown), less the finished items Claude Code no longer holds in `saved` (its
    /// list now), by the same rule as a task-list call: for the copy drawn again after a restart.
    pub fn shown_with(&self, key: &ThreadKey, saved: Option<&[Item]>) -> Option<String> {
        let mut current = self.plans.get(key)?.current();
        if let Some(saved) = saved.filter(|s| s.iter().any(|i| i.status != Status::Completed)) {
            current.retain(|i| i.status != Status::Completed || saved.iter().any(|s| s.id == i.id));
        }
        (!current.is_empty()).then(|| render(&current))
    }

    pub fn forget(&mut self, key: &ThreadKey) {
        self.plans.remove(key);
    }
}

impl Plan {
    /// Whether `item` is one finished for an earlier request (and still finished).
    fn is_earlier(&self, item: &Item) -> bool {
        item.status == Status::Completed && self.earlier.iter().any(|e| e.subject == item.subject && (self.by_words || e.id == item.id))
    }

    /// The current request's items (see [`render`]): those finished for earlier requests left out.
    fn current(&self) -> Vec<Item> {
        self.items.iter().filter(|i| !self.is_earlier(i)).cloned().collect()
    }
}

/// One line per item: `✓ 1. Read the code` (finished), `▶` (under way), `○` (not started).
pub fn render(items: &[Item]) -> String {
    items
        .iter()
        .enumerate()
        .map(|(n, i)| format!("{} {}. {}", i.status.mark(), n + 1, i.subject))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The id `TaskCreate` gave the item: from its result (`Task #3 created successfully`, as text or
/// inside the structured result), or a `task.id` / `taskId` / `id` field.
fn created_id(response: &Value) -> Option<String> {
    let field = |v: &Value| v.as_str().map(str::to_string).or_else(|| v.as_u64().map(|n| n.to_string()));
    if let Some(id) = field(&response["task"]["id"]).or_else(|| field(&response["taskId"])).or_else(|| field(&response["id"])) {
        return Some(id);
    }
    fn find(v: &Value) -> Option<String> {
        match v {
            Value::String(s) => {
                let rest = &s[s.find("Task #")? + "Task #".len()..];
                let id: String = rest.chars().take_while(|c| !c.is_whitespace()).collect();
                (!id.is_empty() && rest[id.len()..].trim_start().starts_with("created")).then_some(id)
            }
            Value::Array(a) => a.iter().find_map(find),
            Value::Object(o) => o.values().find_map(find),
            _ => None,
        }
    }
    find(response)
}

/// Claude Code numbers items 1, 2, 3…: the next one after the highest seen.
fn next_id(items: &[Item]) -> String {
    (items.iter().filter_map(|i| i.id.parse::<u64>().ok()).max().unwrap_or(0) + 1).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn key() -> ThreadKey {
        ThreadKey::new("C2", "2.0")
    }

    fn create(b: &mut PlanBook, id: u64, subject: &str) {
        b.apply(&key(), "TaskCreate", &json!({"subject": subject, "description": "d"}), &json!({"task": {"id": id.to_string(), "subject": subject}}));
    }

    fn update(b: &mut PlanBook, id: &str, status: &str) -> bool {
        b.apply(&key(), "TaskUpdate", &json!({"taskId": id, "status": status}), &json!({}))
    }

    #[test]
    fn a_new_plan_is_one_report() {
        let mut b = PlanBook::default();
        for (n, s) in ["Read the code", "Write the test", "Deploy"].iter().enumerate() {
            create(&mut b, n as u64 + 1, s);
        }
        update(&mut b, "1", "in_progress");
        let r = b.take_report(&key()).expect("the plan is new");
        assert_eq!(r.plan, "▶ 1. Read the code\n○ 2. Write the test\n○ 3. Deploy");
        assert!(r.changed && r.finished.is_empty());
        assert_eq!((r.done, r.total), (0, 3));
        assert!(b.take_report(&key()).is_none(), "once");
    }

    #[test]
    fn finishing_an_item_is_a_report_and_starting_one_is_not() {
        let mut b = PlanBook::default();
        create(&mut b, 1, "A");
        create(&mut b, 2, "B");
        b.take_report(&key());
        assert!(update(&mut b, "1", "in_progress"));
        assert!(b.take_report(&key()).is_none(), "starting is not news");
        update(&mut b, "1", "completed");
        update(&mut b, "2", "in_progress");
        let r = b.take_report(&key()).unwrap();
        assert_eq!(r.finished, vec!["A".to_string()]);
        assert!(!r.changed);
        assert_eq!(r.plan, "✓ 1. A\n▶ 2. B");
        assert!(!update(&mut b, "1", "completed"), "already done: no change");
        assert!(b.take_report(&key()).is_none());
    }

    #[test]
    fn taking_an_item_away_changes_the_plan() {
        let mut b = PlanBook::default();
        create(&mut b, 1, "A");
        create(&mut b, 2, "B");
        b.take_report(&key());
        update(&mut b, "2", "deleted");
        let r = b.take_report(&key()).unwrap();
        assert!(r.changed);
        assert_eq!(r.plan, "○ 1. A");
    }

    #[test]
    fn the_id_comes_from_the_result_text_or_is_counted() {
        let mut b = PlanBook::default();
        b.apply(&key(), "TaskCreate", &json!({"subject": "A"}), &json!("Task #7 created successfully: A"));
        b.apply(&key(), "TaskCreate", &json!({"subject": "B"}), &json!({}));
        update(&mut b, "8", "completed");
        assert_eq!(b.shown(&key()).unwrap(), "○ 1. A\n✓ 2. B");
    }

    #[test]
    fn todo_write_replaces_the_list_and_finishing_is_read_off_the_change() {
        let mut b = PlanBook::default();
        let todos = |s: [&str; 3]| {
            json!({"todos": [
                {"content": "A", "status": s[0], "activeForm": "Doing A"},
                {"content": "B", "status": s[1], "activeForm": "Doing B"},
                {"content": "C", "status": s[2], "activeForm": "Doing C"},
            ]})
        };
        b.apply(&key(), "TodoWrite", &todos(["in_progress", "pending", "pending"]), &json!({}));
        let r = b.take_report(&key()).unwrap();
        assert!(r.changed && r.finished.is_empty());
        b.apply(&key(), "TodoWrite", &todos(["completed", "in_progress", "pending"]), &json!({}));
        let r = b.take_report(&key()).unwrap();
        assert_eq!(r.finished, vec!["A".to_string()]);
        assert!(!r.changed);
        assert_eq!((r.done, r.total), (1, 3));
        b.apply(&key(), "TodoWrite", &todos(["completed", "in_progress", "pending"]), &json!({}));
        assert!(b.take_report(&key()).is_none(), "the same list again");
    }

    #[test]
    fn an_update_for_an_item_never_seen_is_taken_as_it_comes() {
        let mut b = PlanBook::default();
        b.apply(&key(), "TaskUpdate", &json!({"taskId": "4", "status": "completed", "subject": "Ship"}), &json!({}));
        let r = b.take_report(&key()).unwrap();
        assert_eq!(r.finished, vec!["Ship".to_string()]);
        assert_eq!(r.plan, "✓ 1. Ship");
    }

    fn saved(list: &[(&str, &str, &str)]) -> Vec<Item> {
        list.iter().map(|(id, s, st)| Item { id: id.to_string(), subject: s.to_string(), status: Status::of(st).unwrap() }).collect()
    }

    /// After a restart the plan was only the items touched since ("1/1 done" for a plan of 4)
    #[test]
    fn after_a_restart_the_plan_is_read_back_from_the_saved_list() {
        let mut b = PlanBook::default();
        // The saved list already holds this call: 2 is now completed
        let list = saved(&[("1", "A", "completed"), ("2", "B", "completed"), ("3", "C", "pending"), ("4", "D", "pending")]);
        assert!(b.apply_saved(&key(), "TaskUpdate", &json!({"taskId": "2", "status": "completed"}), &json!({}), Some(&list)));
        let r = b.take_report(&key()).unwrap();
        assert_eq!(r.finished, vec!["B".to_string()], "finishing it is still news");
        assert!(!r.changed, "reading the list back is not a change of plan");
        assert_eq!((r.done, r.total), (2, 4));
        assert_eq!(r.plan, "✓ 1. A\n✓ 2. B\n○ 3. C\n○ 4. D");
        // Once known, memory leads as before
        update(&mut b, "3", "completed");
        let r = b.take_report(&key()).unwrap();
        assert_eq!((r.done, r.total), (3, 4));
    }

    #[test]
    fn after_a_restart_a_new_item_joins_the_saved_list() {
        let mut b = PlanBook::default();
        let list = saved(&[("1", "A", "completed"), ("2", "B", "in_progress"), ("3", "New", "pending")]);
        b.apply_saved(&key(), "TaskCreate", &json!({"subject": "New"}), &json!({"task": {"id": "3"}}), Some(&list));
        let r = b.take_report(&key()).unwrap();
        assert!(r.changed);
        assert_eq!(r.plan, "✓ 1. A\n▶ 2. B\n○ 3. New");
    }

    #[test]
    fn a_known_plan_is_not_replaced_by_the_saved_list() {
        let mut b = PlanBook::default();
        create(&mut b, 1, "A");
        b.take_report(&key());
        let list = saved(&[("1", "A", "completed"), ("9", "Stray", "pending")]);
        b.apply_saved(&key(), "TaskUpdate", &json!({"taskId": "1", "status": "completed"}), &json!({}), Some(&list));
        assert_eq!(b.shown(&key()).unwrap(), "✓ 1. A");
    }

    #[test]
    fn the_saved_list_is_read_in_id_order() {
        let dir = std::env::temp_dir().join(format!("agentgw-plan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (id, s, st) in [("10", "J", "pending"), ("2", "B", "completed"), ("1", "A", "in_progress")] {
            std::fs::write(dir.join(format!("{id}.json")), json!({"id": id, "subject": s, "status": st, "blocks": []}).to_string()).unwrap();
        }
        std::fs::write(dir.join(".lock"), "").unwrap();
        std::fs::write(dir.join("bad.json"), "{").unwrap();
        let items = read_saved(&dir).unwrap();
        assert_eq!(render(&items), "▶ 1. A\n✓ 2. B\n○ 3. J");
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(read_saved(&dir).is_none());
        assert!(task_dirs("abc", None).is_empty(), "never the real user's files in a test");
        assert_eq!(config_of_transcript("/h/.claude-x/projects/-mnt-dev/abc.jsonl"), Some(PathBuf::from("/h/.claude-x")));
        assert_eq!(config_of_transcript("/h/abc.jsonl"), None);
    }

    /// The thread of the bug: four items finished for one request, then a request on another issue
    fn after_one_request(b: &mut PlanBook) {
        b.new_request(&key(), Some("WORK-503"));
        for (id, s) in [(1, "Tool for uk"), (2, "Fetch UK"), (3, "Commit"), (4, "Write uk.md")] {
            create(b, id, s);
            update(b, &id.to_string(), "completed");
        }
        b.take_report(&key());
    }

    #[test]
    fn items_finished_for_an_earlier_request_are_left_out() {
        let mut b = PlanBook::default();
        after_one_request(&mut b);
        b.new_request(&key(), Some("WORK-505"));
        create(&mut b, 5, "Fix gen-app.py");
        create(&mut b, 6, "Rebuild");
        update(&mut b, "5", "completed");
        update(&mut b, "6", "in_progress");
        let r = b.take_report(&key()).unwrap();
        assert_eq!(r.plan, "✓ 1. Fix gen-app.py\n▶ 2. Rebuild");
        assert_eq!((r.done, r.total), (1, 2));
        assert_eq!(r.finished, vec!["Fix gen-app.py"]);
        assert_eq!(b.shown(&key()).unwrap(), r.plan);
    }

    #[test]
    fn a_request_on_the_same_issue_or_an_answer_keeps_the_ticks() {
        let mut b = PlanBook::default();
        after_one_request(&mut b);
        b.new_request(&key(), Some("WORK-503"));
        create(&mut b, 5, "One more");
        assert!(b.shown(&key()).unwrap().starts_with("✓ 1. Tool for uk"), "same issue: the same request");
        // A message naming no issue, after which the agent only goes on: an answer
        b.new_request(&key(), None);
        update(&mut b, "5", "completed");
        let r = b.take_report(&key()).unwrap();
        assert_eq!((r.done, r.total), (5, 5));
        assert!(r.plan.starts_with("✓ 1. Tool for uk"));
    }

    #[test]
    fn a_request_naming_no_issue_is_new_work_once_an_item_is_added() {
        let mut b = PlanBook::default();
        after_one_request(&mut b);
        b.new_request(&key(), None);
        create(&mut b, 5, "New work");
        let r = b.take_report(&key()).unwrap();
        assert_eq!(r.plan, "○ 1. New work");
        assert_eq!((r.done, r.total), (0, 1));
    }

    #[test]
    fn todo_write_lists_match_earlier_items_by_their_words() {
        let mut b = PlanBook::default();
        let todos = |l: &[(&str, &str)]| json!({"todos": l.iter().map(|(c, s)| json!({"content": c, "status": s, "activeForm": c})).collect::<Vec<_>>()});
        b.new_request(&key(), Some("OPS-1"));
        b.apply(&key(), "TodoWrite", &todos(&[("A", "completed"), ("B", "completed")]), &json!({}));
        b.new_request(&key(), Some("OPS-2"));
        b.apply(&key(), "TodoWrite", &todos(&[("C", "in_progress"), ("A", "completed"), ("B", "completed")]), &json!({}));
        let r = b.take_report(&key()).unwrap();
        assert_eq!(r.plan, "▶ 1. C");
        assert_eq!((r.done, r.total), (0, 1));
    }

    #[test]
    fn finished_items_claude_code_cleared_are_left_out() {
        // The plan as it stood before this build: an earlier request's four items, never marked
        let mut b = PlanBook::default();
        after_one_request(&mut b);
        create(&mut b, 5, "Fix gen-app.py");
        create(&mut b, 6, "Rebuild");
        update(&mut b, "5", "completed");
        b.take_report(&key());
        // Claude Code's own list holds only this request's items
        let list = saved(&[("5", "Fix gen-app.py", "completed"), ("6", "Rebuild", "in_progress")]);
        b.apply_saved(&key(), "TaskUpdate", &json!({"taskId": "6", "status": "in_progress"}), &json!({}), Some(&list));
        assert_eq!(b.shown(&key()).unwrap(), "✓ 1. Fix gen-app.py\n▶ 2. Rebuild");
        // Every item finished: the list may be cleared under the call, so nothing more is dropped
        let mut b = PlanBook::default();
        create(&mut b, 1, "A");
        create(&mut b, 2, "B");
        update(&mut b, "1", "completed");
        let list = saved(&[("2", "B", "completed")]);
        b.apply_saved(&key(), "TaskUpdate", &json!({"taskId": "2", "status": "completed"}), &json!({}), Some(&list));
        let shown = b.shown(&key()).unwrap();
        assert!(shown.contains(". A") && shown.contains(". B"), "{shown}");
    }

    #[test]
    fn the_plan_drawn_after_a_restart_leaves_out_what_claude_code_cleared() {
        let mut b = PlanBook::default();
        after_one_request(&mut b);
        create(&mut b, 5, "Fix gen-app.py");
        update(&mut b, "5", "completed");
        create(&mut b, 6, "Rebuild");
        let list = saved(&[("5", "Fix gen-app.py", "completed"), ("6", "Rebuild", "pending")]);
        let shown = b.shown_with(&key(), Some(&list)).unwrap();
        assert!(!shown.contains("Tool for uk") && shown.contains("Fix gen-app.py") && shown.contains("Rebuild"), "{shown}");
        assert!(b.shown_with(&key(), None).unwrap().contains("Tool for uk"), "no list: as kept");
        assert!(saved_in(Some("/nowhere"), "abc").is_none(), "never the real user's files in a test");
    }

    #[test]
    fn a_thread_with_one_request_shows_as_before() {
        let mut b = PlanBook::default();
        b.new_request(&key(), Some("OPS-1"));
        create(&mut b, 1, "A");
        create(&mut b, 2, "B");
        update(&mut b, "1", "completed");
        assert_eq!(b.shown(&key()).unwrap(), "✓ 1. A\n○ 2. B");
    }

    #[test]
    fn a_saved_list_counts_only_when_it_holds_the_call() {
        let list = saved(&[("1", "A", "completed"), ("2", "B", "pending")]);
        let upd = |id: &str, st: &str| json!({"taskId": id, "status": st});
        assert!(holds_call(&list, "TaskUpdate", &upd("1", "completed"), &json!({})));
        assert!(!holds_call(&list, "TaskUpdate", &upd("2", "completed"), &json!({})), "another session's list");
        assert!(!holds_call(&list, "TaskUpdate", &upd("3", "completed"), &json!({})));
        assert!(holds_call(&list, "TaskUpdate", &json!({"taskId": "2", "subject": "B"}), &json!({})));
        assert!(holds_call(&list, "TaskCreate", &json!({"subject": "B"}), &json!("Task #2 created successfully: B")));
        assert!(!holds_call(&list, "TaskCreate", &json!({"subject": "X"}), &json!("Task #2 created successfully: X")));
    }

    #[test]
    fn other_tools_change_nothing() {
        let mut b = PlanBook::default();
        assert!(!b.apply(&key(), "Bash", &json!({"command": "ls"}), &json!({})));
        assert!(b.take_report(&key()).is_none());
        assert!(b.shown(&key()).is_none());
        assert!(is_task_tool("TaskUpdate") && is_task_tool("TodoWrite") && !is_task_tool("TaskList"));
    }
}
