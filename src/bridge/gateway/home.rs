//! The bot's Home in Slack: every thread by what it waits for, and the finished ones by day.
//!
//! Slack gives an app one Home tab and no way to name more, so the screens are switched by the buttons on
//! top, in words; what acts on a screen is an icon. The first lists the threads in four groups — being
//! worked on, waiting for the Owner, to be checked by the Owner, finished — and by channel within each. The
//! second has a month's calendar, a button for each day with the number finished on it; a day pressed, or a
//! week picked from the menu over it, narrows the list under it. A thread another thread asked for is counted under the one that asked, and listed under it when
//! that one is picked from the menu over the lists.
//!
//! **A title links only to a message Slack still has** ([`Posts`]): the newest one on record may have been
//! deleted since, or be a notice that agentgw gave the agent and never posted.
//!
//! **That Slack takes a page does not say how it looks**: it shows a check box's words without their link,
//! only five buttons of a block (the rest behind "+ 2 more"), and no button smaller than 80 by 36 pixels.
//!
//! **Read afresh each time it is opened**: every machine is asked how its threads stand
//! ([`link::LinkFrame::ReadThreads`]); one that is away is shown as it last answered, and said to be
//! ([`FILE`]). A press redraws from what was just read. What the screen is showing (which screen, page,
//! day, opened threads) travels in the view's own `private_metadata`, so nothing is kept here for it.
//!
//! **Only the Owner sees it**: a Home is one person's, and anyone else in the workspace can open the
//! bot's. They get a line saying so, with no thread named.

use super::*;
use crate::bridge::state::{AskState, AskedFrom};
use crate::clock::WallClock;
use chrono::{Datelike, Days, Months, NaiveDate};
use serde_json::{Value, json};

/// What each machine last answered, for when it is away.
const FILE: &str = "home-threads.json";
/// Every button and menu here has an `action_id` starting with this.
pub const ACTION: &str = "home:";
/// How long a press may be answered from the last reading.
const FRESH_MS: u64 = 60_000;
/// How long a machine is waited for before it is shown as it last answered.
const WAIT: std::time::Duration = if cfg!(test) { std::time::Duration::from_millis(200) } else { std::time::Duration::from_secs(4) };
/// How often the machines are read with nobody looking, so one that goes away is not shown as of days ago.
const ROUND: std::time::Duration = std::time::Duration::from_secs(10 * 60);
/// Slack's limit on a Home's blocks.
const MAX_BLOCKS: usize = 100;
/// The lists of one page, in bytes. Slack takes a view of 250 KB.
const BYTES_MAX: usize = 150_000;
/// Threads of each group on the first page of the list (more of those waiting for the Owner), and on a
/// page of its own.
const FEW: usize = 12;
const FEW_OWNER: usize = 40;
const MANY: usize = 50;
/// Links looked up in Slack at a time.
const ASKS: usize = 20;
/// The same ahead of a press, with nobody waiting; and for how long back.
const READY_ASKS: usize = 4;
const READY_DAYS: u64 = 35;
/// Threads kept open at most: they are carried in the view's metadata (3,000 characters).
const OPEN_MAX: usize = 100;
/// The words of one line of a menu. Slack takes 75.
const LINE_MAX: usize = 70;
/// How far back "finished" goes on the first screen (the second has them all).
const RECENT_DAYS: u64 = 7;

/// How a thread stands on the machine that runs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Working,
    /// Stopped at a permission prompt.
    Permission,
    /// Stopped at a question or a dialog with buttons.
    Choice,
    /// Its last reply asks the person something in words.
    Question,
    /// Its last turn failed, or its agent went away in the middle of one.
    Failed,
    /// Ended with `exit`.
    Ended,
    /// Its work is over, and nobody marked it done.
    Idle,
    Done,
}

/// One thread, as its machine says.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Row {
    pub channel: String,
    pub ts: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_ts: Option<String>,
    pub state: State,
    /// The thread that asked for it, as its machine remembers (the gateway's own record comes first).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked_by: Option<(String, String)>,
    /// Since when (ms); for a finished thread, when it was finished.
    pub since: u64,
}

/// A machine's last answer.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct Answer {
    at: u64,
    rows: Vec<Row>,
}

#[derive(Default)]
pub struct HomeBook {
    /// Machine → its last answer. `None` until the file is read.
    answers: Option<BTreeMap<String, Answer>>,
    /// The machines that did not answer the last reading.
    silent: Vec<String>,
    read_at: u64,
    /// The page last pressed on, and what that press left it showing.
    left: Option<(String, Shown)>,
    /// Person → how many times their page was to be drawn. Only the latest is.
    turns: HashMap<String, u64>,
    /// Pages go to Slack one at a time, so that an older one does not land on a newer.
    gate: Arc<tokio::sync::Mutex<()>>,
    /// `https://<workspace>.slack.com`, once a link told it.
    site: Option<String>,
    /// Channel → its name, for the menu, which cannot show Slack's own link to a channel.
    names: HashMap<String, String>,
    posts: Posts,
}

/// (channel, ts) → whether Slack has a message there to link to. Asked of Slack when the page first
/// links to it, and again once a message there was deleted.
type Posts = HashMap<(String, String), bool>;

/// The message a thread's link opens: the newest that Slack has, `None` when it has none. The one to ask
/// Slack about when that is not known yet.
fn links_to(r: &Row, posts: &Posts) -> Result<Option<String>, (String, String)> {
    for at in r.last_ts.iter().chain([&r.ts]) {
        let post = (r.channel.clone(), at.clone());
        match posts.get(&post) {
            Some(true) => return Ok(Some(post.1)),
            Some(false) => {}
            None => return Err(post),
        }
    }
    Ok(None)
}

// ── the threads, by group and by who asked whom ─────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Group {
    Owner,
    Check,
    Working,
    Done,
}

impl Group {
    const ALL: [Group; 4] = [Group::Working, Group::Owner, Group::Check, Group::Done];

    fn dot(self) -> &'static str {
        match self {
            Group::Owner => "🔴",
            Group::Check => "🟡",
            Group::Working => "🔵",
            Group::Done => "✅",
        }
    }

    /// The same dot by its name in Slack.
    fn emoji(self) -> &'static str {
        match self {
            Group::Owner => "red_circle",
            Group::Check => "large_yellow_circle",
            Group::Working => "large_blue_circle",
            Group::Done => "white_check_mark",
        }
    }

    fn name(self) -> String {
        match self {
            Group::Owner => crate::t!("Waiting for you", "Owner の返事・許可待ち"),
            Group::Check => crate::t!("Ready for your check", "確認待ち"),
            Group::Working => crate::t!("Working", "作業中"),
            Group::Done => crate::t!("Done", "完了"),
        }
    }

    /// What the group's page is asked for with.
    fn code(self) -> &'static str {
        match self {
            Group::Owner => "o",
            Group::Check => "c",
            Group::Working => "w",
            Group::Done => "d",
        }
    }
}

/// Why a thread is in its group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Why {
    Permission,
    Choice,
    Question,
    Failed,
    Ended,
    Over,
    Working,
    /// Its own work is over; threads it asked are at work.
    Below,
    /// A thread it asked, or one below that, is stopped until a person answers.
    BelowAsks,
    Done,
    /// An asked thread that answered, not closed by the thread that asked yet.
    Answered,
    /// An asked thread that asked back.
    AskedBack,
}

impl Why {
    fn text(self) -> String {
        match self {
            Why::Permission => crate::t!("needs a permission", "許可待ち"),
            Why::Choice => crate::t!("needs a choice", "選択待ち"),
            Why::Question => crate::t!("waiting for your reply", "返事待ち"),
            Why::Failed => crate::t!("stopped by a failure", "失敗して停止"),
            Why::Ended => crate::t!("ended with exit", "途中で終了"),
            Why::Over => crate::t!("work finished", "作業は終了"),
            Why::Working => crate::t!("working", "作業中"),
            Why::BelowAsks => crate::t!("a thread it asked needs you", "依頼先が返事・許可待ち"),
            Why::Below => crate::t!("waiting for the threads it asked", "依頼先の返事待ち"),
            Why::Done => crate::t!("done", "完了"),
            Why::Answered => crate::t!("answered", "返事済み"),
            Why::AskedBack => crate::t!("asked the thread above", "依頼元に質問中"),
        }
    }
}

