use super::*;
use crate::i18n::Lang;

const DAY: u64 = 86_400_000;
/// 2026-12-23 03:00 UTC.
const NOW: u64 = 1_797_994_800_000;

fn row(ts: &str, state: State, since: u64) -> Row {
    Row { channel: "C1".into(), ts: ts.into(), title: format!("thread {ts}"), last_ts: None, state, asked_by: None, by_run: false, asked: None, still: false, since, talked: None }
}

fn ask(parent: &str, open: bool, outstanding: bool, last_kind: Option<&str>) -> (String, AskedFrom) {
    let state = if open { "approved" } else { "ended" };
    let a = json!({"channel": "C1", "thread_ts": parent, "state": state, "outstanding": outstanding, "last_kind": last_kind});
    ("C1".into(), serde_json::from_value(a).unwrap())
}

fn forest(rows: Vec<Row>, asks: &[(&str, (String, AskedFrom))]) -> Forest {
    Forest::of(rows.into_iter().map(|r| (r, None)).collect(), &asks.iter().map(|(t, a)| (t.to_string(), a.clone())).collect(), NOW)
}

/// Nothing asked of Slack yet.
/// Leaked: a scene only borrows it.
fn none() -> &'static Posts {
    Box::leak(Box::default())
}

fn by_channel() -> Shown {
    Shown { by_channel: true, ..Default::default() }
}

/// The calendar with its days out and nothing chosen on it.
fn whole_month() -> Shown {
    Shown { done: true, days: true, ..Default::default() }
}

fn draw(f: &Forest, s: &Shown) -> Vec<Value> {
    let scene = Scene { forest: f, site: "https://w.slack.com", now: NOW, silent: &[], posts: none(), files: None, unsure: Default::default(), bare: Default::default() };
    let blocks = crate::i18n::with(Lang::Ja, || scene.draw(s));
    assert!(blocks.len() <= MAX_BLOCKS, "{} blocks", blocks.len());
    assert!(serde_json::to_string(s).unwrap().len() <= 3_000, "Slack's limit on metadata");
    let v = view(blocks, s);
    slack_takes(&v);
    v["blocks"].as_array().unwrap().clone()
}

/// Slack's rules that a page of ours could break.
fn slack_takes(v: &Value) {
    fn check(v: &Value) {
        if v["type"] == "actions" {
            let mut ids: Vec<&str> = v["elements"].as_array().unwrap().iter().map(|e| e["action_id"].as_str().unwrap()).collect();
            let all = ids.len();
            ids.sort_unstable();
            ids.dedup();
            assert_eq!(ids.len(), all, "two buttons with one action_id: {v}");
            assert!(all <= 6, "Slack hides the rest behind \"+ N more\": {v}");
        }
        if v["type"] == "static_select" {
            let groups = v["option_groups"].as_array().cloned().unwrap_or_else(|| vec![json!({"options": v["options"]})]);
            assert!((1..=100).contains(&groups.len()), "{v}");
            for g in &groups {
                assert!(g["label"]["text"].as_str().unwrap_or("").chars().count() <= 75);
                let options = g["options"].as_array().unwrap();
                assert!((1..=100).contains(&options.len()), "{g}");
                assert!(options.iter().all(|o| (1..=75).contains(&o["text"]["text"].as_str().unwrap().chars().count())), "{g}");
            }
        }
        // It takes a check box's words with a link in them, but shows no link
        assert!(v["type"] != "checkboxes");
        assert!(v["text"]["text"].as_str().unwrap_or("").chars().count() <= 3_000);
        match v {
            Value::Null => panic!("Slack refuses a null"),
            Value::Array(a) => a.iter().for_each(check),
            Value::Object(o) => o.values().for_each(check),
            _ => {}
        }
    }
    let blocks = v["blocks"].as_array().unwrap();
    assert!(blocks.len() <= MAX_BLOCKS, "{} blocks", blocks.len());
    assert!(v.to_string().len() < 240_000, "{} bytes", v.to_string().len());
    check(&v["blocks"]);
}

/// The calendar's rows on a page.
fn weeks(blocks: &[Value]) -> Vec<Vec<Value>> {
    blocks.iter().filter(|b| b["elements"][0]["action_id"] == "home:pick" && b["elements"][0]["type"] == "button").map(|b| b["elements"].as_array().unwrap().clone()).collect()
}

/// Every button of the calendar, pressed as Slack sends it, lists its own days.
#[test]
fn every_day_of_the_calendar_is_told_from_the_others() {
    crate::clock::set_owner_zone("Asia/Tokyo");
    let f = forest((0..40).map(|i| row(&format!("{i}.1"), State::Done, NOW - i * DAY / 2)).collect(), &[]);
    let shown = whole_month();
    let rows = weeks(&draw(&f, &shown));
    assert!(rows.iter().all(|w| w.len() == 6));
    let words = rows.iter().flatten().map(|b| b["text"]["text"].as_str().unwrap());
    let blank = |c: char| c.is_whitespace();
    assert!(words.clone().all(|w| w.len() - w.trim_start_matches(blank).len() == w.len() - w.trim_end_matches(blank).len()), "in the middle");
    let picked: std::collections::BTreeSet<NaiveDate> = rows
        .iter()
        .flatten()
        .map(|b| shown.clone().press(pressed(b["action_id"].as_str().unwrap()).unwrap(), &chosen(b)).day.unwrap())
        .collect();
    assert_eq!(picked.len(), 30);
}

/// Saturday and Sunday are one button with the number of both, also over the end of a month, and a page
/// drawn when Sunday had a button of its own shows the weekend too.
#[test]
fn a_weekend_is_one_button() {
    crate::clock::set_owner_zone("Asia/Tokyo");
    // NOW is a Wednesday, 23 December: October 31 is 53 days before it, a Saturday
    let at = |ts: &str, days: u64| row(ts, State::Done, NOW - days * DAY);
    let f = forest(vec![at("1.1", 53), at("2.1", 52), at("3.1", 52), at("4.1", 51)], &[]);
    let october = whole_month().press("pick", "m2026-10-01");
    let last = weeks(&draw(&f, &october)).last().unwrap()[5].clone();
    assert_eq!((&last["text"]["text"], &last["value"]), (&json!("\u{2007}31–1日 3\u{2007}"), &json!("d2026-10-31")));
    let weekend = october.clone().press("pick", "d2026-10-31");
    let blocks = draw(&f, &weekend);
    let said = blocks.iter().filter(|b| b["type"] == "header").map(|b| b["text"]["text"].as_str().unwrap()).collect::<Vec<_>>();
    assert_eq!(said, ["✅ 10月31日(土)・11月1日(日) 完了 3件"]);
    assert_eq!(listed(&blocks).len(), 3);
    let again = weeks(&blocks).last().unwrap()[5].clone();
    assert_eq!((&again["style"], &again["value"]), (&json!("primary"), &json!("all")));
    assert_eq!(october.press("pick", "d2026-11-01"), weekend);
    let old = Shown { day: "2026-11-01".parse().ok(), ..weekend.clone() };
    assert_eq!(draw(&f, &old), blocks);
}

/// Every button and menu on the page, in order.
fn pressable(blocks: &[Value]) -> Vec<Value> {
    fn of(v: &Value) -> Vec<Value> {
        match v {
            Value::Array(a) => a.iter().flat_map(of).collect(),
            Value::Object(o) if o.contains_key("action_id") => vec![v.clone()],
            Value::Object(o) => o.values().flat_map(of).collect(),
            _ => Vec::new(),
        }
    }
    blocks.iter().flat_map(of).collect()
}

/// The threads at the top of the lists, in order. Each is a link.
fn listed(blocks: &[Value]) -> Vec<String> {
    let lists = blocks.iter().filter(|b| b["type"] == "rich_text").flat_map(|b| b["elements"].as_array().unwrap()).filter(|e| e["type"] == "rich_text_list" && e["indent"] == 0);
    lists
        .flat_map(|e| e["elements"].as_array().unwrap())
        .map(|l| {
            let title = &l["elements"][0];
            assert!(title["type"] == "link" && title["url"].as_str().unwrap().starts_with("https://w.slack.com/archives/"), "{l}");
            title["text"].as_str().unwrap().replace('\u{2060}', "")
        })
        .collect()
}

/// Every page of what `s` shows, by its own "next" button.
fn pages(scene: &Scene, s: &Shown) -> Vec<(Shown, Vec<Value>)> {
    let mut out: Vec<(Shown, Vec<Value>)> = Vec::new();
    let mut s = s.clone();
    loop {
        let blocks = scene.draw(&s);
        let v = view(blocks, &s);
        slack_takes(&v);
        let blocks = v["blocks"].as_array().unwrap().clone();
        let next = blocks.last().unwrap()["elements"].as_array().and_then(|e| e.last()).filter(|b| b["text"]["text"].as_str().unwrap_or("").ends_with('→')).cloned();
        out.push((s.clone(), blocks));
        let Some(b) = next else { return out };
        s = s.press(pressed(b["action_id"].as_str().unwrap()).unwrap(), &chosen(&b));
    }
}

fn place(f: &Forest, ts: &str) -> (Group, Why) {
    let n = f.nodes.iter().find(|n| n.row.ts == ts).unwrap();
    (n.group, n.why)
}

fn text(blocks: &[Value]) -> String {
    serde_json::to_string(blocks).unwrap().replace('\u{2060}', "")
}

/// Slack asks about a link whose words look like another address: no title is one to it, and all look the same.
#[test]
fn a_title_with_an_address_in_it_is_not_one_to_slack() {
    let j = "\u{2060}";
    for (title, says) in [
        ("move example.com to a new host", format!("move example.{j}com to a new host")),
        ("fix NOTES.md. Then a.b.c", format!("fix NOTES.{j}md. Then a.{j}b.{j}c")),
        ("ask bob@example.com", format!("ask bob@{j}example.{j}com")),
        ("https://example.com/x", format!("https:{j}//example.{j}com/x")),
        ("plain words: none", "plain words: none".into()),
        ("example\u{3002}com \u{3042}\u{3002}\u{300c}b", format!("example\u{3002}{j}com \u{3042}\u{3002}\u{300c}b")),
        ("a\u{200b}b\u{feff} c\u{202f}d", "ab c d".into()),
    ] {
        assert_eq!(link_words(title), says);
    }
    let named = Row { title: "move example.com".into(), ..row("1.1", State::Done, NOW) };
    let f = forest(vec![named], &[]);
    for s in [Shown::default(), whole_month()] {
        let sent = serde_json::to_string(&draw(&f, &s)).unwrap();
        assert!(sent.contains("move example.\u{2060}com") && !sent.contains("example.com"), "{sent}");
    }
}

#[test]
fn threads_go_by_what_they_wait_for() {
    let f = forest(
        vec![
            row("1.1", State::Question, NOW),
            row("1.2", State::Permission, NOW),
            row("1.3", State::Idle, NOW),
            row("1.4", State::Ended, NOW),
            row("1.5", State::Working, NOW),
            row("1.6", State::Done, NOW),
            row("1.7", State::Failed, NOW),
        ],
        &[],
    );
    assert_eq!(place(&f, "1.1"), (Group::Owner, Why::Question));
    assert_eq!(place(&f, "1.2"), (Group::Owner, Why::Permission));
    assert_eq!(place(&f, "1.3"), (Group::Check, Why::Over));
    assert_eq!(place(&f, "1.4"), (Group::Check, Why::Ended));
    assert_eq!(place(&f, "1.5"), (Group::Working, Why::Working));
    assert_eq!(place(&f, "1.6"), (Group::Done, Why::Done));
    assert_eq!(place(&f, "1.7"), (Group::Owner, Why::Failed));
}