#[derive(Clone, Debug)]
struct Node {
    row: Row,
    group: Group,
    why: Why,
    /// Its machine did not answer: this is how it stood at this time.
    as_of: Option<u64>,
    kids: Vec<usize>,
}

#[derive(Debug, Default)]
struct Forest {
    nodes: Vec<Node>,
    /// The threads no other listed thread asked for, newest first.
    roots: Vec<usize>,
    /// Those of them that share their title, channel and day with another: only the time tells them apart.
    twins: std::collections::HashSet<usize>,
}

impl Forest {
    fn of(rows: Vec<(Row, Option<u64>)>, asks: &HashMap<String, (String, AskedFrom)>, now: u64) -> Forest {
        // A conversation that moved may still be on record where it was: the one that moved last is it
        let mut latest: BTreeMap<(String, String), (Row, Option<u64>)> = BTreeMap::new();
        for (row, as_of) in rows {
            let key = (row.channel.clone(), row.ts.clone());
            if latest.get(&key).is_none_or(|(r, _)| r.since < row.since) {
                latest.insert(key, (row, as_of));
            }
        }
        let index: HashMap<(String, String), usize> = latest.keys().cloned().enumerate().map(|(i, k)| (k, i)).collect();
        let ask_of = |row: &Row| asks.get(&row.ts).filter(|(ch, _)| *ch == row.channel).map(|(_, a)| a);
        let parents: Vec<Option<usize>> = latest
            .values()
            .map(|(row, _)| {
                let by = ask_of(row).map(|a| (a.channel.clone(), a.thread_ts.clone())).or_else(|| row.asked_by.clone())?;
                index.get(&by).copied()
            })
            .collect();
        let mut f = Forest::default();
        for (row, as_of) in latest.into_values() {
            let (group, why) = own_place(&row, ask_of(&row), now);
            f.nodes.push(Node { row, group, why, as_of, kids: Vec::new() });
        }
        for (i, parent) in parents.iter().enumerate() {
            // Records that loop back on themselves would hide every thread in the loop
            let mut up = *parent;
            let mut steps = 0;
            while let Some(p) = up.filter(|p| *p != i && steps <= parents.len()) {
                up = parents[p];
                steps += 1;
            }
            match parent {
                Some(p) if up.is_none() => f.nodes[*p].kids.push(i),
                _ => f.roots.push(i),
            }
        }
        // A thread whose own work is over is still under way while one it asked is
        let own: Vec<(Group, Why, u64)> = f.nodes.iter().map(|n| (n.group, n.why, n.row.since)).collect();
        for i in 0..f.nodes.len() {
            let below: Vec<(Group, Why, u64)> = f.below(i).into_iter().map(|(_, k)| own[k]).collect();
            // Nor may a question further down be missed because the thread on top is busy or over. A
            // failure below is left to the thread that asked, which is told of it
            let asks = below.iter().filter(|(g, w, _)| *g == Group::Owner && *w != Why::Failed).map(|(_, _, t)| *t).min();
            let n = &mut f.nodes[i];
            if let Some(t) = asks.filter(|_| matches!(n.group, Group::Check | Group::Working)) {
                (n.group, n.why, n.row.since) = (Group::Owner, Why::BelowAsks, t);
            } else if n.why == Why::Over && below.iter().any(|(g, _, _)| *g == Group::Working) {
                (n.group, n.why) = (Group::Working, Why::Below);
            }
        }
        let since: Vec<u64> = f.nodes.iter().map(|n| n.row.since).collect();
        f.roots.sort_by_key(|i| std::cmp::Reverse(since[*i]));
        let mut alike: HashMap<_, Vec<usize>> = HashMap::new();
        for i in &f.roots {
            let n = &f.nodes[*i];
            alike.entry((n.group.code(), &n.row.channel, plain_title(&n.row.title), day_of(n.row.since))).or_default().push(*i);
        }
        f.twins = alike.into_values().filter(|v| v.len() > 1).flatten().collect();
        f
    }

    /// Every thread under `i`, in tree order, with its depth (0 = asked by `i` itself).
    fn below(&self, i: usize) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        let mut todo: Vec<(usize, usize)> = self.nodes[i].kids.iter().rev().map(|k| (0, *k)).collect();
        while let Some((depth, k)) = todo.pop() {
            out.push((depth, k));
            todo.extend(self.nodes[k].kids.iter().rev().map(|n| (depth + 1, *n)));
        }
        out
    }

    fn roots_in(&self, g: Group, now: u64) -> Vec<usize> {
        let recent = now.saturating_sub(RECENT_DAYS * 86_400_000);
        self.roots
            .iter()
            .copied()
            .filter(|i| self.nodes[*i].group == g && (g != Group::Done || self.nodes[*i].row.since >= recent))
            .collect()
    }

    /// The finished threads with the day (in the shown zone) each was finished, newest first.
    fn finished(&self) -> Vec<(NaiveDate, usize)> {
        self.roots
            .iter()
            .copied()
            .filter(|i| self.nodes[*i].group == Group::Done)
            .map(|i| (day_of(self.nodes[i].row.since), i))
            .collect()
    }
}

/// Where a thread goes by its own state, and by the request it was opened for.
fn own_place(row: &Row, ask: Option<&AskedFrom>, now: u64) -> (Group, Why) {
    let closed = ask.is_some_and(|a| a.state == AskState::Ended || a.origin_closed);
    match row.state {
        State::Done => (Group::Done, Why::Done),
        State::Working => (Group::Working, Why::Working),
        // The thread that asked closed it: whatever it was left at, nobody is waited for
        _ if closed => (Group::Done, Why::Done),
        State::Permission => (Group::Owner, Why::Permission),
        State::Choice => (Group::Owner, Why::Choice),
        // Asked of the thread on top, which takes it to the Owner if it must
        State::Question if ask.is_some() => (Group::Check, Why::AskedBack),
        State::Question => (Group::Owner, Why::Question),
        State::Failed => (Group::Owner, Why::Failed),
        State::Ended => (Group::Check, Why::Ended),
        State::Idle => match ask {
            None => (Group::Check, Why::Over),
            Some(a) if a.outstanding => {
                // Between two steps of its work, or stopped without the answer it owes
                let still = now.saturating_sub(row.since) >= board::OWING_GRACE_MS;
                if still { (Group::Check, Why::Over) } else { (Group::Working, Why::Working) }
            }
            Some(a) if a.last_kind.as_deref() == Some("question") => (Group::Check, Why::AskedBack),
            Some(_) => (Group::Check, Why::Answered),
        },
    }
}

fn day_of(ms: u64) -> NaiveDate {
    WallClock::here(ms).date()
}

// ── what the screen is showing ──────────────────────────────────────────────

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Shown {
    /// The finished threads by day, not the threads by state.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    done: bool,
    /// One group's own page ([`Group::code`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    group: Option<String>,
    /// The first thread shown, counted from 0.
    #[serde(skip_serializing_if = "is_first")]
    from: usize,
    /// The calendar's month, by its first day. `None` = this month.
    #[serde(skip_serializing_if = "Option::is_none")]
    month: Option<NaiveDate>,
    /// A Saturday stands for its weekend.
    #[serde(skip_serializing_if = "Option::is_none")]
    day: Option<NaiveDate>,
    /// By its Monday.
    #[serde(skip_serializing_if = "Option::is_none")]
    week: Option<NaiveDate>,
    /// Every thread shows those below it, but for the ones in `kids`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    every: bool,
    /// The threads (by `ts`) showing those below them; with `every`, the ones that do not.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    kids: Vec<String>,
}

fn is_first(n: &usize) -> bool {
    *n == 0
}

fn first_of(d: NaiveDate) -> NaiveDate {
    d.with_day(1).unwrap_or(d)
}

fn monday_of(d: NaiveDate) -> NaiveDate {
    d - Days::new(u64::from(d.weekday().num_days_from_monday()))
}

/// The days one button of the calendar stands for, first and last: Saturday and Sunday share one.
fn days_of(d: NaiveDate) -> (NaiveDate, NaiveDate) {
    match d.weekday().num_days_from_monday() {
        5 => (d, d + Days::new(1)),
        6 => (d - Days::new(1), d),
        _ => (d, d),
    }
}

impl Shown {
    fn of(metadata: &str) -> Shown {
        serde_json::from_str(metadata).unwrap_or_default()
    }

    /// What it shows after a press of `action` (without [`ACTION`]) with `value`.
    fn press(mut self, action: &str, value: &str) -> Shown {
        let date = value.parse::<NaiveDate>().ok();
        let screen = |s: Shown| Shown { every: s.every, kids: s.kids, ..Default::default() };
        match action {
            "done" => Shown { done: true, ..screen(self) },
            // `board` is on pages drawn before that screen was taken away
            "list" | "board" => screen(self),
            "group" => Shown { group: Some(value.to_string()), ..screen(self) },
            "from" => Shown { from: value.parse().unwrap_or(0), ..self },
            // A button on pages drawn before the menu held the months
            "month" => Shown { month: date.map(first_of), day: None, week: None, from: 0, ..self },
            // `d2026-12-21`, the week `w2026-12-20`, another month `m2026-11-01`, or the whole month
            "pick" => {
                let date = |c: char| value.strip_prefix(c).and_then(|d| d.parse::<NaiveDate>().ok());
                if let Some(m) = date('m') {
                    return self.press("month", &m.to_string());
                }
                Shown { day: date('d').map(|d| days_of(d).0), week: date('w').map(monday_of), from: 0, ..self }
            }
            "kids" if value == "all" || value == "none" => Shown { every: value == "all", kids: Vec::new(), ..self },
            "kids" => {
                match self.kids.iter().position(|k| k == value) {
                    Some(i) => drop(self.kids.remove(i)),
                    None => self.kids.push(value.to_string()),
                }
                let over = self.kids.len().saturating_sub(OPEN_MAX);
                self.kids.drain(..over);
                self
            }
            _ => self,
        }
    }

    /// Whether every finished thread listed is of one day, so that the time alone says when.
    fn is_one_day(&self) -> bool {
        self.done && self.day.is_some_and(|d| days_of(d).0 == days_of(d).1)
    }

    /// Whether the thread shows those below it.
    fn opens(&self, r: &Row) -> bool {
        self.every != self.kids.contains(&r.ts)
    }
}

// ── drawing ─────────────────────────────────────────────────────────────────

/// What drawing needs besides what is shown.
struct Scene<'a> {
    forest: &'a Forest,
    site: &'a str,
    now: u64,
    read_at: u64,
    /// Machines that did not answer, and when they last did (0 = never).
    silent: &'a [(String, u64)],
    names: &'a HashMap<String, String>,
    posts: &'a Posts,
    /// The messages this drawing linked to without knowing whether Slack has them.
    unsure: std::cell::RefCell<std::collections::HashSet<(String, String)>>,
}

fn button(text: String, action: &str, value: impl Into<String>, chosen: bool) -> Value {
    let mut b = json!({
        "type": "button",
        "text": {"type": "plain_text", "text": text, "emoji": true},
        "action_id": format!("{ACTION}{action}"),
    });
    // Slack refuses the whole page over an empty value
    let value = value.into();
    if !value.is_empty() {
        b["value"] = value.into();
    }
    if chosen {
        b["style"] = "primary".into();
    }
    b
}

/// A button that is only a sign, with what it does said to a screen reader.
fn icon(sign: &str, says: String, action: &str, value: String) -> Value {
    let mut b = button(sign.into(), action, value, false);
    b["accessibility_label"] = says.into();
    b
}

/// A menu that acts when a line of it is chosen. `lines` is its `options` or its `option_groups`.
fn menu(says: String, action: &str, lines: (&str, Vec<Value>)) -> Value {
    let mut m = json!({
        "type": "static_select",
        "action_id": format!("{ACTION}{action}"),
        "placeholder": {"type": "plain_text", "text": says},
        "show_search_input": true,
    });
    m[lines.0] = lines.1.into();
    m
}

fn option(text: String, value: String) -> Value {
    json!({"text": {"type": "plain_text", "text": text, "emoji": true}, "value": value})
}

fn actions(elements: Vec<Value>) -> Value {
    json!({"type": "actions", "elements": elements})
}

fn header(text: String) -> Value {
    json!({"type": "header", "text": {"type": "plain_text", "text": text, "emoji": true}})
}

fn section(text: String) -> Value {
    json!({"type": "section", "text": {"type": "mrkdwn", "text": text}})
}

fn words(text: String) -> Value {
    json!({"type": "text", "text": text})
}

fn context(text: String) -> Value {
    json!({"type": "context", "elements": [{"type": "mrkdwn", "text": text}]})
}