#[test]
fn an_asked_thread_is_under_the_one_that_asked_and_keeps_it_working() {
    let f = forest(
        vec![row("1.1", State::Idle, NOW), row("2.1", State::Idle, NOW), row("3.1", State::Working, NOW), row("4.1", State::Idle, NOW)],
        // 1.1 asked 2.1, which asked 3.1; 4.1 was asked by a thread not on record
        &[("2.1", ask("1.1", true, false, Some("done"))), ("3.1", ask("2.1", true, true, None)), ("4.1", ask("9.9", true, false, None))],
    );
    let roots: Vec<&str> = f.roots.iter().map(|i| f.nodes[*i].row.ts.as_str()).collect();
    assert_eq!(roots.len(), 2, "{roots:?}");
    assert!(roots.contains(&"1.1") && roots.contains(&"4.1"), "a thread whose asker is unknown is not lost: {roots:?}");
    assert_eq!(place(&f, "1.1"), (Group::Working, Why::Below));
    assert_eq!(place(&f, "2.1"), (Group::Check, Why::Answered));

    let t = text(&draw(&f, &Shown::default()));
    assert!(!t.contains("子") && !t.contains("依頼先") && !t.contains("thread 3.1"), "{t}");
}

/// The red group is where the Owner looks first: a thread stopped further down brings the one on top there.
#[test]
fn a_thread_below_that_needs_the_owner_brings_the_top_one_up() {
    let f = forest(
        vec![row("1.1", State::Working, NOW), row("2.1", State::Permission, NOW - 5), row("3.1", State::Done, NOW), row("4.1", State::Question, NOW), row("5.1", State::Idle, NOW), row("6.1", State::Failed, NOW)],
        &[("2.1", ask("1.1", true, true, None)), ("4.1", ask("3.1", true, true, None)), ("6.1", ask("5.1", true, true, None))],
    );
    assert_eq!(place(&f, "1.1"), (Group::Owner, Why::BelowAsks));
    assert_eq!(f.nodes[0].row.since, NOW - 5, "since the question");
    assert_eq!(place(&f, "3.1"), (Group::Done, Why::Done), "what is done stays done");
    assert_eq!(place(&f, "5.1"), (Group::Check, Why::Over), "a failure is told to the thread that asked");
    // What it asks in words is for the thread on top, which asks the Owner itself
    let f = forest(vec![row("1.1", State::Idle, NOW), row("2.1", State::Question, NOW)], &[("2.1", ask("1.1", true, false, None))]);
    assert_eq!((place(&f, "1.1"), place(&f, "2.1")), ((Group::Check, Why::Over), (Group::Check, Why::AskedBack)));
}

/// While anything under it is at work, a thread with an open question is at work, and it is back with the
/// Owner once all of that is over. The list by channel, the filter and the counts go by the same.
#[test]
fn an_open_question_is_behind_the_work_below() {
    let asks = [("2.1", ask("1.1", true, true, None)), ("3.1", ask("2.1", true, true, None))];
    let of = |top: State, child: State, below: State| forest(vec![row("1.1", top, NOW - 9), row("2.1", child, NOW - DAY), row("3.1", below, NOW)], &asks);
    let top = |f: &Forest| place(f, "1.1");
    let f = of(State::Question, State::Working, State::Done);
    assert_eq!(top(&f), (Group::Working, Why::Below));
    for s in [Shown::default(), by_channel(), Shown::default().press("find", "1.1"), by_channel().press("find", "1.1")] {
        let t = text(&draw(&f, &s));
        assert!(t.contains("作業中 1") && t.contains("thread 1.1"), "{t}");
    }
    assert_eq!(top(&of(State::Question, State::Idle, State::Working)), (Group::Working, Why::Below), "two threads down");
    // All of it is over, was finished or failed, or stopped with its answer owed
    for (child, below) in [(State::Idle, State::Done), (State::Done, State::Done), (State::Ended, State::Failed)] {
        let f = of(State::Question, child, below);
        assert_eq!((top(&f), f.nodes[0].row.since), ((Group::Owner, Why::Question), NOW - 9), "{child:?} {below:?}");
    }
    // What stops the work itself is the Owner's at once
    assert_eq!(top(&of(State::Permission, State::Working, State::Done)), (Group::Owner, Why::Permission));
    assert_eq!(top(&of(State::Choice, State::Working, State::Done)), (Group::Owner, Why::Choice));
    assert_eq!(top(&of(State::Failed, State::Working, State::Done)), (Group::Owner, Why::Failed));
    assert_eq!(top(&of(State::Question, State::Working, State::Permission)), (Group::Owner, Why::Question));
    assert_eq!(top(&of(State::Idle, State::Working, State::Permission)), (Group::Owner, Why::BelowAsks));
    // A question further down with nobody on record to take it up waits behind the work as well
    let f = |state| {
        let below = Row { asked_by: Some(("C1".into(), "1.1".into())), ..row("2.1", State::Question, NOW - 5) };
        forest(vec![row("1.1", state, NOW), below], &[])
    };
    assert_eq!(top(&f(State::Working)), (Group::Working, Why::Working));
    assert_eq!(top(&f(State::Idle)), (Group::Owner, Why::BelowAsks));
}

/// A thread that hangs, or whose machine went away while it worked, hides no question for good.
#[test]
fn work_nobody_sees_any_more_hides_no_question() {
    let asks = HashMap::from([("2.1".to_string(), ask("1.1", true, true, None))]);
    let of = |child: Row, as_of| Forest::of(vec![(row("1.1", State::Question, NOW), None), (child, as_of)], &asks, NOW);
    let child = row("2.1", State::Working, NOW);
    assert_eq!(place(&of(child.clone(), None), "1.1").0, Group::Working);
    assert_eq!(place(&of(child.clone(), Some(NOW - DAY)), "1.1"), (Group::Owner, Why::Question));
    assert_eq!(place(&of(Row { still: true, ..child }, None), "1.1"), (Group::Owner, Why::Question));
    // Its own work, last heard of before its machine went away
    let own = Row { asked: Some(NOW - 7), ..row("1.1", State::Working, NOW) };
    let f = Forest::of(vec![(own.clone(), Some(NOW))], &HashMap::new(), NOW);
    assert_eq!((place(&f, "1.1"), f.nodes[0].row.since), ((Group::Owner, Why::Question), NOW - 7));
    assert_eq!(place(&forest(vec![own], &[]), "1.1"), (Group::Working, Why::Working));
}

#[test]
fn a_request_closed_by_its_asker_waits_for_nobody() {
    let f = forest(
        vec![row("1.1", State::Idle, NOW), row("2.1", State::Question, NOW), row("3.1", State::Idle, NOW)],
        &[("2.1", ask("1.1", false, false, None)), ("3.1", ask("1.1", true, false, Some("question")))],
    );
    assert_eq!(place(&f, "2.1"), (Group::Done, Why::Done));
    assert_eq!(place(&f, "3.1"), (Group::Check, Why::AskedBack));
    assert_eq!(place(&f, "1.1"), (Group::Check, Why::Over));
}

/// Nobody marks a scheduled run's thread done: once its work is over it does not wait for the Owner's
/// check, unless something in it needs the Owner.
#[test]
fn a_scheduled_runs_thread_is_done_once_its_work_is_over() {
    let run = |ts: &str, state| Row { by_run: true, ..row(ts, state, NOW) };
    let from_run = |last: Option<&str>| {
        let (ch, a) = ask("9.9", true, false, last);
        (ch, AskedFrom { channel: "QS1-R1".into(), ..a })
    };
    let f = forest(
        vec![
            run("1.1", State::Idle),
            run("1.2", State::Question),
            run("1.3", State::Permission),
            run("1.4", State::Choice),
            run("1.5", State::Failed),
            run("1.6", State::Working),
            // The run is still on
            run("2.1", State::Idle),
            run("2.2", State::Question),
            // It asked others
            run("3.1", State::Idle),
            row("3.2", State::Working, NOW),
            run("4.1", State::Idle),
            row("4.2", State::Permission, NOW),
            run("5.1", State::Idle),
            row("5.2", State::Idle, NOW),
        ],
        &[
            ("2.1", from_run(Some("done"))),
            ("2.2", from_run(Some("question"))),
            ("3.2", ask("3.1", true, true, None)),
            ("4.2", ask("4.1", true, true, None)),
            ("5.2", ask("5.1", true, false, Some("done"))),
        ],
    );
    for ts in ["1.1", "2.1", "5.1"] {
        assert_eq!(place(&f, ts), (Group::Done, Why::Done), "{ts}");
    }
    for ts in ["1.2", "1.3", "1.4", "1.5", "2.2", "4.1"] {
        assert_eq!(place(&f, ts).0, Group::Owner, "{ts}");
    }
    assert_eq!(place(&f, "1.6").0, Group::Working);
    assert_eq!(place(&f, "3.1"), (Group::Working, Why::Below));
}

#[test]
fn threads_that_asked_each_other_are_still_shown() {
    let f = forest(
        vec![row("1.1", State::Idle, NOW), row("2.1", State::Idle, NOW), row("3.1", State::Idle, NOW)],
        &[("1.1", ask("2.1", true, false, None)), ("2.1", ask("1.1", true, false, None)), ("3.1", ask("2.1", true, false, None))],
    );
    let mut seen: Vec<usize> = f.roots.clone();
    seen.extend(f.roots.iter().flat_map(|r| f.below(*r).into_iter()));
    seen.sort();
    assert_eq!(seen, [0, 1, 2]);
}

/// Once the request is forgotten by the gateway, the thread's own machine still says who asked.
#[test]
fn a_machine_that_remembers_the_asker_is_believed() {
    let kid = Row { asked_by: Some(("C1".into(), "1.1".into())), ..row("2.1", State::Done, NOW) };
    let f = forest(vec![row("1.1", State::Done, NOW), kid], &[]);
    assert_eq!((f.roots.len(), f.finished().len()), (1, 1));
}

#[test]
fn a_moved_conversation_is_listed_once() {
    let mut old = row("1.1", State::Idle, NOW - DAY);
    old.title = "old".into();
    let f = Forest::of(vec![(row("1.1", State::Working, NOW), None), (old, Some(NOW - DAY))], &HashMap::new(), NOW);
    assert_eq!(f.nodes.len(), 1);
    assert_eq!(f.nodes[0].row.state, State::Working);
}

/// Every thread can be reached by the buttons, however many there are.
#[test]
fn many_threads_are_all_reachable_within_slacks_limits() {
    let mut rows = Vec::new();
    let mut asks = Vec::new();
    for i in 0..300u64 {
        let ts = format!("17979{i:05}.000100");
        rows.push(row(&ts, [State::Question, State::Idle, State::Working, State::Done][i as usize % 4], NOW - i * 1000));
        for k in 0..i % 30 {
            let kid = format!("17980{i:05}.{k:06}");
            rows.push(row(&kid, State::Idle, NOW));
            asks.push((kid, ask(&ts, false, false, None)));
        }
    }
    let f = Forest::of(rows.into_iter().map(|r| (r, None)).collect(), &asks.into_iter().collect(), NOW);
    assert_eq!(f.roots.len(), 300);
    {
        draw(&f, &Shown::default());
        let scene = Scene { forest: &f, site: "https://w.slack.com", now: NOW, silent: &[], posts: none(), files: None, unsure: Default::default(), bare: Default::default() };
        crate::i18n::with(Lang::Ja, || {
            for g in Group::ALL {
                let s = Shown::default().press("group", g.code());
                let mut seen: Vec<String> = pages(&scene, &s).iter().flat_map(|(_, b)| listed(b)).collect();
                let want = f.roots_in(g, NOW).len();
                assert_eq!(seen.len(), want, "{g:?}");
                seen.sort();
                seen.dedup();
                assert_eq!(seen.len(), want, "{g:?}: each once");
            }
            let mut screens = vec![Shown::default(), whole_month()];
            screens.extend(Group::ALL.iter().map(|g| Shown::default().press("group", g.code())));
            let other = |s: &Shown| s.clone().press("order", BY_CHANNEL);
            screens.extend(screens.clone().iter().filter(|s| !s.done).flat_map(|s| [other(s), other(s).press("find", "THREAD")]));
            for s in screens {
                let all = pages(&scene, &s);
                if let Some(g) = Group::ALL.into_iter().find(|g| s.group.as_deref() == Some(g.code())) {
                    assert_eq!(all.iter().map(|(_, b)| listed(b).len()).sum::<usize>(), f.roots_in(g, NOW).len(), "{g:?}");
                }
            }
        });
    }
}

#[test]
fn a_press_is_known_by_its_button() {
    assert_eq!(pressed("home:from"), Some("from"));
    assert_eq!(pressed("home:from:2"), Some("from"));
    assert_eq!(pressed("perm:allow:1"), None);
}