/// A thread's name as plain words: Slack's markup for people and links is not shown raw.
fn plain_title(raw: &str) -> String {
    let mut out = String::new();
    let mut rest = raw;
    while let Some(i) = rest.find('<') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        // Cut in the middle of a link: the rest is not words
        let Some(end) = after.find('>') else {
            rest = if after.starts_with(['@', '#', '!']) || after.starts_with("http") { "" } else { after };
            break;
        };
        match after[..end].split_once('|') {
            Some((_, label)) => out.push_str(label),
            None if after.starts_with(['@', '#', '!']) || after.starts_with("http") => {}
            None => out.push_str(&after[..end]),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    let out = out.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&");
    // An address says nothing in a list, and may stand right after a word: `ABC-1(https://…)`
    let mut words = String::new();
    let mut rest = out.as_str();
    while let Some(i) = rest.find("http://").or_else(|| rest.find("https://")) {
        words.push_str(&rest[..i]);
        rest = &rest[i..];
        rest = &rest[rest.find(|c: char| c.is_whitespace() || ")）>、。」".contains(c)).unwrap_or(rest.len())..];
    }
    words.push_str(rest);
    let out = words.replace("()", "").replace("（）", "").split_whitespace().collect::<Vec<_>>().join(" ");
    let out = out.trim_matches(['*', '_', '`', '#', ' ']).to_string();
    match out.is_empty() {
        true => crate::t!("(no title)", "(題名なし)"),
        false => crate::text::truncate_chars(&out, 60),
    }
}

/// Text going into mrkdwn as it is.
fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn group_title(g: Group, n: usize) -> String {
    match g {
        Group::Done => crate::t!("{} {} in the last {RECENT_DAYS} days: {n}", "{} {}(最近{RECENT_DAYS}日) {n}件", g.dot(), g.name()),
        _ => crate::t!("{} {}: {n}", "{} {} {n}件", g.dot(), g.name()),
    }
}

fn date_words(d: NaiveDate, with_weekday: bool) -> String {
    let w = d.weekday().num_days_from_sunday() as usize;
    let en = d.format("%b %-d").to_string();
    let ja = format!("{}月{}日", d.month(), d.day());
    if !with_weekday {
        return crate::t!("{en}", "{ja}");
    }
    let (we, wj) = (["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"][w], ["日", "月", "火", "水", "木", "金", "土"][w]);
    crate::t!("{we}, {en}", "{ja}({wj})")
}

/// `09:20`, with the date when it is not today.
fn time_words(ms: u64, now: u64) -> String {
    let t = WallClock::here(ms).hhmm();
    let (day, today) = (day_of(ms), day_of(now));
    if day == today {
        return t;
    }
    // In one piece: a list's lines are short, and a date cut in two is hard to read
    let year = if day.year() == today.year() { String::new() } else { crate::t!(", {}", "{}/", day.year()) };
    let (en, m, d) = (day.format("%b %-d"), day.month(), day.day());
    crate::t!("{en}{year} {t}", "{year}{m}/{d} {t}").replace(' ', "\u{a0}")
}

/// The same as short as it goes: the time for today, the date for another day.
fn short_time(ms: u64, now: u64) -> String {
    let (day, today) = (day_of(ms), day_of(now));
    if day == today {
        return WallClock::here(ms).hhmm();
    }
    let year = if day.year() == today.year() { String::new() } else { crate::t!(", {}", "{}/", day.year()) };
    let (en, m, d) = (day.format("%b %-d"), day.month(), day.day());
    crate::t!("{en}{year}", "{year}{m}/{d}").replace(' ', "\u{a0}")
}

impl Scene<'_> {
    fn node(&self, i: usize) -> &Node {
        &self.forest.nodes[i]
    }

    /// The thread's link: its newest message from a person, so a long thread opens where the talk is, or
    /// its first one. `None` when Slack has neither.
    fn link(&self, r: &Row) -> Option<String> {
        let at = links_to(r, self.posts).unwrap_or_else(|post| {
            self.unsure.borrow_mut().insert(post.clone());
            Some(post.1)
        })?;
        Some(format!("{}/archives/{}/p{}?thread_ts={}&cid={}", self.site, r.channel, at.replace('.', ""), r.ts, r.channel))
    }

    fn with_age(&self, n: &Node, mut s: String) -> String {
        if let Some(at) = n.as_of.filter(|_| n.why != Why::Done) {
            let at = time_words(at, self.now);
            s.push_str(&crate::t!(" · machine offline (as of {at})", "・マシンがオフライン({at} の記録)"));
        }
        s
    }

    /// Those of `all` that are shown, channel by channel (the channel with the newest first), and what
    /// each channel's heading says: how many it has, and how many of them are here when not all are.
    fn by_channel(&self, shown: &[usize], all: &[usize]) -> Vec<(&str, String, Vec<usize>)> {
        let channel = |i: &usize| self.node(*i).row.channel.as_str();
        let mut out: Vec<(&str, String, Vec<usize>)> = Vec::new();
        for i in shown {
            match out.iter_mut().find(|(c, ..)| *c == channel(i)) {
                Some((.., v)) => v.push(*i),
                None => out.push((channel(i), String::new(), vec![*i])),
            }
        }
        for (c, says, here) in &mut out {
            let (n, all) = (here.len(), all.iter().filter(|i| channel(i) == *c).count());
            *says = if n == all { crate::t!("  {n}", "  {n}件") } else { crate::t!("  {n} of {all}", "  {all}件中{n}件") };
        }
        out
    }

    fn channel_name(&self, channel: &str) -> Value {
        match crate::chat::slack::SlackId::is_dm(channel) {
            true => words(crate::t!("Direct message", "DM")),
            false => json!({"type": "channel", "channel_id": channel}),
        }
    }

    fn title_link(&self, n: &Node) -> Value {
        let title = plain_title(&n.row.title);
        match self.link(&n.row) {
            Some(url) => json!({"type": "link", "url": url, "text": title}),
            None => words(title),
        }
    }

    fn place(&self, r: &Row) -> String {
        if crate::chat::slack::SlackId::is_dm(&r.channel) { crate::t!("Direct message", "DM") } else { format!("<#{}>", r.channel) }
    }

    /// When, in few letters, and why when the heading over it does not say. `clock`: the day is known.
    fn brief(&self, i: usize, clock: bool) -> (String, Option<String>) {
        let n = self.node(i);
        let time = match clock {
            true => WallClock::here(n.row.since).hhmm(),
            false if self.forest.twins.contains(&i) => time_words(n.row.since, self.now),
            false => short_time(n.row.since, self.now),
        };
        let usual = matches!(n.why, Why::Question | Why::Over | Why::Working | Why::Done);
        let more = (!usual).then(|| n.why.text()).unwrap_or_default();
        let more = self.with_age(n, more).trim_start_matches([' ', '·', '・']).to_string();
        (time, (!more.is_empty()).then_some(more))
    }

    /// Threads as a list: the title, which opens the thread, and its [`Scene::tail`]. Those below
    /// a thread that `opens` are under it, one step in for each step down.
    fn bullets(&self, threads: &[usize], clock: bool, opens: impl Fn(&Row) -> bool) -> Vec<Value> {
        let mut out: Vec<(usize, Vec<Value>)> = Vec::new();
        let mut add = |indent: usize, item: Value| match out.last_mut() {
            Some((i, items)) if *i == indent => items.push(item),
            _ => out.push((indent, vec![item])),
        };
        for i in threads {
            add(0, json!({"type": "rich_text_section", "elements": [self.title_link(self.node(*i)), words(self.tail(*i, clock))]}));
            for (depth, k) in self.forest.below(*i).into_iter().filter(|_| opens(&self.node(*i).row)) {
                let n = self.node(k);
                let (time, why) = self.brief(k, false);
                let why = why.map(|w| crate::t!(" · {w}", "・{w}")).unwrap_or_default();
                add((depth + 1).min(6), json!({"type": "rich_text_section", "elements": [
                    {"type": "emoji", "name": n.group.emoji()}, words(" ".into()), self.title_link(n), words("  ".into()),
                    self.channel_name(&n.row.channel), words(format!("\u{2002}{time}{why}")),
                ]}));
            }
        }
        out.into_iter().map(|(indent, items)| json!({"type": "rich_text_list", "style": "bullet", "indent": indent, "elements": items})).collect()
    }

    /// The menu that shows and hides the threads below each of `lists` (the lists of this page, so that
    /// whatever is on it can be picked), and, with one open, the button that closes them all. `None` = there
    /// are none below. A line says what the thread's own line in the list does, under the same
    /// channel, but the time comes first: the menu cuts a long line at its end.
    fn opener(&self, lists: &[&[usize]], s: &Shown) -> Option<Value> {
        let clock = s.is_one_day();
        let (mut some, mut open) = (0, 0);
        let mut groups = Vec::new();
        for list in lists {
            for (channel, _, here) in self.by_channel(list, list) {
                let mut lines = Vec::new();
                for i in here.into_iter().filter(|i| !self.node(*i).kids.is_empty()) {
                    let (n, time, below) = (self.node(i), self.brief(i, clock).0, self.count_below(i));
                    let opens = s.opens(&n.row);
                    let mark = if opens { "✓ " } else { "" };
                    let room = LINE_MAX - 1 - [mark, &time, &below].iter().map(|t| t.chars().count()).sum::<usize>();
                    let title = crate::text::truncate_chars(&plain_title(&n.row.title), room);
                    lines.push(option(format!("{mark}{time}\u{2002}{title}{below}"), n.row.ts.clone()));
                    (some, open) = (some + 1, open + usize::from(opens));
                }
                if lines.is_empty() {
                    continue;
                }
                let g = self.node(list[0]).group;
                let name = match (crate::chat::slack::SlackId::is_dm(channel), self.names.get(channel)) {
                    (true, _) => crate::t!("Direct message", "DM"),
                    (_, Some(name)) => format!("#{name}"),
                    _ => g.name(),
                };
                let label = crate::text::truncate_chars(&format!("{} {name}", g.dot()), LINE_MAX);
                groups.push(json!({"label": {"type": "plain_text", "text": label, "emoji": true}, "options": lines}));
            }
        }
        if some == 0 {
            return None;
        }
        if open < some {
            let all = option(crate::t!("Show all", "全部開く"), "all".into());
            groups.insert(0, json!({"label": {"type": "plain_text", "text": crate::t!("All threads", "全部のスレッド")}, "options": [all]}));
        }
        let says = match open {
            0 => crate::t!("Show threads below", "子スレッドを開く"),
            _ => crate::t!("Show or hide below", "子スレッドを開閉"),
        };
        let mut row = vec![menu(says, "kids", ("option_groups", groups))];
        if open > 0 {
            row.push(button(crate::t!("Hide all", "全部閉じる"), "kids", "none", false));
        }
        Some(actions(row))
    }

    /// The threads from `from` on, channel by channel: at most `limit` of them, and as many as fit in
    /// `room` blocks and `bytes` (always one). Also how many of them are in it.
    fn list(&self, threads: &[usize], from: usize, limit: usize, room: usize, bytes: &mut usize, s: &Shown) -> (Vec<Value>, usize) {
        let from_here = &threads[from.min(threads.len())..];
        let clock = s.is_one_day();
        let mut channels: Vec<&str> = Vec::new();
        let mut held = 0;
        for i in from_here.iter().take(limit) {
            let channel = self.node(*i).row.channel.as_str();
            let size: usize = self.bullets(&[*i], clock, |r| s.opens(r)).iter().map(|l| l.to_string().len()).sum();
            let new = !channels.contains(&channel);
            // Two blocks for each channel: its heading and its threads
            if held > 0 && ((new && 2 * (channels.len() + 1) > room) || size > *bytes) {
                break;
            }
            if new {
                channels.push(channel);
            }
            *bytes = bytes.saturating_sub(size);
            held += 1;
        }
        let mut out = Vec::new();
        for (_, says, here) in self.by_channel(&from_here[..held], threads) {
            out.push(section(format!("*{}*{says}", self.place(&self.node(here[0]).row))));
            out.push(json!({"type": "rich_text", "elements": self.bullets(&here, clock, |r| s.opens(r))}));
        }
        (out, held)
    }

    /// One page of a long list, with the menu over it and the buttons to the rest under it.
    fn page(&self, threads: &[usize], room: usize, s: &Shown) -> Vec<Value> {
        let from = if s.from < threads.len() { s.from } else { 0 };
        let (list, held) = self.list(threads, from, MANY, room - 2, &mut BYTES_MAX.clone(), s);
        let next = from + held;
        let mut out: Vec<Value> = self.opener(&[&threads[from..next]], s).into_iter().chain(list).collect();
        let mut nav = Vec::new();
        if from > 0 {
            nav.push(icon("←", crate::t!("Previous", "前へ"), "from", from.saturating_sub(MANY).to_string()));
        }
        if next < threads.len() {
            let left = threads.len() - next;
            nav.push(button(crate::t!("{left} more →", "残り {left} 件 →"), "from", next.to_string(), false));
        }
        if !nav.is_empty() {
            out.push(actions(nav));
        }
        out
    }

    fn draw(&self, s: &Shown) -> Vec<Value> {
        let list = !s.done && s.group.is_none();
        let mut top = vec![
            button(crate::t!("List", "一覧"), "list", "", list),
            button(crate::t!("Calendar", "カレンダー"), "done", "", s.done),
            icon("🔄", crate::t!("Refresh", "更新"), "refresh", String::new()),
        ];
        let mut out = Vec::new();
        if s.done {
            top.push(self.period(s));
            out.push(actions(top));
            self.draw_done(s, &mut out)
        } else {
            out.extend([actions(top), context(self.as_of())]);
            self.draw_state(s, &mut out)
        }
        out
    }

    /// When this was read, and the machines it could not be read from.
    fn as_of(&self) -> String {
        let (t, zone) = (WallClock::here(self.read_at).hhmm(), crate::clock::zone_abbrev_at(self.read_at));
        let day = date_words(day_of(self.read_at), false);
        let mut s = crate::t!("As of {day} {t} {zone}", "{day} {t} {zone} 時点");
        for (m, at) in self.silent {
            let m = esc(m);
            s.push_str(&match at {
                0 => crate::t!(" · {m} did not answer, so its threads are not here", "・{m} は応答が無く、そのスレッドは出ていません"),
                _ => {
                    let at = time_words(*at, self.now);
                    crate::t!(" · {m} is offline (as of {at})", "・{m} はオフライン({at} の記録)")
                }
            });
        }
        s
    }

    fn draw_state(&self, s: &Shown, out: &mut Vec<Value>) {
        let groups: Vec<(Group, Vec<usize>)> = Group::ALL.iter().map(|g| (*g, self.forest.roots_in(*g, self.now))).collect();
        // One group's own page
        if let Some((g, threads)) = s.group.as_deref().and_then(|c| groups.iter().find(|(g, _)| g.code() == c)) {
            out.push(actions(vec![button(crate::t!("← Back to the list", "← 一覧に戻る"), "list", "", false)]));
            out.push(header(group_title(*g, threads.len())));
            if *g == Group::Check {
                out.push(check_hint());
            }
            if threads.is_empty() {
                out.push(context(crate::t!("None", "ありません")));
                return;
            }
            out.extend(self.page(threads, MAX_BLOCKS - out.len(), s));
            return;
        }
        let mut bytes = BYTES_MAX;
        let top = out.len();
        let mut here: Vec<&[usize]> = Vec::new();
        for (n, (g, threads)) in groups.iter().enumerate() {
            out.push(header(group_title(*g, threads.len())));
            if threads.is_empty() {
                out.push(context(crate::t!("None", "ありません")));
                continue;
            }
            if *g == Group::Check {
                out.push(check_hint());
            }
            // Some room is left for the groups after this one
            let later: usize = groups[n + 1..].iter().map(|(_, t)| 3 + 2 * self.by_channel(&t[..t.len().min(FEW)], t).len()).sum();
            let limit = if *g == Group::Owner { FEW_OWNER } else { FEW };
            let room = MAX_BLOCKS - out.len() - later - 2;
            let (list, held) = self.list(threads, 0, limit, room, &mut bytes, s);
            out.extend(list);
            here.push(&threads[..held]);
            if held < threads.len() {
                let left = threads.len() - held;
                out.push(actions(vec![button(crate::t!("{left} more →", "残り {left} 件 →"), "group", g.code(), false)]));
            }
        }
        if let Some(menu) = self.opener(&here, s) {
            out.insert(top, menu);
        }
    }

    /// What follows a title: when, how many threads are below it, and why.
    fn tail(&self, i: usize, clock: bool) -> String {
        let why = self.brief(i, clock).1.map(|why| crate::t!(" · {why}", "・{why}"));
        self.when(i, clock) + &why.unwrap_or_default()
    }

    /// When, and how many threads are below it (never apart from the time).
    fn when(&self, i: usize, clock: bool) -> String {
        format!("\u{2002}{}{}", self.brief(i, clock).0, self.count_below(i))
    }

    fn count_below(&self, i: usize) -> String {
        match self.forest.below(i).len() {
            0 => String::new(),
            n => crate::t!("\u{a0}·\u{a0}{n}\u{a0}below", "\u{2060}・\u{2060}子\u{a0}{n}\u{2060}件"),
        }
    }

    /// The menu of the calendar: the months next to the one shown, the way back to this one, and its weeks.
    fn period(&self, s: &Shown) -> Value {
        let finished = self.forest.finished();
        let (this, month, last) = self.month(s);
        let count = |a: NaiveDate, b: NaiveDate| finished.iter().filter(|(d, _)| (a..=b).contains(d)).count();
        let name = |m: NaiveDate| {
            let (en, mo) = (m.format("%B"), m.month());
            crate::t!("{en}", "{mo}月")
        };
        let to = |words: String, m: NaiveDate| option(words, format!("m{m}"));
        let (before, after) = (month - Months::new(1), month + Months::new(1));
        let mut months = vec![to(crate::t!("← Previous month ({})", "← 前の月({})", name(before)), before)];
        if after < this {
            months.push(to(crate::t!("→ Next month ({})", "→ 次の月({})", name(after)), after));
            months.push(to(crate::t!("Back to this month ({})", "今月に戻る({})", name(this)), this));
        } else if after == this {
            months.push(to(crate::t!("→ Next month (this month)", "→ 次の月(今月)"), after));
        }

        let line = |words: String, n: usize, value: String| option(crate::t!("{words}: {n}", "{words} {n}件"), value);
        let mut weeks = vec![line(crate::t!("Whole month", "月全体"), count(month, last), "all".into())];
        let mut chosen = None;
        for w in monday_of(month).iter_weeks().take_while(|w| *w <= last) {
            let (n, here) = (count(w, w + Days::new(6)), s.week == Some(w));
            if n > 0 || here {
                weeks.push(line(week_in_menu(w), n, format!("w{w}")));
            }
            if here {
                chosen = weeks.last().cloned();
            }
        }
        let group = |label: String, options: Vec<Value>| json!({"label": {"type": "plain_text", "text": label}, "options": options});
        let groups = vec![group(crate::t!("Another month", "月を移る"), months), group(crate::t!("Weeks of {}", "{}の週", name(month)), weeks)];
        let mut menu = menu(crate::t!("Pick a month or week", "月・週で選ぶ"), "pick", ("option_groups", groups));
        if let Some(o) = chosen {
            menu["initial_option"] = o;
        }
        menu
    }

    /// The first days of this month and of the one shown, and the last day of the one shown.
    fn month(&self, s: &Shown) -> (NaiveDate, NaiveDate, NaiveDate) {
        let this = first_of(day_of(self.now));
        let month = s.month.unwrap_or(this);
        (this, month, month + Months::new(1) - Days::new(1))
    }

    fn draw_done(&self, s: &Shown, out: &mut Vec<Value>) {
        let finished = self.forest.finished();
        let (_, month, last) = self.month(s);
        let month_name = |m: NaiveDate| {
            let en = m.format("%B %Y").to_string();
            let (y, mo) = (m.year(), m.month());
            crate::t!("{en}", "{y}年{mo}月")
        };
        let count = |a: NaiveDate, b: NaiveDate| finished.iter().filter(|(d, _)| (a..=b).contains(d)).count();
        let (what, from, to) = match (s.day, s.week) {
            (Some(d), _) => {
                let (a, b) = days_of(d);
                let (first, last) = (date_words(a, true), date_words(b, true));
                let what = if a == b { first } else { crate::t!("{first} and {last}", "{first}・{last}") };
                (crate::t!(" {what}", "{what} "), a, b)
            }
            (None, Some(w)) => (crate::t!(" {}", "{} ", week_words(w)), w, w + Days::new(6)),
            (None, None) => (crate::t!(" in {}", "{} ", month_name(month)), month, last),
        };
        out.push(header(month_name(month)));
        out.push(weekdays());
        out.extend(calendar(month, last, s, count));
        let as_of = self.as_of();
        out.push(context(crate::t!(
            "Next to each date: the threads done. {as_of}",
            "数字は完了したスレッドの数。{as_of}"
        )));
        let threads: Vec<usize> = finished.iter().filter(|(d, _)| (from..=to).contains(d)).map(|(_, i)| *i).collect();
        let n = threads.len();
        out.push(header(crate::t!("✅ Done{what}: {n}", "✅ {what}完了 {n}件")));
        if threads.is_empty() {
            out.push(context(crate::t!("None", "ありません")));
            return;
        }
        out.extend(self.page(&threads, MAX_BLOCKS - out.len(), s));
    }
}

fn week_words(w: NaiveDate) -> String {
    let (a, b) = (date_words(w, false), date_words(w + Days::new(6), false));
    crate::t!("{a} – {b}", "{a}〜{b}")
}

/// The same for the menu, which cuts what it shows as chosen at about 145 pixels, the number after it included.
fn week_in_menu(w: NaiveDate) -> String {
    let (a, b) = (w, w + Days::new(6));
    let en = format!("{}–{}", a.format("%b %-d"), b.format("%b %-d"));
    let ja = format!("{}/{}〜{}/{}", a.month(), a.day(), b.month(), b.day());
    crate::t!("{en}", "{ja}")
}

/// A weekend's words with the same blank at both sides, as wide as the widest of its column: the words are in
/// the middle and the buttons under each other of one width. The days before it need none, for all of theirs
/// are narrower than the 80 pixels Slack gives every button.
///
/// The widths are those of Slack's bold letters, in hundredths of a pixel. The blanks are the two that Slack
/// keeps at the ends of a button's words, so a side can be off by less than a pixel.
fn in_the_middle(words: &str) -> String {
    const DIGIT: usize = 870;
    const SPACE: usize = 365;
    let wide = |s: &str| -> usize {
        let of = |c: char| match c {
            '0'..='9' | '–' => DIGIT,
            ' ' => SPACE,
            '(' | ')' => 412,
            'A'..='z' => 772,
            _ => 1500,
        };
        s.chars().map(of).sum()
    };
    let side = wide(&crate::t!("12–13 (16)", "12–13日 16")).saturating_sub(wide(words)) / 2;
    let pairs = (0..=side / DIGIT + 1).flat_map(|d| (0..5).map(move |s| (d, s)));
    let (digits, spaces) = pairs.min_by_key(|(d, s)| (d * DIGIT + s * SPACE).abs_diff(side)).unwrap_or_default();
    let blank = "\u{2007}".repeat(digits) + &"\u{a0}".repeat(spaces);
    format!("{blank}{words}{blank}")
}