/// Channel by channel, the channel with the newest thread first, and what the heading says
/// is not said again.
#[test]
fn a_list_goes_by_channel() {
    let on = |ts: &str, ch: &str, state, since| Row { channel: ch.into(), ..row(ts, state, since) };
    let f = forest(
        vec![on("1.1", "C1", State::Question, NOW - 1), on("2.1", "C2", State::Question, NOW - 2), on("3.1", "C1", State::Permission, NOW - 3), on("4.1", "C1", State::Idle, NOW)],
        &[("4.1", ask("1.1", false, false, None))],
    );
    let blocks = draw(&f, &by_channel());
    assert_eq!(listed(&blocks), ["thread 1.1", "thread 3.1", "thread 2.1"]);
    let kinds: Vec<&str> = blocks[3..8].iter().map(|b| b["type"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["header", "section", "rich_text", "section", "rich_text"]);
    assert_eq!((&blocks[4]["text"]["text"], &blocks[6]["text"]["text"]), (&json!("*<#C1>*  2件"), &json!("*<#C2>*  1件")));
    let t = text(&blocks[5..6]);
    assert!(t.contains(&format!("\u{2002}{}\"", short_time(NOW - 1, NOW))) && t.contains("・許可待ち"), "{t}");
}

/// One list for each group, the thread written in last first, each line with its channel and that time.
#[test]
fn a_list_may_go_by_the_latest_message() {
    crate::clock::set_owner_zone("Asia/Tokyo");
    let on = |ts: &str, ch: &str, state, since, talked| Row { channel: ch.into(), talked: Some(talked), ..row(ts, state, since) };
    let f = forest(
        vec![
            on("1.1", "C1", State::Question, NOW - 1, NOW - 3 * DAY),
            on("2.1", "C2", State::Permission, NOW - 2, NOW - 1000),
            on("3.1", "C1", State::Question, NOW - 3, NOW - 2000),
            on("4.1", "D1", State::Question, NOW - 4, NOW - 4 * DAY),
        ],
        &[],
    );
    let s = Shown::default();
    let blocks = draw(&f, &s);
    assert_eq!(listed(&blocks), ["thread 2.1", "thread 3.1", "thread 1.1", "thread 4.1"]);
    let lists: Vec<&Value> = blocks.iter().filter(|b| b["type"] == "rich_text").collect();
    assert_eq!(lists.len(), 1, "no channel headings");
    let line = |i: usize| lists[0]["elements"][0]["elements"][i]["elements"].as_array().unwrap().clone();
    let ja = |t| crate::i18n::with(Lang::Ja, || time_words(t, NOW));
    assert_eq!(line(0)[2], json!({"type": "channel", "channel_id": "C2"}));
    assert_eq!(line(0)[3]["text"], format!("\u{2002}{}・許可待ち", ja(NOW - 1000)));
    assert_eq!(line(2)[3]["text"], format!("\u{2002}{}", ja(NOW - 3 * DAY)), "the last message, not since when it waits");
    assert_eq!(line(3)[2]["text"], "DM");
    assert_eq!(listed(&draw(&f, &s.press("order", BY_CHANNEL))), ["thread 1.1", "thread 3.1", "thread 2.1", "thread 4.1"]);
    // A page drawn before there was an order to choose, or when this one had to be chosen
    for old in ["{}", r#"{"newest":true}"#, ""] {
        assert_eq!(listed(&draw(&f, &Shown::of(old)))[0], "thread 2.1", "{old}");
    }
}

/// A machine that does not say when a thread was last written in is taken by what it does say.
#[test]
fn a_row_without_the_time_of_its_last_message_still_has_one() {
    let r = Row { last_ts: Some("1782000000.000100".into()), ..row("1.1", State::Idle, 5) };
    assert_eq!(r.talked_at(), 1_782_000_000_000);
    assert_eq!(row("1.1", State::Idle, 5).talked_at(), 5);
    let old: Row = serde_json::from_value(json!({"channel": "C1", "ts": "1.1", "title": "x", "state": "idle", "since": 7})).unwrap();
    assert_eq!(old.talked_at(), 7);
}

/// The order and the filter stay through every button, the calendar and a page of the rest.
#[test]
fn the_order_and_the_filter_stay_until_they_are_changed() {
    let s = Shown::default().press("order", BY_CHANNEL).press("find", "  見積もり ");
    let kept = |s: &Shown| (s.by_channel, s.find.clone());
    let want = (true, Some("見積もり".to_string()));
    for steps in [vec![("group", "c"), ("list", "")], vec![("done", ""), ("pick", "w2026-12-14"), ("list", "")], vec![("group", "c"), ("from", "50"), ("list", "")]] {
        let mut at = s.clone();
        for (action, value) in &steps {
            at = at.press(action, value);
            assert_eq!(kept(&at), want, "{steps:?}");
        }
        assert_eq!(kept(&Shown::of(&serde_json::to_string(&at).unwrap())), want);
    }
    let paged = s.clone().press("group", "c").press("from", "50");
    assert_eq!((paged.clone().press("order", "newest").from, paged.press("find", "x").from), (0, 0), "from the top of what it lists then");
    assert_eq!(s.press("find", "").find, None);
    assert_eq!(words_to_find(&"あ".repeat(500)).unwrap().chars().count(), FIND_MAX);
}

/// Large and small letters and wide ones are the same, a name is looked through past where it is cut, and
/// every number on the page is of what is left.
#[test]
fn a_filter_leaves_the_threads_with_it_in_the_name() {
    let named = |i: usize, title: &str, state| Row { title: title.into(), channel: format!("C{}", i % 2), ..row(&format!("{i}.1"), state, NOW - i as u64) };
    let long = format!("{} tail", "x".repeat(80));
    let mut rows = vec![
        named(1, "OPS-273 ホームの一覧", State::Working),
        named(2, "ops-27 the report", State::Question),
        named(3, "見積もり", State::Question),
        named(4, &long, State::Idle),
        named(5, "", State::Idle),
    ];
    rows.extend((10..40).map(|i| named(i, &format!("daily {i}"), State::Idle)));
    let f = forest(rows, &[]);
    for order in [BY_CHANNEL, "newest"] {
        let find = |w: &str| draw(&f, &Shown::default().press("order", order).press("find", w));
        assert_eq!(listed(&find("ops-27")), ["OPS-273 ホームの一覧", "ops-27 the report"]);
        assert_eq!(listed(&find("ＯＰＳ-273")), ["OPS-273 ホームの一覧"]);
        assert_eq!(listed(&find("の一")), ["OPS-273 ホームの一覧"]);
        assert_eq!(listed(&find("TAIL")).len(), 1);
        let t = text(&find("daily"));
        assert!(t.contains("「daily」30件 ✕") && t.contains("確認待ち 30件") && t.contains("作業中 0件") && t.contains("残り 18 件"), "{t}");
        let none = find("題名なし");
        assert!(listed(&none).is_empty() && text(&none).contains("この一覧にはありません"), "words of ours are not a name");
        assert!(none.iter().all(|b| b["type"] != "header"), "no four empty headings");
        let rest = draw(&f, &Shown::default().press("order", order).press("find", "daily").press("group", "c"));
        assert_eq!(listed(&rest).len(), 30);
    }
    let clear = draw(&f, &Shown::default().press("find", "ops"))[0]["elements"][3].clone();
    assert_eq!(Shown::default().press("find", "ops").press(pressed(clear["action_id"].as_str().unwrap()).unwrap(), &chosen(&clear)), Shown::default());
    let asks = |s: &Shown| text(&draw(&f, s)).contains("絞り込む");
    assert!(asks(&Shown::default()) && asks(&Shown::default().press("group", "c")) && asks(&whole_month()), "on every screen");
    assert!(draw(&f, &Shown::default().press("find", "ops")).iter().all(|b| b["type"] != "input"), "nothing to type in stays on the page");
}

/// What Slack asks while somebody types `typed` in the field of `page`, through the library's types: it reads
/// the whole page, and could not answer about one it has no model for.
fn typing(page: &Value, typed: &str) -> Value {
    let mut v = page.clone();
    for (k, x) in [("id", json!("V1")), ("team_id", json!("T1")), ("hash", json!("1.a")), ("callback_id", json!("")), ("external_id", json!("")), ("previous_view_id", Value::Null), ("root_view_id", json!("V1")),
        ("app_id", json!("A1")), ("app_installed_team_id", json!("T1")), ("bot_id", json!("B1")), ("title", json!({"type": "plain_text", "text": "View Title", "emoji": true})), ("clear_on_close", json!(false)),
        ("notify_on_close", json!(false)), ("close", Value::Null), ("submit", Value::Null), ("state", json!({"values": {}}))] {
        v[k] = x;
    }
    let ask = json!({"type": "block_suggestion", "team": {"id": "T1", "domain": "d"}, "user": {"id": "U_OWNER", "username": "u", "name": "u", "team_id": "T1"}, "api_app_id": "A1", "token": "t",
        "container": {"type": "view", "view_id": "V1"}, "enterprise": null, "is_enterprise_install": false, "action_id": "home:find", "block_id": page["blocks"][0]["block_id"], "value": typed, "view": v});
    match serde_json::from_value(ask).expect("the library reads the page") {
        slack_morphism::prelude::SlackInteractionEvent::BlockSuggestion(ev) => serde_json::to_value(ev).unwrap(),
        _ => panic!("not what is asked while typing"),
    }
}

/// The page drawn last, once it is `like` that.
async fn page_like(api: &crate::chat::fake::FakeChat, like: impl Fn(&Shown) -> bool) -> (Value, Shown) {
    for _ in 0..400 {
        if let Some(h) = homes(api).last() {
            let page: Value = serde_json::from_str(h.strip_prefix("home U_OWNER ").unwrap()).unwrap();
            let shown = Shown::of(page["private_metadata"].as_str().unwrap());
            if like(&shown) {
                return (page, shown);
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("no such page was drawn: {:?}", homes(api).last());
}

/// The field stands in the row of buttons while it is wanted. What is typed filters the threads under it
/// right away, and Enter — a press of the one line it offers — ends the typing.
#[tokio::test]
async fn enter_filters_by_what_was_typed() {
    let (f, api) = fleet("enter");
    let was = Shown { by_channel: true, ..Default::default() };
    let press = |page: &str, action: Value| {
        let mut a = action;
        a["block_id"] = page.into();
        assert!(f.take_home_press(&a, &json!({"user": {"id": "U_OWNER"}, "view": {"type": "home", "private_metadata": serde_json::to_string(&was).unwrap()}})));
    };
    press("5-1-0", json!({"action_id": format!("home:{ASK}:3")}));
    let (page, shown) = page_like(&api, |s| s.asking).await;
    assert_eq!(shown, Shown { asking: true, ..was.clone() });
    let row = page["blocks"][0]["elements"].as_array().unwrap();
    assert_eq!(row.iter().map(|e| e["type"].as_str().unwrap()).collect::<Vec<_>>(), ["button", "button", "button", "external_select"]);
    assert_eq!((&row[3]["focus_on_load"], &row[3]["min_query_length"]), (&json!(true), &json!(1)));
    assert_eq!(row[2]["action_id"].as_str().and_then(pressed), Some("order"), "the order stays where it was");

    // A Japanese reading nobody named a thread by: no line, so that Enter waits for what it is turned into
    assert!(f.suggest(&typing(&page, "すれっど")).await.is_empty());
    let lines = f.suggest(&typing(&page, " Thread  1 ")).await;
    let [(says, value)] = &lines[..] else { panic!("one line: {lines:?}") };
    assert!(says.contains("Thread 1") && says.contains('1') && says.chars().count() <= 75, "{says}");
    let (under, _) = page_like(&api, |s| s.asking && s.find.as_deref() == Some("Thread 1")).await;
    assert_eq!(under["blocks"][0], page["blocks"][0], "the row is the same, name and all, or Slack would drop what is typed");

    // It is not drawn under somebody's hands for a change elsewhere
    let drawn = homes(&api).len();
    assert!(f.draw_changes().await);
    assert_eq!(homes(&api).len(), drawn);

    let block = under["blocks"][0]["block_id"].as_str().unwrap().to_string();
    press(&block, json!({"action_id": "home:find", "selected_option": {"value": value}}));
    let (page, shown) = page_like(&api, |s| !s.asking).await;
    assert_eq!(shown, Shown { find: Some("Thread 1".into()), ..was });
    assert!(page["blocks"][0].to_string().contains("Thread 1"), "the button says it");
}

fn ask_for_field(f: &Arc<Fleet>, was: &Shown) {
    let body = json!({"user": {"id": "U_OWNER"}, "view": {"type": "home", "private_metadata": serde_json::to_string(was).unwrap()}});
    assert!(f.take_home_press(&json!({"block_id": "5-1-0", "action_id": format!("home:{ASK}")}), &body));
}

/// Slack does not say that the field was left, so it goes away when nothing more is typed, and the page is as
/// it was before. More typing keeps it, with words nobody named a thread by too.
#[tokio::test]
async fn typing_without_enter_is_let_go() {
    let (f, api) = fleet("quiet");
    let was = Shown { by_channel: true, ..Default::default() };
    ask_for_field(&f, &was);
    let (page, _) = page_like(&api, |s| s.asking).await;
    for typed in ["thr", "すれっど", "thread 1"] {
        f.suggest(&typing(&page, typed)).await;
        tokio::time::sleep(QUIET * 6 / 10).await;
    }
    page_like(&api, |s| s.asking && s.find.as_deref() == Some("thread 1")).await;
    let (_, shown) = page_like(&api, |s| !s.asking).await;
    assert_eq!(shown, was);
}

/// Enter pressed before Slack shows the line chooses nothing. The field is still there, and the next Enter does.
#[tokio::test]
async fn the_line_can_be_chosen_after_an_enter_too_soon() {
    let (f, api) = fleet("soon");
    ask_for_field(&f, &Shown::default());
    let (page, _) = page_like(&api, |s| s.asking).await;
    let lines = f.suggest(&typing(&page, "thread 1")).await;
    let (under, _) = page_like(&api, |s| s.asking && s.find.is_some()).await;
    tokio::time::sleep(QUIET / 2).await;
    let body = json!({"user": {"id": "U_OWNER"}, "view": {"type": "home", "private_metadata": under["private_metadata"]}});
    f.take_home_press(&json!({"block_id": under["blocks"][0]["block_id"], "action_id": "home:find", "selected_option": {"value": lines[0].1}}), &body);
    let (_, shown) = page_like(&api, |s| !s.asking).await;
    assert_eq!(shown, Shown { find: Some("thread 1".into()), ..Default::default() });
    // What was to end the typing does not end the filter
    tokio::time::sleep(QUIET).await;
    page_like(&api, |s| *s == shown).await;
}

/// Any other button does what it says, without what was typed.
#[test]
fn any_press_lets_go_of_what_was_typed() {
    let asking = Shown { find: Some("ops".into()), ..Shown::default().press(ASK, "") };
    assert_eq!(asking.clone().press("list", ""), Shown::default());
    assert_eq!(asking.clone().press("order", BY_CHANNEL), by_channel());
    assert!(asking.clone().press("done", "") == Shown::calendar_at(now_ms()));
    assert_eq!(asking.press("find", "ops"), Shown::default().press("find", "ops"), "Enter keeps it");
}

/// Two buttons pressed in a row may both come from the page as it was before the first.
#[tokio::test]
async fn a_second_press_on_the_same_page_goes_on_from_the_first() {
    let (f, api) = fleet("twice");
    let body = json!({"user": {"id": "U_OWNER"}, "view": {"type": "home", "private_metadata": "{\"done\":true}"}});
    let press = |page: &str, action: &str, value: &str| f.take_home_press(&json!({"block_id": format!("{page}-1"), "action_id": format!("home:{action}"), "value": value}), &body);
    let left = || f.home.lock().unwrap().left.clone().unwrap().1;
    press("5-1", "month", "2026-11-01");
    press("5-1", "pick", "d2026-11-03");
    assert_eq!((left().month.unwrap().to_string(), left().day.unwrap().to_string()), ("2026-11-01".into(), "2026-11-03".into()));
    press("5-2", "order", "newest");
    assert_eq!(left(), Shown { days: false, ..whole_month() }, "a page drawn since says itself what it shows");
    // Only what was asked for last is drawn at the end
    press("5-2", "list", "");
    for _ in 0..200 {
        if homes(&api).last().is_some_and(|h| h.contains("thread 1.1")) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("{:?}", homes(&api).last());
}

/// Those below a thread are not on the page, and nothing on it opens them. A page
/// drawn when there was a menu for that still says which were open, and the menu may still be pressed.
#[test]
fn threads_below_are_not_listed() {
    let f = forest(
        vec![row("1.1", State::Question, NOW), row("2.1", State::Idle, NOW), row("3.1", State::Working, NOW)],
        &[("2.1", ask("1.1", true, false, Some("done"))), ("3.1", ask("2.1", true, true, None))],
    );
    let old = Shown::of(r#"{"every":true,"kids":["1.1"]}"#);
    for s in [old, Shown::default().press("kids", "1.1"), Shown::default().press("kids", "all"), Shown::default().press("kids", "none")] {
        assert_eq!(s, Shown::default());
    }
    let done = whole_month().press("pick", "d2026-12-21");
    assert_eq!(done.clone().press("kids", "1.1"), done);
    let blocks = draw(&f, &Shown::default());
    assert_eq!(listed(&blocks), ["thread 1.1"]);
    assert!(!text(&blocks).contains("子"));
    assert!(pressable(&blocks).iter().all(|e| ["button", "static_select"].contains(&e["type"].as_str().unwrap())));
}

/// Threads of one name stand side by side: the time tells them apart.
#[test]
fn threads_of_one_name_are_told_apart() {
    crate::clock::set_owner_zone("Asia/Tokyo");
    let same = |ts: &str, since| Row { title: "daily check".into(), ..row(ts, State::Question, since) };
    let f = forest(
        vec![same("1.1", NOW - DAY), same("2.1", NOW - DAY - 3_600_000), same("3.1", NOW - 3 * DAY), row("4.1", State::Done, NOW), row("5.1", State::Done, NOW), row("6.1", State::Done, NOW)],
        &[("4.1", ask("1.1", false, false, None)), ("5.1", ask("2.1", false, false, None)), ("6.1", ask("3.1", false, false, None))],
    );
    let blocks = draw(&f, &by_channel());
    let list = text(&blocks);
    for time in ["12/22\u{a0}12:00", "12/22\u{a0}11:00", "12/20"] {
        assert!(list.contains(&format!("\u{2002}{time}\"")), "{time}: {list}");
    }
}

#[test]
fn a_group_has_a_page_of_its_own() {
    let f = forest((0..25).map(|i| row(&format!("{i}.1"), State::Idle, NOW - i)).collect(), &[]);
    let blocks = draw(&f, &Shown::default());
    assert!(text(&blocks).contains("残り 13 件 →"));
    let blocks = draw(&f, &Shown::default().press("group", "c"));
    assert_eq!(listed(&blocks).len(), 25);
    let back = &blocks[1]["elements"][0];
    assert_eq!((&back["text"]["text"], &back["action_id"]), (&json!("← 一覧に戻る"), &json!("home:list")));
}

/// A page drawn when there was a board: what it was showing, and its button, are the list now.
#[test]
fn the_board_that_was_is_the_list() {
    let old = Shown::of(r#"{"board":true,"kids":["1.1"]}"#);
    assert_eq!(old, Shown::default());
    assert_eq!(Shown::of(r#"{"board":true,"group":"c"}"#).press("list", ""), Shown::default());
    assert_eq!(whole_month().press("pick", "d2026-12-21").press("board", ""), Shown::default());
    let f = forest(vec![row("1.1", State::Idle, NOW)], &[]);
    let top = draw(&f, &old)[0]["elements"].as_array().unwrap().iter().take(2).map(|b| b["text"]["text"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!(top[..2], ["一覧", "カレンダー"]);
}

/// What the menu says a week, a day or the month has is what is listed when it is chosen, and the days'
/// numbers in the calendar are the same.
#[test]
fn a_day_and_a_week_list_what_the_calendar_counts() {
    crate::clock::set_owner_zone("Asia/Tokyo");
    let done: Vec<Row> = (0..70).map(|i| row(&format!("{i}.1"), State::Done, NOW - i * DAY / 3)).collect();
    let mut asked = row("100.1", State::Done, NOW);
    asked.title = "asked".into();
    let f = forest([done, vec![asked]].concat(), &[("100.1", ask("0.1", false, false, None))]);
    let scene = Scene { forest: &f, site: "https://w.slack.com", now: NOW, silent: &[], posts: none(), files: None, unsure: Default::default(), bare: Default::default() };
    let shown = whole_month();
    let blocks = draw(&f, &shown);
    let menu = pressable(&blocks).into_iter().find(|e| e["type"] == "static_select" && e["action_id"] == "home:pick").unwrap();
    let total = |s: &Shown| -> usize { crate::i18n::with(Lang::Ja, || pages(&scene, s)).iter().map(|(_, b)| listed(b).len()).sum() };
    for o in menu["option_groups"][1]["options"].as_array().unwrap() {
        let label = o["text"]["text"].as_str().unwrap();
        let n: usize = label.rsplit_once(' ').unwrap().1.trim_end_matches('件').parse().unwrap();
        let s = shown.clone().press("pick", o["value"].as_str().unwrap());
        assert_eq!(total(&s), n, "{label}");
        assert_eq!(s.press("pick", "all"), shown);
    }
    // The last day of November is in the first week of December
    for b in weeks(&blocks).into_iter().flatten() {
        let label = b["text"]["text"].as_str().unwrap();
        let s = shown.clone().press("pick", b["value"].as_str().unwrap());
        let n = label.split_once('日').unwrap().1.trim().parse::<usize>().unwrap_or(0);
        assert_eq!(total(&s), n, "{label}");
        let again = weeks(&draw(&f, &s)).into_iter().flatten().find(|e| e["text"]["text"] == label).unwrap();
        assert_eq!((&again["style"], &again["value"]), (&json!("primary"), &json!("all")), "pressed again: the whole month");
    }
}

/// The calendar opens on this week, with or without anything finished in it, and only when it is opened.
#[test]
fn the_calendar_opens_on_this_week() {
    crate::clock::set_owner_zone("Asia/Tokyo");
    let at = |day: &str| format!("{day}T00:30:00+09:00").parse::<chrono::DateTime<chrono::FixedOffset>>().unwrap().timestamp_millis() as u64;
    // A Thursday, a Monday morning, the last Sunday of a week, and both ends of a week over two months
    for (today, monday, month) in [
        ("2026-12-24", "2026-12-21", "2026年12月"),
        ("2026-12-28", "2026-12-28", "2026年12月"),
        ("2026-12-27", "2026-12-21", "2026年12月"),
        ("2026-11-30", "2026-11-30", "2026年11月"),
        ("2026-12-01", "2026-11-30", "2026年12月"),
        ("2027-01-01", "2026-12-28", "2027年1月"),
    ] {
        let (now, s) = (at(today), Shown::calendar_at(at(today)));
        assert_eq!(s.week.unwrap().to_string(), monday);
        for rows in [vec![], vec![row("1.1", State::Done, now)]] {
            let n = rows.len();
            let f = Forest::of(rows.into_iter().map(|r| (r, None)).collect(), &HashMap::new(), now);
            let scene = Scene { forest: &f, site: "https://w.slack.com", now, silent: &[], posts: none(), files: None, unsure: Default::default(), bare: Default::default() };
            let v = view(crate::i18n::with(Lang::Ja, || scene.draw(&s)), &s);
            slack_takes(&v);
            let blocks = v["blocks"].as_array().unwrap();
            assert_eq!((&blocks[1]["elements"][0]["placeholder"]["text"], listed(blocks).len()), (&json!(month), n), "{today}");
            assert!(weeks(blocks).is_empty() && !v.to_string().contains("home:weekday"), "{today}: no days until they are asked for");
            let s = s.clone().press(DAYS, SHOW);
            let v = view(crate::i18n::with(Lang::Ja, || scene.draw(&s)), &s);
            let green: Vec<Vec<Value>> = weeks(v["blocks"].as_array().unwrap()).into_iter().filter(|w| w.iter().all(|b| b["style"] == "primary")).collect();
            assert_eq!(green.len(), 1, "{today}: the week and no other");
        }
    }
    let opened = Shown::default().press("done", "");
    assert!(opened.done && opened.week.is_some() && opened.month.is_none() && !opened.days);
    let whole = opened.clone().press(DAYS, SHOW).press("pick", "all");
    assert_eq!((whole.clone().press("order", "newest"), whole.week), (whole_month(), None), "does not go back to the week by itself");
    assert_eq!(opened.press("pick", "m2026-11-01").week, None, "another month is shown whole");
}

/// The sign beside the menu brings the days and takes them away, and nothing else does: what is chosen, the
/// list and the menu are the same with and without them.
#[test]
fn the_sign_beside_the_menu_brings_the_days_and_takes_them_away() {
    crate::clock::set_owner_zone("Asia/Tokyo");
    let f = forest((0..40).map(|i| row(&format!("{i}.1"), State::Done, NOW - i * DAY / 2)).collect(), &[]);
    let sign = |s: &Shown| draw(&f, s)[1]["elements"][1].clone();
    let press = |s: &Shown| s.clone().press(pressed(sign(s)["action_id"].as_str().unwrap()).unwrap(), &chosen(&sign(s)));
    let without = Shown { week: Some(monday_of(day_of(NOW))), days: false, ..whole_month() };
    let with = press(&without);
    assert_eq!((with.days, press(&with)), (true, without.clone()));
    assert_eq!((&sign(&without)["text"]["text"], &sign(&without)["style"], &sign(&with)["style"]), (&json!("📅"), &Value::Null, &json!("primary")));
    assert_eq!((weeks(&draw(&f, &without)).len(), weeks(&draw(&f, &with)).len()), (0, 5));
    let steps = [("pick", "w2026-12-07"), ("pick", "all"), ("pick", "m2026-11-01"), ("pick", "d2026-12-21"), ("month", "2026-11-01"), ("order", BY_CHANNEL), ("order", "newest"), (ASK, ""), (FIND, "thread"), (FIND, ""), ("from", "10")];
    for (action, value) in steps {
        let (a, b) = (without.clone().press(action, value), with.clone().press(action, value));
        assert_eq!((a.days, b.days), (false, true), "{action} {value}");
        // Drawn anew by itself, it goes by what the page carries
        assert_eq!(Shown::of(&serde_json::to_string(&b).unwrap()), b);
        assert_eq!(listed(&draw(&f, &a)), listed(&draw(&f, &b)), "{action} {value}");
        assert_eq!(draw(&f, &a)[1]["elements"][0], draw(&f, &b)[1]["elements"][0]);
    }
}

/// The menu goes to the months next to the one shown and back to this one.
#[test]
fn the_menu_goes_from_month_to_month() {
    crate::clock::set_owner_zone("Asia/Tokyo");
    let f = forest(vec![row("1.1", State::Done, NOW)], &[]);
    let menu_of = |s: &Shown| {
        let blocks = draw(&f, s);
        assert_eq!(blocks.iter().filter(|b| b["type"] == "actions").count(), 3 + weeks(&blocks).len(), "{blocks:?}");
        blocks[1]["elements"][0].clone()
    };
    let lines = |s: &Shown| -> Vec<(String, String)> {
        let of = |v: &Value| v.as_str().unwrap().to_string();
        menu_of(s)["option_groups"][0]["options"].as_array().unwrap().iter().map(|o| (of(&o["text"]["text"]), of(&o["value"]))).collect()
    };
    let words = |s: &Shown| lines(s).into_iter().map(|(w, _)| w).collect::<Vec<_>>();
    let go = |s: &Shown, start: &str| s.clone().press("pick", &lines(s).into_iter().find(|(w, _)| w.starts_with(start)).unwrap().1);
    let december = whole_month();
    assert_eq!(words(&december), ["← 前の月(11月)"]);
    let november = go(&december, "←");
    assert_eq!(words(&november), ["← 前の月(10月)", "→ 次の月(今月)"]);
    let back = go(&go(&november, "←").press("pick", "w2026-10-05"), "→");
    assert_eq!((back.month, back.week), (november.month, None));
    let october = go(&november, "←");
    assert_eq!(words(&october), ["← 前の月(9月)", "→ 次の月(11月)", "今月に戻る(12月)"]);
    assert_eq!(draw(&f, &go(&october, "今月")), draw(&f, &december));
    let week = menu_of(&october.press("pick", "w2026-10-05"));
    assert_eq!((&week["option_groups"][1]["label"]["text"], &week["placeholder"]["text"]), (&json!("10月の週"), &json!("2026年10月")));
    assert!(pressable(&draw(&f, &Shown::default())).iter().all(|e| e["action_id"] != "home:pick"), "not on the list");
}

/// The buttons at the top are one row on both screens, the calendar's menu after them, so they stay where they are.
#[test]
fn the_buttons_at_the_top_stay_in_place() {
    let f = forest(vec![row("1.1", State::Done, NOW)], &[]);
    let list = Shown::default();
    let (a, b) = (draw(&f, &list), draw(&f, &whole_month()));
    let ids = |b: &Value| b["elements"].as_array().unwrap().iter().map(|e| e["action_id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!((&a[0]["type"], &b[0]["type"]), (&json!("actions"), &json!("actions")));
    assert_eq!(ids(&a[0]), ["home:list", "home:done", "home:order", "home:ask"]);
    assert_eq!((ids(&b[0]), ids(&b[1])), (ids(&a[0]), vec!["home:pick".to_string(), "home:days".to_string()]), "the month is right under them");
    assert_eq!(a[1]["type"], "header");
    // A filter takes no row of its own
    let found = |s: &Shown| draw(&f, &s.clone().press("find", "ホテルの予約の確認と変更"));
    assert_eq!((found(&list).len(), found(&whole_month()).len()), (2, b.len()), "nothing found, and that said");
    assert_eq!(found(&list)[0]["elements"][3]["text"]["text"], "「ホテルの予約…」0件 ✕");
    assert_eq!(b[2 + weeks(&b).len() + 1]["type"], "header", "the list is right under the calendar");
    // Then the days of the week, one over each column, which cannot be pressed
    assert_eq!(b[2]["elements"].as_array().unwrap().len(), weeks(&b)[0].len());
    assert!(b[2]["elements"].as_array().unwrap().iter().all(|d| d["disabled"] == true && d["action_id"].as_str().unwrap().starts_with("home:weekday")));
    assert!(weeks(&b).iter().flatten().all(|d| d["disabled"].is_null()));
}

#[test]
fn the_calendar_has_every_week_of_its_month() {
    crate::clock::set_owner_zone("Asia/Tokyo");
    let f = forest((0..12).map(|i| row(&format!("{i}.1"), State::Done, NOW - i)).collect(), &[]);
    let shown = whole_month();
    let blocks = draw(&f, &shown);
    let grid = weeks(&blocks);
    assert_eq!((grid.len(), &blocks[1]["elements"][0]["placeholder"]["text"]), (5, &json!("2026年12月")));
    let after = |s: &Shown| weeks(&draw(&f, s)).len();
    assert_eq!((after(&shown.clone().press("pick", "d2026-12-01")), after(&shown.press("pick", "w2026-12-21"))), (5, 5), "whatever is chosen");
    let words = |r: usize, d: usize| grid[r][d]["text"]["text"].as_str().unwrap().trim();
    assert_eq!((words(0, 0), words(0, 5), words(3, 2), words(3, 3)), ("30日", "5–6日", "23日 12", "24日"));
}

#[test]
fn a_day_begins_at_midnight_in_the_shown_zone() {
    crate::clock::set_owner_zone("Asia/Tokyo");
    // 14:59 and 15:00 UTC on the 20th: the 20th and the 21st in Tokyo
    assert_eq!(day_of(1_797_778_740_000).to_string(), "2026-12-20");
    assert_eq!(day_of(1_797_778_800_000).to_string(), "2026-12-21");
}

#[test]
fn what_is_shown_survives_in_the_view() {
    let s = Shown { done: true, ..Default::default() }.press("pick", "d2026-12-21");
    assert_eq!(s.day.unwrap().to_string(), "2026-12-21");
    let w = s.press("pick", "w2026-12-21");
    assert_eq!((w.day, w.week.unwrap().to_string()), (None, "2026-12-21".to_string()));
    let back = Shown::of(&serde_json::to_string(&w).unwrap());
    assert_eq!(back, w);
    assert_eq!(w.press("month", "2026-11-01").week, None);
}

#[test]
fn a_title_is_plain_words() {
    crate::i18n::with(Lang::Ja, || {
        for (raw, want) in [
            ("<@U1> <https://x.y/z|見積もり> を直して", "見積もり を直して"),
            ("*強い* &lt;b&gt;", "強い* <b>"),
            ("見て <https://claude.ai/art", "見て"),
            ("<@U1>", "(題名なし)"),
            ("a\nb", "a b"),
            ("ABC-1(https://x.y/z)の定期の確認", "ABC-1の定期の確認"),
        ] {
            assert_eq!(plain_title(raw), want, "{raw}");
        }
    });
}

#[test]
fn a_link_opens_the_thread_at_its_newest_message_that_slack_has() {
    let f = forest(vec![], &[]);
    let mut r = row("1.5", State::Idle, NOW);
    let link = |r: &Row, gone: &[&str]| {
        let posts: Posts = gone.iter().map(|ts| (("C1".to_string(), ts.to_string()), false)).collect();
        let scene = Scene { forest: &f, site: "https://w.slack.com", now: NOW, silent: &[], posts: &posts, files: None, unsure: Default::default(), bare: Default::default() };
        let link = scene.link(r);
        (link, scene.unsure.into_inner().into_iter().map(|(_, ts)| ts).collect::<Vec<_>>())
    };
    let to = |p: &str| Some(format!("https://w.slack.com/archives/C1/{p}?thread_ts=1.5&cid=C1"));
    assert_eq!(link(&r, &[]), (to("p15"), vec!["1.5".to_string()]));
    r.last_ts = Some("2.7".into());
    assert_eq!(link(&r, &[]), (to("p27"), vec!["2.7".to_string()]));
    assert_eq!(link(&r, &["2.7"]), (to("p15"), vec!["1.5".to_string()]));
    assert_eq!(link(&r, &["2.7", "1.5"]), (None, vec![]));
}

// ── through the gateway ─────────────────────────────────────────────────────

pub(super) fn fleet(name: &str) -> (Arc<Fleet>, Arc<crate::chat::fake::FakeChat>) {
    let dir = StateDir::at(std::env::temp_dir().join(format!("agentgw-home-{name}")));
    std::fs::create_dir_all(dir.path()).unwrap();
    let mut access = Access::default();
    access.owner = "U_OWNER".into();
    access.machines.insert("mac".into(), Default::default());
    access.save(&dir).unwrap();
    let api = Arc::new(crate::chat::fake::FakeChat::default());
    let (mut f, _rx) = crate::bridge::gateway::tests::a_fleet_with(dir, api.clone());
    let own = json!({"rows": [row("1.1", State::Question, NOW)]});
    Arc::get_mut(&mut f).unwrap().threads_here = Some(Arc::new(move || own.clone()));
    (f, api)
}

pub(super) fn homes(api: &crate::chat::fake::FakeChat) -> Vec<String> {
    api.calls().into_iter().filter(|c| c.starts_with("home ")).map(|h| h.replace('\u{2060}', "")).collect()
}

/// A press shows its page at once from what is known, and once more only when the machines say otherwise.
#[tokio::test]
async fn a_press_does_not_wait_for_the_machines() {
    let (mut f, api) = fleet("press");
    let titles = Arc::new(std::sync::Mutex::new("thread 1.1".to_string()));
    let (now, said) = (titles.clone(), api.clone());
    let drawn_when_read = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = drawn_when_read.clone();
    Arc::get_mut(&mut f).unwrap().threads_here = Some(Arc::new(move || {
        seen.lock().unwrap().push(homes(&said).len());
        json!({"rows": [Row { title: now.lock().unwrap().clone(), ..row("1.1", State::Question, NOW) }]})
    }));
    let old = || f.home.lock().unwrap().read_at = 1;
    f.draw_home("U_OWNER", Shown::default(), false, f.next_turn("U_OWNER")).await;
    old();
    f.draw_home("U_OWNER", Shown::default(), false, f.next_turn("U_OWNER")).await;
    assert_eq!(homes(&api).len(), 2, "nothing changed: not drawn again");
    old();
    *titles.lock().unwrap() = "renamed".into();
    f.draw_home("U_OWNER", Shown::default(), false, f.next_turn("U_OWNER")).await;
    let got = homes(&api);
    assert_eq!(got.len(), 4);
    assert!(got[2].contains("thread 1.1") && got[3].contains("renamed"));
    assert_eq!(*drawn_when_read.lock().unwrap(), [0, 2, 3], "read after the page went out");
}

#[tokio::test]
async fn only_the_owner_sees_threads() {
    let (f, api) = fleet("owner");
    f.draw_home("U_OTHER", Shown::default(), true, f.next_turn("U_OTHER")).await;
    f.draw_home("U_OWNER", Shown::default(), true, f.next_turn("U_OWNER")).await;
    let got = homes(&api);
    assert!(got[0].starts_with("home U_OTHER") && !got[0].contains("thread 1.1"), "{}", got[0]);
    assert!(got[1].starts_with("home U_OWNER") && got[1].contains("thread 1.1"), "{}", got[1]);
    // A press by someone else (a view of theirs from before) is answered the same way
    let body = json!({"user": {"id": "U_OTHER"}, "view": {"type": "home", "private_metadata": ""}});
    assert!(f.take_home_press(&json!({"action_id": "home:done", "value": ""}), &body));
    for _ in 0..100 {
        if homes(&api).len() == 3 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(!homes(&api)[2].contains("thread 1.1"));
    assert!(!f.take_home_press(&json!({"action_id": "perm:allow:1"}), &body), "someone else's button");
}

#[tokio::test]
async fn a_machine_that_is_away_is_shown_as_it_last_answered() {
    let (f, api) = fleet("away");
    let (tx, mut wire) = tokio::sync::mpsc::unbounded_channel::<String>();
    f.links.register("mac", Conn::new(tx));
    let g = f.clone();
    let shown = tokio::spawn(async move { g.draw_home("U_OWNER", Shown::default(), true, g.next_turn("U_OWNER")).await });
    let raw = wire.recv().await.unwrap();
    let Some(link::LinkFrame::ReadThreads { req_id }) = link::decode(&raw) else { panic!("{raw}") };
    let activity = json!({"rows": [row("2.1", State::Working, NOW)]});
    f.on_machine_frame("mac", link::LinkFrame::ActivityRead { req_id, activity }).await;
    shown.await.unwrap();
    assert!(homes(&api)[0].contains("thread 2.1") && !homes(&api)[0].contains("offline"), "{}", homes(&api)[0]);
    // It does not answer now
    f.draw_home("U_OWNER", Shown::default(), true, f.next_turn("U_OWNER")).await;
    let last = homes(&api).pop().unwrap();
    assert!(last.contains("thread 2.1") && last.contains("mac is offline"), "{last}");
    // The calendar says so too
    f.draw_home("U_OWNER", whole_month(), true, f.next_turn("U_OWNER")).await;
    assert!(homes(&api).pop().unwrap().contains("mac is offline"));
}

/// A row may remember a message that was deleted, or one agentgw never posted.
#[tokio::test]
async fn no_title_links_to_a_message_slack_does_not_have() {
    let (f, api) = fleet("links");
    let mut r = row("5.1", State::Idle, NOW);
    r.last_ts = Some("6.1".into());
    let mut lost = row("7.1", State::Idle, NOW);
    lost.title = "lost".into();
    f.home.lock().unwrap().answers = Some([("mac".to_string(), Answer { at: NOW, rows: vec![r, lost] })].into());
    api.no_link.lock().unwrap().push("7.1".into());
    let drawn = || async {
        f.draw_home("U_OWNER", Shown::default(), false, f.next_turn("U_OWNER")).await;
        homes(&api).pop().unwrap()
    };
    let first = drawn().await;
    assert!(first.contains("/p61?thread_ts=5.1") && !first.contains("/p71") && first.contains("lost"), "{first}");
    let asked = || api.calls().iter().filter(|c| c.starts_with("has_message")).count();
    let n = asked();
    drawn().await;
    assert_eq!(asked(), n, "known already");
    // Deleted since
    api.no_link.lock().unwrap().push("6.1".into());
    f.post_deleted(&json!({"channel": "C1", "subtype": "message_deleted", "deleted_ts": "6.1"}));
    let then = drawn().await;
    assert!(!then.contains("/p61") && then.contains("/p51?thread_ts=5.1"), "{then}");
}

/// A thread Slack has no message of is neither listed nor counted, and its channel's heading goes with it. One
/// that Slack did not say so of stays.
#[tokio::test]
async fn a_thread_with_nothing_left_in_slack_is_not_listed_or_counted() {
    let (f, api) = fleet("gone");
    let _ = std::fs::remove_file(f.dir.join(GONE));
    let on = |ts: &str, channel: &str, state| Row { channel: channel.into(), ..row(ts, state, now_ms()) };
    let rows = vec![on("7.1", "D7", State::Done), on("8.1", "C8", State::Done), on("9.1", "C9", State::Done)];
    f.home.lock().unwrap().answers = Some([("mac".to_string(), Answer { at: NOW, rows })].into());
    // Neither has its messages on record any more. Of the second, Slack does not say that nothing is left
    api.no_link.lock().unwrap().extend(["7.1".to_string(), "8.1".into()]);
    api.gone_roots.lock().unwrap().push("7.1".into());
    let drawn = async |s: Shown| {
        f.draw_home("U_OWNER", s, false, f.next_turn("U_OWNER")).await;
        homes(&api).pop().unwrap()
    };
    let list = drawn(Shown::default()).await;
    assert!(!list.contains("thread 7.1") && !list.contains("Direct message"), "{list}");
    assert!(list.contains("thread 8.1") && list.contains("thread 9.1") && list.contains("Done in the last 7 days: 2"), "{list}");
    let month = drawn(whole_month()).await;
    assert!(!month.contains("thread 7.1") && month.contains(": 2\""), "{month}");
    let asked = |ts: &str| api.calls().iter().filter(|c| c.starts_with("thread_root_gone") && c.ends_with(ts)).count();
    assert_eq!(asked("7.1"), 1, "gone is for good");
    // Another process, before it asked Slack anything
    let kept: Threads = serde_json::from_str(&std::fs::read_to_string(f.dir.join(GONE)).unwrap()).unwrap();
    assert_eq!(kept, [("D7".to_string(), "7.1".to_string())].into());
}

/// Every thread is asked about ahead of a press: the numbers on the calendar count more than a page lists.
#[tokio::test]
async fn threads_gone_from_slack_are_known_ahead_of_a_press() {
    let (f, api) = fleet("gone-ahead");
    let _ = std::fs::remove_file(f.dir.join(GONE));
    let old = row("7.1", State::Done, now_ms() - 80 * DAY);
    f.home.lock().unwrap().answers = Some([("mac".to_string(), Answer { at: NOW, rows: vec![old] })].into());
    api.no_link.lock().unwrap().push("7.1".into());
    api.gone_roots.lock().unwrap().push("7.1".into());
    f.get_ready().await;
    assert!(f.home.lock().unwrap().gone.contains(&("C1".to_string(), "7.1".to_string())));
}

/// What a thread that is gone asked for: under the thread above it, or listed itself while it is not done.
#[test]
fn a_thread_asked_for_by_one_that_is_gone_is_not_lost() {
    let rows = ["1.1", "2.1", "3.1", "4.1", "5.1", "6.1"].map(|ts| {
        let state = if ts == "3.1" || ts == "5.1" { State::Permission } else { State::Done };
        (row(ts, if ts == "1.1" { State::Idle } else { state }, NOW), None)
    });
    // 1 asked 2 (gone), which asked 3. 4 (gone) asked 5 and 6
    let asks = [("2.1", ask("1.1", true, false, None)), ("3.1", ask("2.1", true, false, None)), ("5.1", ask("4.1", true, false, None)), ("6.1", ask("4.1", true, false, None))];
    let gone: Threads = ["2.1", "4.1"].map(|t| ("C1".to_string(), t.to_string())).into();
    let f = Forest::without(&gone, rows.into(), &asks.into_iter().map(|(t, a)| (t.to_string(), a)).collect(), NOW);
    let mut top: Vec<&str> = f.roots.iter().map(|i| f.nodes[*i].row.ts.as_str()).collect();
    top.sort_unstable();
    assert_eq!(top, ["1.1", "5.1"]);
    assert_eq!(place(&f, "1.1"), (Group::Owner, Why::BelowAsks), "still says that 3 waits");
}

/// A page the library can read comes through its types: what was pressed must still be all there.
#[test]
fn a_press_survives_the_librarys_types() {
    let f = forest(
        vec![row("1.1", State::Question, NOW), row("2.1", State::Idle, NOW), row("3.1", State::Idle, NOW - 1), row("4.1", State::Idle, NOW), row("5.1", State::Done, NOW)],
        &[("2.1", ask("1.1", false, false, None)), ("4.1", ask("3.1", false, false, None))],
    );
    let through = |s: &Shown, action: Value| -> Shown {
        let mut v = view(crate::i18n::with(Lang::Ja, || Scene { forest: &f, site: "https://w.slack.com", now: NOW, silent: &[], posts: none(), files: None, unsure: Default::default(), bare: Default::default() }.draw(s)), s);
        name_blocks(&mut v, &new_name());
        // Slack sends the page back with a name for every block
        for (i, b) in v["blocks"].as_array_mut().unwrap().iter_mut().enumerate() {
            b["block_id"] = if b["block_id"].is_string() { b["block_id"].clone() } else { format!("x{i}").into() };
        }
        let find = |id: &str| v["blocks"].as_array().unwrap().iter().find(|b| b.to_string().contains(id)).unwrap()["block_id"].clone();
        let mut action = action;
        action["block_id"] = find(action["find"].as_str().unwrap());
        action["action_ts"] = "1.2".into();
        for (k, x) in [("id", json!("V1")), ("team_id", json!("T1")), ("state", json!({"values": {}})), ("hash", json!("1.a")), ("callback_id", json!("")),
            ("previous_view_id", Value::Null), ("root_view_id", json!("V1")), ("app_id", json!("A1")), ("external_id", json!("")), ("bot_id", json!("B1")),
            ("title", json!({"type": "plain_text", "text": "View Title", "emoji": true})), ("clear_on_close", json!(false)), ("notify_on_close", json!(false)), ("close", Value::Null), ("submit", Value::Null)] {
            v[k] = x;
        }
        let body = json!({"type": "block_actions", "user": {"id": "U1", "username": "u", "name": "u", "team_id": "T1"}, "api_app_id": "A1", "token": "t",
            "container": {"type": "view", "view_id": "V1"}, "trigger_id": "1.2.a", "team": {"id": "T1", "domain": "d"}, "enterprise": null,
            "is_enterprise_install": false, "view": v, "actions": [action]});
        let (action, body) = match serde_json::from_value::<slack_morphism::prelude::SlackInteractionEvent>(body.clone()) {
            Ok(slack_morphism::prelude::SlackInteractionEvent::BlockActions(ev)) => {
                (serde_json::to_value(&ev.actions.as_ref().unwrap()[0]).unwrap(), serde_json::to_value(&ev).unwrap())
            }
            _ => (body["actions"][0].clone(), body),
        };
        let view = &body["view"];
        let name = pressed(action["action_id"].as_str().unwrap()).unwrap().to_string();
        Shown::of(view["private_metadata"].as_str().unwrap()).press(&name, &chosen(&action))
    };
    let list = json!({"type": "button", "action_id": "home:list", "find": "home:list", "text": {"type": "plain_text", "text": "x"}});
    assert_eq!(through(&Shown::default(), list), Shown::default());
    crate::clock::set_owner_zone("Asia/Tokyo");
    let calendar = whole_month();
    let picked = |id: &str, v: &str| json!({"type": "static_select", "action_id": id, "find": v, "selected_option": {"text": {"type": "plain_text", "text": "x", "emoji": true}, "value": v}});
    assert_eq!(through(&calendar, picked("home:pick", "d2026-12-23")).day.unwrap().to_string(), "2026-12-23");
    assert_eq!(through(&calendar, picked("home:pick:2", "w2026-12-21")).week.unwrap().to_string(), "2026-12-21");
}

/// Draws the pages from a copy of a real state directory (`HOME_COPY`) into `HOME_OUT`, to look at them:
/// `HOME_COPY=… HOME_OUT=… cargo test --lib -- --ignored draw_a_real_home --nocapture`.
#[test]
#[ignore = "reads a copy of a real state directory"]
fn draw_a_real_home() {
    let dir = StateDir::at(std::env::var("HOME_COPY").unwrap());
    let out = std::path::PathBuf::from(std::env::var("HOME_OUT").unwrap());
    crate::clock::set_owner_zone("Asia/Tokyo");
    let book: crate::bridge::activity::ActivityRef = Arc::new(std::sync::Mutex::new(crate::bridge::activity::ActivityBook::load(&dir)));
    let t = std::time::Instant::now();
    crate::bridge::marks::backfill(&dir, &(Arc::new(crate::agent::claude::Claude::new(crate::agent::tmux::Tmux::real())) as crate::agent::AgentRef), &book);
    println!("logs read in {:?}", t.elapsed());
    let t = std::time::Instant::now();
    crate::bridge::marks::backfill_talk(&dir, &(Arc::new(crate::agent::claude::Claude::new(crate::agent::tmux::Tmux::real())) as crate::agent::AgentRef), &book);
    println!("replies read in {:?}", t.elapsed());
    let now = now_ms();
    let t = std::time::Instant::now();
    // What every machine said last, as the page itself has it. This machine's own alone counts too few
    let rows: Vec<Row> = match std::fs::read_to_string(dir.join(FILE)) {
        Ok(text) => {
            // `HOME_SELF=<machine>`: how the threads of the machine the copy is of stand is worked out anew
            let me = std::env::var("HOME_SELF").unwrap_or_default();
            let mut all: BTreeMap<String, Answer> = serde_json::from_str(&text).unwrap();
            if let Some(a) = all.get_mut(&me) {
                a.rows = serde_json::from_value(crate::bridge::threads_here(&dir, None, &book, now)["rows"].clone()).unwrap();
            }
            all.into_values().flat_map(|a| a.rows).collect()
        }
        Err(_) => {
            println!("no {FILE} in the copy: the other machines' threads are missing");
            serde_json::from_value(crate::bridge::threads_here(&dir, None, &book, now)["rows"].clone()).unwrap()
        }
    };
    // The copy may be of a version that did not say when a thread was last written in
    let here: Vec<Row> = serde_json::from_value(crate::bridge::threads_here(&dir, None, &book, now)["rows"].clone()).unwrap();
    let here: HashMap<_, _> = here.into_iter().map(|r| ((r.channel, r.ts), r.talked)).collect();
    let rows: Vec<Row> = rows.into_iter().map(|r| Row { talked: here.get(&(r.channel.clone(), r.ts.clone())).copied().flatten().or(r.talked), ..r }).collect();
    let asks = crate::bridge::state::Threads::load(&dir).asked();
    let gone: Threads = std::fs::read_to_string(dir.join(GONE)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    let f = Forest::without(&gone, rows.into_iter().map(|r| (r, None)).collect(), &asks, now);
    println!("{} threads, {} at the top, in {:?}", f.nodes.len(), f.roots.len(), t.elapsed());
    for g in Group::ALL {
        println!("{g:?}: {}", f.roots.iter().filter(|i| f.nodes[**i].group == g).count());
    }
    for i in f.roots.iter().filter(|i| matches!(f.nodes[**i].group, Group::Owner | Group::Working)) {
        let n = &f.nodes[*i];
        println!("{:?} {} {} {} | {:?} | {}", n.group, n.row.channel, n.row.ts, time_words(n.row.since, now), n.why, plain_title(&n.row.title));
    }
    let titles: Vec<_> = f.nodes.iter().map(|n| plain_title(&n.row.title)).map(|t| (link_words(&t), t)).collect();
    std::fs::write(out.join("titles.json"), serde_json::to_string(&titles).unwrap()).unwrap();
    let site = std::env::var("HOME_SITE").unwrap_or_else(|_| "https://w.slack.com".into());
    let files: Option<Files> = std::fs::read_to_string(dir.join("home-files.json")).ok().map(|s| Files { folders: files::folders_of(&s).unwrap(), at: now, trouble: None });
    let scene = Scene { forest: &f, site: &site, now, silent: &[], posts: none(), files: files.as_ref(), unsure: Default::default(), bare: Default::default() };
    let lang = if std::env::var("HOME_LANG").is_ok_and(|l| l == "en") { Lang::En } else { Lang::Ja };
    let list = Shown::default();
    let on_files = Shown::default().press("files", "");
    let done = whole_month();
    for (name, s) in [
        ("list", by_channel()),
        ("newest", list.clone()),
        ("newest-check", list.clone().press("group", "c")),
        ("found", list.clone().press("find", "ops-2")),
        ("found-channel", by_channel().press("find", "ops-2")),
        ("nothing", list.clone().press("find", "zzz")),
        ("found-long", list.clone().press("find", "ホームの一覧に最新のやり取り順の表示を足す")),
        ("done-long", Shown::calendar_at(now).press("find", "ホームの一覧に最新のやり取り順の表示を足す")),
        ("asking", list.clone().press(ASK, "")),
        ("asking-found", Shown { asking: true, ..list.clone().press("find", "ops-2") }),
        ("asking-done", Shown::calendar_at(now).press(ASK, "")),
        ("asking-done-found", Shown { asking: true, ..Shown::calendar_at(now).press("find", "ops-2") }),
        ("asking-channel", list.clone().press("order", BY_CHANNEL).press(ASK, "")),
        ("check", list.press("group", "c")),
        ("done", done.clone()),
        ("opened", Shown::calendar_at(now)),
        ("opened-days", Shown::calendar_at(now).press(DAYS, SHOW)),
        ("day", done.clone().press("pick", "d2026-12-21")),
        ("week", done.clone().press("pick", "w2026-12-21")),
        ("opened-found", Shown::calendar_at(now).press(DAYS, SHOW).press("find", "ops-2")),
        ("opened-channel", Shown::calendar_at(now).press(DAYS, SHOW).press("order", BY_CHANNEL)),
        ("month-found", Shown { week: None, days: true, ..Shown::calendar_at(now) }.press("find", "vpn")),
        ("day-found", Shown { week: None, day: Some(day_of(now) - Days::new(2)), days: true, ..Shown::calendar_at(now) }.press("find", "vpn")),
        ("week-found", Shown::calendar_at(now).press(DAYS, SHOW).press("find", "vpn")),
        ("files", on_files.clone()),
        ("files-folder", on_files.clone().press("folder", "reports")),
        ("files-found", on_files.clone().press("find", "2026-12-2")),
        ("files-asking", on_files.clone().press(ASK, "")),
        ("before", done.press("month", "2026-11-01")),
    ] {
        let blocks = crate::i18n::with(lang, || scene.draw(&s));
        let v = view(blocks, &s);
        println!("{name}: {} blocks, {} bytes", v["blocks"].as_array().unwrap().len(), v.to_string().len());
        std::fs::write(out.join(format!("{name}.json")), serde_json::to_string_pretty(&v).unwrap()).unwrap();
    }
    // Every page of every screen, for Slack to say whether it takes them
    let all = out.join("all");
    let _ = std::fs::remove_dir_all(&all);
    std::fs::create_dir_all(&all).unwrap();
    let mut screens = vec![Shown::default()];
    screens.extend(Group::ALL.iter().map(|g| Shown::default().press("group", g.code())));
    screens.extend(screens.clone().iter().map(|s| s.clone().press("order", BY_CHANNEL)));
    screens.extend(screens.clone().iter().flat_map(|s| ["ops", "zzz"].map(|w| s.clone().press("find", w))));
    let mut months: Vec<NaiveDate> = f.finished().iter().map(|(d, _)| first_of(*d)).collect();
    months.dedup();
    let months: Vec<Shown> = months.iter().map(|m| whole_month().press("month", &m.to_string())).collect();
    screens.extend(months.iter().map(|s| s.clone().press("order", BY_CHANNEL)));
    screens.extend(months.iter().flat_map(|s| ["ops", "zzz"].map(|w| s.clone().press("find", w))));
    screens.extend(months);
    screens.extend([on_files.clone(), on_files.clone().press("folder", "reports"), on_files.clone().press("find", "2026"), on_files.press("find", "zzz")]);
    let mut n = 0;
    for s in screens {
        for (s, blocks) in crate::i18n::with(lang, || pages(&scene, &s)) {
            std::fs::write(all.join(format!("{n:03}.json")), view(blocks, &s).to_string()).unwrap();
            n += 1;
        }
    }
    println!("{n} pages in all");
}

/// The same blank at both sides, and one width for the whole column but for a pixel or two.
#[test]
fn a_weekends_words_are_in_the_middle() {
    let words = ["12–13日 16", "5–6日 14", "19–20日 9", "5–6日 9", "26–27日", "2–3日", "31–1日", "土日"];
    let pixels = |s: &str| -> f64 {
        s.chars().map(|c| if c.is_ascii_digit() || "–\u{2007}".contains(c) { 8.7 } else if " \u{a0}".contains(c) { 3.65 } else { 15.0 }).sum()
    };
    crate::i18n::with(crate::i18n::Lang::Ja, || {
        for w in words {
            let padded = in_the_middle(w);
            let sides: Vec<&str> = padded.split(w).collect();
            assert_eq!(sides[0], sides[1], "{w}");
            assert!((pixels(&padded) - pixels(words[0])).abs() < 1.5, "{w}: {}", pixels(&padded));
        }
    });
}

/// Whatever the pages can say, they say it in English to who writes in English: only titles stay as they are.
#[test]
fn the_english_pages_have_no_japanese_in_them() {
    crate::clock::set_owner_zone("Asia/Tokyo");
    let states = [State::Question, State::Permission, State::Choice, State::Idle, State::Ended, State::Working, State::Failed, State::Done];
    let mut rows: Vec<Row> = (0..160).map(|i| row(&format!("{i}.1"), states[i % 8], NOW - i as u64 * DAY / 3)).collect();
    rows.push(Row { title: String::new(), ..row("900.1", State::Idle, NOW) });
    rows.push(Row { channel: "D1".into(), ..row("901.1", State::Idle, NOW - 400 * DAY) });
    let f = forest(rows, &[]);
    let silent = [("pve".to_string(), 0), ("nucbox".to_string(), NOW - DAY)];
    let scene = Scene { forest: &f, site: "https://w.slack.com", now: NOW, silent: &silent, posts: none(), files: None, unsure: Default::default(), bare: Default::default() };
    let mut pages = vec![Shown::default(), whole_month(), Shown::calendar_at(NOW), Shown::calendar_at(NOW).press(DAYS, SHOW)];
    pages.extend(["o", "c", "w", "d"].map(|g| Shown::default().press("group", g)));
    pages.extend(pages.clone().iter().filter(|s| !s.done).flat_map(|s| [s.clone().press("order", BY_CHANNEL), s.clone().press("find", "thread"), s.clone().press("find", "nowhere")]));
    pages.extend(["d2026-12-21", "d2026-12-19", "w2026-11-30", "m2026-11-01", "m2026-02-01"].map(|p| whole_month().press("pick", p)));
    let japanese = |s: &str| s.chars().any(|c| matches!(c, '\u{3000}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}' | '\u{ff00}'..='\u{ffef}'));
    crate::i18n::with(Lang::En, || {
        for s in &pages {
            let v = view(scene.draw(s), s);
            slack_takes(&v);
            assert!(!japanese(&v.to_string()), "{v}");
        }
        for why in [Why::Permission, Why::Choice, Why::Failed, Why::Ended, Why::BelowAsks, Why::Answered, Why::AskedBack] {
            assert!(!japanese(&why.text().unwrap()), "{why:?}");
        }
        let week = |d: &str| week_words(d.parse().unwrap());
        assert_eq!([week("2026-12-21"), week("2026-11-30"), week("2026-12-28")], ["Dec 21–27", "Nov 30–Dec 6", "Dec 28–Jan 3"]);
    });
}

/// The Home speaks the language its Owner last wrote in; requests between agents, and other people, do not
/// change it.
#[tokio::test]
async fn the_home_is_in_the_language_the_owner_last_wrote_in() {
    use crate::bridge::thread_lang::{note, note_person};
    let (f, api) = fleet("language");
    let drawn = async || {
        f.draw_home("U_OWNER", Shown::default(), true, f.next_turn("U_OWNER")).await;
        homes(&api).last().unwrap().contains("Waiting for you")
    };
    let later = async || tokio::time::sleep(std::time::Duration::from_millis(3)).await;
    note_person("C1", "1.1", Some("U_OWNER"), "ok, lets try english then");
    later().await;
    note("C2", "2.1", "これを調べてください");
    note_person("C3", "3.1", Some("U_OTHER"), "日本語で書きます");
    assert!(drawn().await, "a request and someone else in Japanese leave it in English");
    later().await;
    note_person("C1", "1.1", Some("U_OWNER"), "日本語に戻してみる");
    later().await;
    note("C2", "2.1", "Please look into this one for me");
    assert!(!drawn().await, "and the other way round");
}

/// A page left open follows the threads with nobody pressing anything, and stays the page it was.
#[tokio::test]
async fn an_open_page_follows_the_threads() {
    let (f, api) = fleet("follows");
    tokio::spawn(f.clone().keep_home_current());
    let count = |n: usize| {
        let api = api.clone();
        async move {
            for _ in 0..200 {
                if homes(&api).len() >= n {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            homes(&api)
        }
    };
    let says = |rows: Vec<Row>| f.threads_changed("mac", &json!({"rows": rows}));
    let names = |page: &str| -> Vec<String> {
        page.split("\"block_id\":\"").skip(1).map(|s| s.split('"').next().unwrap().to_string()).collect()
    };
    let shown = Shown { by_channel: true, find: Some("thread".into()), ..Default::default() };
    f.draw_home("U_OWNER", shown, true, f.next_turn("U_OWNER")).await;
    says(vec![row("2.1", State::Idle, NOW)]);
    let got = count(2).await;
    assert!(got[1].contains("thread 2.1") && !got[0].contains("thread 2.1"), "{}", got[1]);
    // The same names, or an open menu would close
    assert!(!names(&got[0]).is_empty() && names(&got[1]).starts_with(&names(&got[0])[..2]), "{got:?}");
    // What was chosen is kept
    assert!(got[1].contains("by_channel") && got[1].contains("✕"), "{}", got[1]);
    // `done` moves the thread
    says(vec![row("2.1", State::Done, now_ms())]);
    assert!(count(3).await.len() == 3);
    // The same again, or what the page does not show, draws nothing
    says(vec![row("2.1", State::Done, now_ms() - 1)]);
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    assert_eq!(homes(&api).len(), 3);
    // A press on its way is not drawn over
    f.next_turn("U_OWNER");
    says(vec![row("2.1", State::Idle, NOW), row("3.1", State::Idle, NOW)]);
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    assert_eq!(homes(&api).len(), 3);
    // After a restart the page goes on as it was
    let (mut g, api) = crate::bridge::gateway::tests::a_fleet_with(f.dir.clone(), api.clone());
    Arc::get_mut(&mut g).unwrap().threads_here = f.threads_here.clone();
    tokio::spawn(g.clone().keep_home_current());
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let _ = api;
    g.read_threads(true).await;
    g.threads_changed("mac", &json!({"rows": [row("2.1", State::Idle, NOW), row("4.1", State::Idle, NOW)]}));
    let got = count(4).await;
    assert!(got[3].contains("thread 4.1") && got[3].contains("by_channel"), "{}", got[3]);
    assert_eq!(names(&got[3])[0], names(&got[0])[0]);
}

/// The calendar's list goes newest first or by channel, and its numbers are those of the filtered threads.
#[test]
fn the_calendar_is_ordered_and_filtered_too() {
    let titled = |ts: &str, title: &str, channel: &str| Row { title: title.into(), channel: channel.into(), ..row(ts, State::Done, NOW) };
    let f = forest(vec![titled("1.1", "hotel one", "C1"), titled("2.1", "train", "C2"), titled("3.1", "Hotel two", "C2")], &[]);
    let text = |s: &Shown| Value::Array(draw(&f, s)).to_string();
    let all = text(&whole_month());
    assert!(all.contains("完了 3件") && all.contains(r#""channel_id":"C2""#) && !all.contains("*<#C2>*"), "{all}");
    let grouped = text(&Shown { by_channel: true, ..whole_month() });
    assert!(grouped.contains("*<#C2>*"), "{grouped}");
    let found = text(&Shown { find: Some("hotel".into()), ..whole_month() });
    assert!(found.contains("完了 2件") && !found.contains("train"), "{found}");
    let day = day_of(NOW).day();
    assert!(found.contains(&format!("{day}日 2")) || found.contains("日 2 "), "{found}");
}

/// Filtered, the color is on the days with a thread found, and the chosen ones are in brackets.
#[test]
fn a_filtered_calendar_colors_the_days_with_threads_found() {
    let titled = |ts: &str, title: &str, at: u64| Row { title: title.into(), ..row(ts, State::Done, at) };
    let other = NOW - 7 * 86_400_000;
    let f = forest(vec![titled("1.1", "hotel", NOW), titled("2.1", "train", other)], &[]);
    let days = |s: &Shown| -> Vec<(String, bool)> {
        let blocks = draw(&f, s);
        let all = blocks.iter().filter_map(|b| b["elements"].as_array()).flatten();
        let days = all.filter(|b| b["type"] == "button" && b["value"].as_str().is_some_and(|v| v.starts_with('d') || v == "all"));
        days.map(|b| (b["text"]["text"].as_str().unwrap().trim_matches(['\u{2007}', '\u{a0}']).to_string(), b["style"] == "primary")).collect()
    };
    let colored = |s: &Shown| days(s).into_iter().filter(|(_, c)| *c).map(|(w, _)| w).collect::<Vec<_>>();
    let find = Some("hotel".to_string());
    let month = Shown { find: find.clone(), ..whole_month() };
    assert!(matches!(&colored(&month)[..], [one] if one.ends_with("日 1")), "{:?}", days(&month));
    // The chosen day has none: it is in brackets, and the color stays where the thread is
    let there = Shown { day: Some(day_of(other)), ..month.clone() };
    assert_eq!(colored(&there), colored(&month));
    let marked = |s: &Shown| days(s).into_iter().filter(|(w, _)| w.starts_with('[') && w.ends_with(']')).count();
    assert_eq!((marked(&month), marked(&there)), (0, 1));
    assert_eq!(marked(&Shown { week: Some(monday_of(day_of(NOW))), ..month.clone() }), 6);
    // Not filtered, the color says what is chosen, as before
    assert_eq!(colored(&Shown { find: None, ..there.clone() }).len(), 1);
    assert_eq!(marked(&Shown { find: None, ..there }), 0);
}

/// `done` in a thread of another machine, all the way: its records, the frame as it goes over the link, the page.
#[tokio::test]
async fn done_on_another_machine_moves_the_thread_on_the_open_page() {
    let (f, api) = fleet("done-far");
    tokio::spawn(f.clone().keep_home_current());
    let dir = StateDir::at(f.dir.path().join("far"));
    std::fs::create_dir_all(dir.path()).unwrap();
    std::fs::write(dir.join("threads.json"), json!({"5.1": {"channel_id": "C1", "session_id": "a", "title": "far away"}}).to_string()).unwrap();
    let book: crate::bridge::activity::ActivityRef = Arc::new(std::sync::Mutex::new(crate::bridge::activity::ActivityBook::load(&dir)));
    let agent: crate::agent::AgentRef = Arc::new(crate::agent::fake::FakeAgent::default());
    let (up, mut wire) = tokio::sync::mpsc::unbounded_channel();
    f.draw_home("U_OWNER", Shown::default(), true, f.next_turn("U_OWNER")).await;
    tokio::spawn(crate::bridge::tell_threads(dir, agent, book.clone(), up));
    let g = f.clone();
    tokio::spawn(async move {
        while let Some(frame) = wire.recv().await {
            let sent = serde_json::to_string(&frame).unwrap();
            g.on_machine_frame("mac", link::decode(&sent).unwrap()).await;
        }
    });
    let until = |shown: fn(&str) -> bool| {
        let api = api.clone();
        async move {
            let start = std::time::Instant::now();
            while !shown(homes(&api).last().unwrap()) {
                assert!(start.elapsed().as_secs() < 10, "{}", homes(&api).last().unwrap());
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            start.elapsed()
        }
    };
    until(|p| p.contains("far away") && p.contains("7 days: 0")).await;
    book.lock().unwrap().marks.ended(&crate::chat::ThreadKey::new("C1", "5.1"), true, now_ms());
    let took = until(|p| p.contains("far away") && p.contains("7 days: 1")).await;
    println!("on the page {} ms after done", took.as_millis());
    assert!(took.as_millis() < 3_000, "{took:?}");
}

/// The page does not wait for the threads below to be closed.
#[tokio::test]
async fn a_thread_that_ends_is_shown_so_before_the_threads_below_are_closed() {
    let (f, api) = fleet("ends");
    f.draw_home("U_OWNER", Shown::default(), true, f.next_turn("U_OWNER")).await;
    f.threads_changed("mac", &json!({"rows": [row("8.1", State::Idle, now_ms()), row("9.1", State::Idle, now_ms())]}));
    f.thread_ended("C1", "8.1", true);
    f.thread_ended("C1", "9.1", false);
    f.thread_ended("C1", "not known", true);
    assert!(f.draw_changes().await);
    let page = homes(&api).pop().unwrap();
    assert!(page.contains("7 days: 1") && page.contains("your check: 1"), "{page}");
}

#[test]
fn the_log_tells_a_press_on_an_older_page_from_one_on_the_open_page() {
    assert_eq!(pressed_on(Some("9-1"), Some("9-1")), ", on the open page 9-1");
    assert_eq!(pressed_on(Some("8-1"), Some("9-1")), ", on page 8-1 while 9-1 is open");
    assert_eq!(pressed_on(Some("8-1"), None), ", on page 8-1 while none is open");
    assert_eq!(pressed_on(None, Some("9-1")), "");
}

/// The four ways differ only in when the page is drawn and what its blocks are named.
#[tokio::test]
async fn the_trial_answers_a_press_in_four_ways() {
    let (f, api) = fleet("trial");
    f.draw_home("U_OWNER", Shown::default(), false, f.next_turn("U_OWNER")).await;
    assert!(!homes(&api).pop().unwrap().contains("home:trial"), "only while the file is there");
    std::fs::write(f.dir.join(TRIAL), "").unwrap();
    f.draw_home("U_OWNER", Shown::default(), false, f.next_turn("U_OWNER")).await;
    assert!(homes(&api).pop().unwrap().contains("home:trial:4"));
    let name = || f.home.lock().unwrap().page.clone().unwrap().name;
    let (drawn, first) = (homes(&api).len(), name());
    f.try_press("U_OWNER", "1".into()).await;
    assert_eq!((homes(&api).len(), name()), (drawn, first.clone()));
    f.try_press("U_OWNER", "2".into()).await;
    assert_eq!((homes(&api).len(), name()), (drawn + 1, first.clone()));
    f.try_press("U_OWNER", "4".into()).await;
    let fourth = name();
    assert!(homes(&api).len() == drawn + 2 && fourth != first);
    let start = std::time::Instant::now();
    f.try_press("U_OWNER", "3".into()).await;
    assert!(start.elapsed().as_secs() >= 3 && name() != fourth);
    let body = json!({"user": {"id": "U_OWNER"}, "view": {"type": "home"}});
    assert!(f.take_home_press(&json!({"block_id": "5-1-0", "action_id": "home:trial:1", "value": "1"}), &body));
}