/// The names over the calendar's columns: buttons that cannot be pressed, for only those are as wide as the
/// buttons under them on every screen. They have an action of their own, so that no press is taken for one.
fn weekdays() -> Value {
    let days = crate::t!("Mon Tue Wed Thu Fri", "月 火 水 木 金");
    let weekend = in_the_middle(&crate::t!("Sat–Sun", "土日"));
    let name = |n: &str| {
        let mut b = button(n.into(), "weekday", "", false);
        b["disabled"] = true.into();
        b
    };
    actions(days.split(' ').chain([weekend.as_str()]).map(name).collect())
}

/// A row of buttons for each week, with the date and the number finished on each. Saturday and Sunday are on
/// one: Slack hides all but five buttons of a row that has seven, and its table has no column narrower than
/// 120 pixels. A day with nothing finished says only its date. The chosen one pressed once more shows the
/// whole month.
///
/// The words are as short as they are for the row to fit beside a thread opened wide (559 pixels).
fn calendar(month: NaiveDate, last: NaiveDate, s: &Shown, count: impl Fn(NaiveDate, NaiveDate) -> usize) -> Vec<Value> {
    let day = |d: NaiveDate, w: NaiveDate| {
        let (a, b) = days_of(d);
        let (n, chosen) = (count(a, b), s.day.is_some_and(|d| days_of(d).0 == a));
        let dates = if a == b { a.day().to_string() } else { format!("{}–{}", a.day(), b.day()) };
        let words = match n {
            0 => crate::t!("{dates}", "{dates}日"),
            _ => crate::t!("{dates} ({n})", "{dates}日 {n}"),
        };
        let words = if a == b { words } else { in_the_middle(&words) };
        let value = if chosen { "all".into() } else { format!("d{a}") };
        let mut button = button(words, "pick", value, chosen || s.week == Some(w));
        let name = if a == b { date_words(a, true) } else { crate::t!("{} and {}", "{}と{}", date_words(a, true), date_words(b, true)) };
        button["accessibility_label"] = crate::t!("{name}: {n} done", "{name} 完了 {n}件").into();
        button
    };
    let weeks = monday_of(month).iter_weeks().take_while(|w| *w <= last);
    weeks.map(|w| actions(w.iter_days().take(6).map(|d| day(d, w)).collect())).collect()
}

// ── opening and pressing ────────────────────────────────────────────────────

/// How a thread leaves "ready for your check".
fn check_hint() -> Value {
    context(crate::t!("Claude's work is over. Write `done` in a thread to mark it done.", "Claude の作業は終わっています。スレッドに `done` と書くと完了になります。"))
}

/// Slack refuses the whole page over two buttons of one block with the same `action_id`: a repeated one gets
/// a number, which a press leaves out again ([`pressed`]).
fn tell_apart(block: &mut Value) {
    let elements = block.get_mut("elements").and_then(|e| e.as_array_mut());
    let mut seen: HashMap<String, usize> = HashMap::new();
    for b in elements.into_iter().flatten() {
        let Some(id) = b["action_id"].as_str().map(String::from) else { continue };
        let n = seen.entry(id.clone()).or_default();
        *n += 1;
        if *n > 1 {
            b["action_id"] = format!("{id}:{n}").into();
        }
    }
}

/// Which of the Home's buttons was pressed. `None` = not one of them.
fn pressed(action_id: &str) -> Option<&str> {
    action_id.strip_prefix(ACTION)?.split(':').next()
}

/// Pages drawn since the start.
static NAMED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Names never used before for the blocks that hold a choice: under an old name, Slack may keep showing
/// what was chosen there instead of what this page says.
fn name_afresh(view: &mut Value, page: u64) {
    let now = now_ms();
    let mut i = 0;
    let mut name = |b: &mut Value| {
        if b["type"] == "actions" {
            b["block_id"] = format!("{now}-{page}-{i}").into();
            i += 1;
        }
    };
    for b in view["blocks"].as_array_mut().into_iter().flatten() {
        name(b);
    }
}

/// Which drawing of the page a press was on, by the name of its block.
fn page_of(action: &Value) -> Option<&str> {
    Some(action["block_id"].as_str()?.rsplit_once('-')?.0)
}

fn view(mut blocks: Vec<Value>, shown: &Shown) -> Value {
    blocks.iter_mut().for_each(tell_apart);
    json!({
        "type": "home",
        "private_metadata": serde_json::to_string(shown).unwrap_or_default(),
        "blocks": blocks,
    })
}

/// What a press chose: the button's value, the option of a menu, or the date of a date picker.
fn chosen(action: &Value) -> String {
    [&action["value"], &action["selected_option"]["value"], &action["selected_date"]]
        .iter()
        .find_map(|v| v.as_str())
        .unwrap_or_default()
        .to_string()
}

impl Fleet {
    /// Whether `action` was pressed on the Home. When it was, it is answered (off the event loop).
    pub(crate) fn take_home_press(self: &Arc<Self>, action: &Value, body: &Value) -> bool {
        let Some(name) = action["action_id"].as_str().and_then(pressed) else {
            if body["view"]["type"] == "home" {
                rlog("warn", &format!("home: a press on something that is not ours: {}", action["action_id"]));
            }
            return false;
        };
        let view = &body["view"];
        let user = body["user"]["id"].as_str().unwrap_or_default().to_string();
        let timing = action["action_ts"].as_str().and_then(|t| t.parse::<f64>().ok()).zip(body["came_ms"].as_u64()).map(|(at, came)| {
            let on_the_way = came as i64 - (at * 1000.0) as i64;
            let answered = body["answered_us"].as_u64().unwrap_or_default();
            format!("came {on_the_way} ms after its action_ts, answered {answered} us later, taken up {} ms later", now_ms().saturating_sub(came))
        });
        rlog("info", &format!("home: press {name}: {}", timing.as_deref().unwrap_or("no times on it")));
        let shown = {
            let mut b = self.home.lock().unwrap_or_else(|e| e.into_inner());
            // Pressed again before the page was drawn anew: it goes on from the press before
            let page = page_of(action).map(|p| format!("{user} {p}"));
            let before = b.left.take().filter(|(p, _)| Some(p) == page.as_ref()).map(|(_, s)| s);
            let shown = before.unwrap_or_else(|| Shown::of(view["private_metadata"].as_str().unwrap_or_default()));
            let shown = shown.press(name, &chosen(action));
            b.left = page.map(|p| (p, shown.clone()));
            shown
        };
        let (fleet, afresh, turn) = (self.clone(), name == "refresh", self.next_turn(&user));
        tokio::spawn(async move { fleet.draw_home(&user, shown, afresh, turn).await });
        true
    }

    /// The bot's page was opened. Only its Home tab is ours to draw (the event comes for the others too).
    pub(crate) fn on_home_opened(self: &Arc<Self>, event: &Value) {
        if event["tab"].as_str() != Some("home") {
            return;
        }
        let shown = Shown { from: 0, group: None, ..Shown::of(event["view"]["private_metadata"].as_str().unwrap_or_default()) };
        let user = event["user"].as_str().unwrap_or_default().to_string();
        let (fleet, turn) = (self.clone(), self.next_turn(&user));
        tokio::spawn(async move { fleet.draw_home(&user, shown, true, turn).await });
    }

    fn next_turn(&self, user: &str) -> u64 {
        let mut b = self.home.lock().unwrap_or_else(|e| e.into_inner());
        let turn = b.turns.entry(user.to_string()).or_default();
        *turn += 1;
        *turn
    }

    async fn draw_home(&self, user: &str, shown: Shown, afresh: bool, turn: u64) {
        if user.is_empty() {
            return;
        }
        let latest = || self.home.lock().unwrap_or_else(|e| e.into_inner()).turns.get(user) == Some(&turn);
        let gate = self.home.lock().unwrap_or_else(|e| e.into_inner()).gate.clone();
        let one = gate.lock().await;
        if !latest() {
            return;
        }
        let lang = crate::bridge::thread_lang::usual();
        if self.owner().as_deref() != Some(user) {
            let said = crate::i18n::with(lang, || crate::t!("Only the Owner of this agentgw can see its threads here.", "ここにスレッドが出るのは、この agentgw の Owner だけです。"));
            return self.publish(user, view(vec![section(said)], &Shown::default()), "").await;
        }
        let start = std::time::Instant::now();
        // A press is answered with what is known. When that is old, the machines are asked after it
        let read_at = self.home.lock().unwrap_or_else(|e| e.into_inner()).read_at;
        let old = !afresh && read_at != 0 && now_ms().saturating_sub(read_at) >= FRESH_MS;
        if !old {
            self.read_threads(afresh).await;
        }
        let read = start.elapsed().as_millis();
        let page = self.home_view(&shown, lang).await;
        self.publish(user, page, &format!("read {read} ms, made {} ms, ", start.elapsed().as_millis() - read)).await;
        drop(one);
        if !old {
            return;
        }
        let before = self.known();
        self.read_threads(true).await;
        let _one = gate.lock().await;
        if self.known() != before && latest() {
            let page = self.home_view(&shown, lang).await;
            self.publish(user, page, "again with what the machines say now, ").await;
        }
    }

    /// What the machines said last, without when.
    fn known(&self) -> (BTreeMap<String, Vec<Row>>, Vec<String>) {
        let b = self.home.lock().unwrap_or_else(|e| e.into_inner());
        (b.answers.iter().flatten().map(|(m, a)| (m.clone(), a.rows.clone())).collect(), b.silent.clone())
    }

    async fn publish(&self, user: &str, view: Value, took: &str) {
        let blocks = view["blocks"].as_array().map_or(0, Vec::len);
        let start = std::time::Instant::now();
        match self.api.publish_home(user, view).await {
            Ok(()) => rlog("info", &format!("home: drawn for {user} ({blocks} blocks, {took}sent {} ms)", start.elapsed().as_millis())),
            Err(e) => rlog("error", &format!("home: Slack refused the page for {user}: {e}")),
        }
    }

    /// The threads as last read, those of machines that did not answer, and when that was.
    fn threads(&self) -> (Vec<(Row, Option<u64>)>, Vec<(String, u64)>, u64) {
        let b = self.home.lock().unwrap_or_else(|e| e.into_inner());
        let answers = b.answers.clone().unwrap_or_default();
        let silent: Vec<(String, u64)> = b.silent.iter().map(|m| (m.clone(), answers.get(m).map_or(0, |a| a.at))).collect();
        let rows = answers
            .into_iter()
            .flat_map(|(m, a)| {
                let as_of = b.silent.contains(&m).then_some(a.at);
                a.rows.into_iter().map(move |r| (r, as_of))
            })
            .collect();
        (rows, silent, b.read_at)
    }

    async fn home_view(&self, shown: &Shown, lang: crate::i18n::Lang) -> Value {
        let asks = self.asks.lock().await.clone();
        let now = now_ms();
        let (rows, silent, read_at) = self.threads();
        let site = self.site(rows.first().map(|(r, _)| r)).await;
        let names = self.names().await;
        let forest = Forest::of(rows, &asks, now);
        let mut posts = self.home.lock().unwrap_or_else(|e| e.into_inner()).posts.clone();
        // Drawn until every link is known to open: once, then with the first message where the newest is gone
        let mut v = loop {
            let scene = Scene { forest: &forest, site: &site, now, read_at, silent: &silent, names: &names, posts: &posts, unsure: Default::default() };
            let v = view(crate::i18n::with(lang, || scene.draw(shown)), shown);
            let unsure = scene.unsure.into_inner();
            if unsure.is_empty() {
                break v;
            }
            posts.extend(self.look_for(unsure, &forest, ASKS).await);
        };
        name_afresh(&mut v, NAMED.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        v
    }

    /// Learn ahead of a press what a page needs from Slack: the channels' names, and whether the threads
    /// under way or finished lately can be linked to.
    async fn get_ready(&self) {
        self.read_threads(true).await;
        self.read_names().await;
        let now = now_ms();
        let (rows, ..) = self.threads();
        self.site(rows.first().map(|(r, _)| r)).await;
        let asks = self.asks.lock().await.clone();
        let forest = Forest::of(rows, &asks, now);
        // The threads below others are only listed once opened, and there are many
        let lately = |r: &&Row| now.saturating_sub(r.since) < READY_DAYS * 86_400_000;
        let rows: Vec<&Row> = forest.roots.iter().map(|i| &forest.nodes[*i].row).filter(lately).collect();
        // The newest message, then the first one where that is gone
        for _ in 0..2 {
            let posts = self.home.lock().unwrap_or_else(|e| e.into_inner()).posts.clone();
            let unsure = rows.iter().filter_map(|r| links_to(r, &posts).err()).collect();
            self.look_for(unsure, &forest, READY_ASKS).await;
        }
    }

    /// The workspace's address, which every link starts with. Asked of Slack once, for one message.
    async fn site(&self, any: Option<&Row>) -> String {
        if let Some(s) = self.home.lock().unwrap_or_else(|e| e.into_inner()).site.clone() {
            return s;
        }
        let Some(r) = any else { return String::new() };
        let site = match self.api.get_permalink(&r.channel, &r.ts).await {
            Ok(link) => link.split_once("/archives/").map(|(s, _)| s.to_string()),
            Err(e) => {
                rlog("info", &format!("home: no link for {}:{}: {e}", r.channel, r.ts));
                None
            }
        };
        if let Some(s) = &site {
            self.home.lock().unwrap_or_else(|e| e.into_inner()).site = Some(s.clone());
        }
        // Slack's own address for any workspace: it finds the reader's
        site.unwrap_or_else(|| "https://slack.com".into())
    }

    /// Whether Slack has these messages. When it does not say in time, the first message of a thread is
    /// taken to be there and any other not to be, for this once.
    async fn look_for(&self, posts: std::collections::HashSet<(String, String)>, forest: &Forest, at_once: usize) -> Posts {
        use futures_util::StreamExt;
        let asked = futures_util::stream::iter(posts)
            .map(|(c, ts)| async move {
                let got = tokio::time::timeout(WAIT, self.api.has_message(&c, &ts)).await.ok().flatten();
                ((c, ts), got)
            })
            .buffer_unordered(at_once)
            .collect::<Vec<_>>()
            .await;
        let mut b = self.home.lock().unwrap_or_else(|e| e.into_inner());
        if b.posts.len() > 20_000 {
            b.posts.clear();
        }
        asked
            .into_iter()
            .map(|(post, got)| {
                if let Some(there) = got {
                    b.posts.insert(post.clone(), there);
                }
                let first = || forest.nodes.iter().any(|n| (&n.row.channel, &n.row.ts) == (&post.0, &post.1));
                let there = got.unwrap_or_else(first);
                (post, there)
            })
            .collect()
    }

    /// A message was deleted: whether Slack still has something there is asked again. (The first message
    /// of a thread with answers leaves a mark that can be linked to.)
    pub(crate) fn post_deleted(&self, event: &Value) {
        if let (Some(c), Some(ts)) = (event["channel"].as_str(), event["deleted_ts"].as_str()) {
            self.home.lock().unwrap_or_else(|e| e.into_inner()).posts.remove(&(c.to_string(), ts.to_string()));
        }
    }

    /// The channels' names. Asked of Slack the first time, and again every [`ROUND`].
    async fn names(&self) -> HashMap<String, String> {
        let known = self.home.lock().unwrap_or_else(|e| e.into_inner()).names.clone();
        if known.is_empty() { self.read_names().await } else { known }
    }

    async fn read_names(&self) -> HashMap<String, String> {
        let got = match self.api.bot_channels().await {
            Ok(got) => got.into_iter().collect(),
            Err(e) => {
                rlog("info", &format!("home: no channel names: {e}"));
                HashMap::new()
            }
        };
        let mut b = self.home.lock().unwrap_or_else(|e| e.into_inner());
        if !got.is_empty() {
            b.names = got;
        }
        b.names.clone()
    }

    /// Ask every machine how its threads stand, unless that was just done.
    async fn read_threads(&self, afresh: bool) {
        {
            let mut b = self.home.lock().unwrap_or_else(|e| e.into_inner());
            if b.answers.is_none() {
                b.answers = Some(std::fs::read_to_string(self.dir.join(FILE)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default());
            }
            if !afresh && now_ms().saturating_sub(b.read_at) < FRESH_MS {
                return;
            }
        }
        let others = self.links.connected().into_iter().filter(|m| *m != self.self_id);
        let asked = futures_util::future::join_all(others.map(|m| async move {
            let got = self.read_on_within(&m, WAIT, |req_id| link::LinkFrame::ReadThreads { req_id }).await;
            (m, got)
        }));
        // This machine's own are read right here, not through its own queues
        let own = async {
            let read = self.threads_here.clone()?;
            tokio::task::spawn_blocking(move || read()).await.ok()
        };
        let (mut got, own) = tokio::join!(asked, own);
        got.push((self.self_id.clone(), own));
        let known: Vec<String> = self.access().machines.keys().cloned().collect();
        let now = now_ms();
        let mut b = self.home.lock().unwrap_or_else(|e| e.into_inner());
        let mut answers = b.answers.take().unwrap_or_default();
        let mut answered = Vec::new();
        for (m, v) in got {
            if let Some(rows) = v.and_then(|v| serde_json::from_value::<Vec<Row>>(v["rows"].clone()).ok()) {
                answers.insert(m.clone(), Answer { at: now, rows });
                answered.push(m);
            }
        }
        // A machine taken off the fleet is gone, with its threads
        answers.retain(|m, _| answered.contains(m) || known.contains(m));
        b.silent = known.into_iter().chain([self.self_id.clone()]).filter(|m| !answered.contains(m)).collect();
        b.silent.sort();
        b.silent.dedup();
        b.read_at = now;
        if let Ok(text) = serde_json::to_string(&answers)
            && let Err(e) = crate::state_dir::write_atomic_mode(&self.dir.join(FILE), &text, Some(0o600))
        {
            rlog("error", &format!("home: {FILE} save failed: {e}"));
        }
        b.answers = Some(answers);
    }

    pub async fn drive_home(self: Arc<Self>) {
        // The machines connect again in the first seconds after a start
        let mut wait = std::time::Duration::from_secs(5);
        loop {
            tokio::time::sleep(wait).await;
            self.get_ready().await;
            wait = ROUND;
        }
    }
}

#[cfg(test)]
mod tests;
