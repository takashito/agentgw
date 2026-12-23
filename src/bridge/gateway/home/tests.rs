use super::*;
use crate::i18n::Lang;

const DAY: u64 = 86_400_000;
/// 2026-12-23 03:00 UTC.
const NOW: u64 = 1_797_994_800_000;

fn row(ts: &str, state: State, since: u64) -> Row {
    Row { channel: "C1".into(), ts: ts.into(), title: format!("thread {ts}"), last_ts: None, state, asked_by: None, since }
}

fn ask(parent: &str, open: bool, outstanding: bool, last_kind: Option<&str>) -> (String, AskedFrom) {
    let state = if open { "approved" } else { "ended" };
    let a = json!({"channel": "C1", "thread_ts": parent, "state": state, "outstanding": outstanding, "last_kind": last_kind});
    ("C1".into(), serde_json::from_value(a).unwrap())
}

fn forest(rows: Vec<Row>, asks: &[(&str, (String, AskedFrom))]) -> Forest {
    Forest::of(rows.into_iter().map(|r| (r, None)).collect(), &asks.iter().map(|(t, a)| (t.to_string(), a.clone())).collect(), NOW)
}

fn draw(f: &Forest, s: &Shown) -> Vec<Value> {
    let scene = Scene { forest: f, site: "https://w.slack.com", now: NOW, read_at: NOW, silent: &[] };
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
        }
        // It shows an emoji there as `:its_name:`
        if v["type"] == "container" {
            assert!(v["title"].is_null(), "a container needs a rich_text_title");
        }
        if v["type"] == "layout" {
            assert!((1..=5).contains(&v["rows"].as_array().unwrap().len()));
        }
        if v["type"] == "checkboxes" {
            let options = v["options"].as_array().unwrap();
            assert!((1..=BOXES).contains(&options.len()));
            assert!(options.iter().all(|o| o["text"]["text"].as_str().unwrap().chars().count() <= BOX_MAX), "{v}");
            assert!(v["initial_options"].as_array().is_none_or(|i| !i.is_empty() && i.iter().all(|o| options.contains(o))));
        }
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

/// The threads at the top of the lists, in order (those below another are left out): the title as it is
/// shown, whether it has a box, and whether that is checked.
fn lines(blocks: &[Value]) -> Vec<(String, bool, bool)> {
    let mut out = Vec::new();
    for e in blocks.iter().flat_map(|b| b["elements"].as_array().into_iter().flatten()) {
        for o in e["options"].as_array().into_iter().flatten().filter(|_| e["type"] == "checkboxes") {
            let title = o["text"]["text"].as_str().unwrap().split_once('|').unwrap().1.split_once('>').unwrap().0;
            out.push((title.to_string(), true, e["initial_options"].as_array().is_some_and(|i| i.contains(o))));
        }
        for l in e["elements"].as_array().into_iter().flatten().filter(|_| e["type"] == "rich_text_list") {
            out.push((l["elements"][0]["text"].as_str().unwrap().to_string(), false, false));
        }
    }
    out
}

fn listed(blocks: &[Value]) -> Vec<String> {
    lines(blocks).into_iter().map(|(t, ..)| t).collect()
}

fn opened(ts: &str) -> Shown {
    Shown { open: vec![ts.into()], ..Default::default() }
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
    serde_json::to_string(blocks).unwrap()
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

    let closed = draw(&f, &Shown::default());
    assert!(lines(&closed).contains(&("thread 1.1".into(), true, false)) && !text(&closed).contains("thread 3.1"));
    let open = draw(&f, &opened("1.1"));
    let t = text(&open);
    assert!(lines(&open).contains(&("thread 1.1".into(), true, true)));
    assert!(t.contains("┗ 🟡 ") && t.contains("https://w.slack.com/archives/C1/p21"), "{t}");
    assert!(t.contains("\u{2003}┗ 🔵 ") && t.contains("https://w.slack.com/archives/C1/p31"), "a grandchild, one step in: {t}");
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

#[test]
fn threads_that_asked_each_other_are_still_shown() {
    let f = forest(
        vec![row("1.1", State::Idle, NOW), row("2.1", State::Idle, NOW), row("3.1", State::Idle, NOW)],
        &[("1.1", ask("2.1", true, false, None)), ("2.1", ask("1.1", true, false, None)), ("3.1", ask("2.1", true, false, None))],
    );
    let mut seen: Vec<usize> = f.roots.clone();
    seen.extend(f.roots.iter().flat_map(|r| f.below(*r).into_iter().map(|(_, k)| k)));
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

/// Every thread can be reached by the buttons, however many there are and with all of them opened.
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
    let all: Vec<String> = f.roots.iter().map(|i| f.nodes[*i].row.ts.clone()).collect();
    for open in [vec![], all[..OPEN_MAX].to_vec()] {
        draw(&f, &Shown { open: open.clone(), ..Default::default() });
        let scene = Scene { forest: &f, site: "https://w.slack.com", now: NOW, read_at: NOW, silent: &[] };
        crate::i18n::with(Lang::Ja, || {
            for g in Group::ALL {
                let s = Shown { open: open.clone(), ..Default::default() }.press("group", g.code());
                let mut seen: Vec<String> = pages(&scene, &s).iter().flat_map(|(_, b)| listed(b)).collect();
                let want = f.roots_in(g, NOW).len();
                assert_eq!(seen.len(), want, "{g:?}");
                seen.sort();
                seen.dedup();
                assert_eq!(seen.len(), want, "{g:?}: each once");
            }
            pages(&scene, &Shown { open: open.clone(), ..Default::default() }.press("done", ""));
        });
    }
}

#[test]
fn a_press_is_known_by_its_button() {
    assert_eq!(pressed("home:from"), Some("from"));
    assert_eq!(pressed("home:from:2"), Some("from"));
    assert_eq!(pressed("perm:allow:1"), None);
}

/// Channel by channel, the channel with the newest thread first; the button is left of the title, and
/// what the heading says is not said again.
#[test]
fn a_list_goes_by_channel() {
    let on = |ts: &str, ch: &str, state, since| Row { channel: ch.into(), ..row(ts, state, since) };
    let f = forest(
        vec![on("1.1", "C1", State::Question, NOW - 1), on("2.1", "C2", State::Question, NOW - 2), on("3.1", "C1", State::Permission, NOW - 3), on("4.1", "C1", State::Idle, NOW)],
        &[("4.1", ask("1.1", false, false, None))],
    );
    let blocks = draw(&f, &Shown::default());
    assert_eq!(listed(&blocks), ["thread 1.1", "thread 3.1", "thread 2.1"]);
    let kinds: Vec<&str> = blocks[2..8].iter().map(|b| b["type"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["header", "section", "actions", "rich_text", "section", "rich_text"]);
    assert_eq!((&blocks[3]["text"]["text"], &blocks[6]["text"]["text"]), (&json!("*<#C1>*  2件"), &json!("*<#C2>*  1件")));
    assert_eq!(lines(&blocks[4..6]), [("thread 1.1".into(), true, false), ("thread 3.1".into(), false, false)]);
    let at = short_time(NOW - 1, NOW);
    assert!(text(&blocks[4..5]).contains(&format!("|thread 1.1>\u{2002}{at}\"")), "{}", text(&blocks[4..5]));
    assert!(text(&blocks[5..6]).contains("・許可待ち"));
    let open = draw(&f, &opened("1.1"));
    assert!(lines(&open)[0].2 && text(&open[5..6]).contains("|thread 4.1>"), "right under it: {open:?}");
}

/// A line with a box is short: the title gives way, never the link or the time.
#[test]
fn a_long_title_is_cut_to_what_slack_takes() {
    let mut top = row("1797985598.596359", State::Permission, NOW - 40 * DAY);
    (top.title, top.last_ts, top.channel) = ("あ&".repeat(40), Some("1798031124.386689".into()), "C0CN085G4VA".into());
    let mut a = ask("1797985598.596359", true, false, None);
    a.1.channel = "C0CN085G4VA".into();
    let f = forest(vec![top, row("2.1", State::Idle, NOW)], &[("2.1", a)]);
    let blocks = draw(&f, &Shown::default());
    let o = blocks.iter().find_map(|b| b["elements"][0]["options"].as_array()).unwrap()[0].clone();
    let t = o["text"]["text"].as_str().unwrap();
    assert!(t.contains("thread_ts=1797985598.596359|"), "{t}");
    assert!(t.contains("…>\u{2002}11/13") && t.chars().count() > 140, "{t}");
    assert_eq!(o["description"]["text"], "許可待ち");
}

/// Two boxes pressed in a row may both come from the page as it was before the first.
#[tokio::test]
async fn a_second_press_on_the_same_page_goes_on_from_the_first() {
    let (f, api) = fleet("twice");
    let group = |id: &str, all: &[&str]| json!({"type": "actions", "block_id": id, "elements": [{"type": "checkboxes", "action_id": "home:open", "options": all.iter().map(|v| json!({"value": v})).collect::<Vec<_>>()}]});
    let press = |block: &str, on: &[&str]| json!({"block_id": block, "action_id": "home:open", "selected_options": on.iter().map(|v| json!({"value": v})).collect::<Vec<_>>()});
    let body = |page: &str| json!({"user": {"id": "U_OWNER"}, "view": {"type": "home", "private_metadata": "{\"open\":[\"1\",\"9\"]}", "blocks": [group(&format!("{page}-1"), &["1", "2"]), group(&format!("{page}-2"), &["3"])]}});
    let left = || f.home.lock().unwrap().left.clone().unwrap().1.open;
    f.take_home_press(&press("5-1-1", &["1", "2"]), &body("5-1"));
    assert_eq!(left(), ["1", "9", "2"]);
    f.take_home_press(&press("5-1-2", &["3"]), &body("5-1"));
    assert_eq!(left(), ["1", "9", "2", "3"]);
    f.take_home_press(&press("5-1-1", &[]), &body("5-1"));
    assert_eq!(left(), ["9", "3"], "pressed again: closed");
    f.take_home_press(&press("5-2-2", &["3"]), &body("5-2"));
    assert_eq!(left(), ["1", "9", "3"], "a page drawn since says itself what is open");
    // Only what was asked for last is drawn at the end
    let last = json!({"block_id": "5-2-0", "action_id": "home:done"});
    f.take_home_press(&last, &body("5-2"));
    for _ in 0..200 {
        if homes(&api).last().is_some_and(|h| h.contains("\\\"done\\\":true") || h.contains("\"done\":true")) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("{:?}", homes(&api).last());
}

#[test]
fn the_board_has_a_frame_for_each_group() {
    let rows = (0..25).map(|i| row(&format!("{i}.1"), State::Idle, NOW - i)).chain([row("50.1", State::Working, NOW), row("60.1", State::Done, NOW)]);
    let f = forest(rows.collect(), &[("60.1", ask("0.1", false, false, None))]);
    let s = Shown::default().press("board", "");
    let blocks = draw(&f, &s);
    let board = blocks.iter().find(|b| b["type"] == "layout").unwrap();
    let frames: Vec<usize> = board["rows"].as_array().unwrap().iter().map(|r| r["items"].as_array().unwrap().len()).collect();
    assert_eq!(frames, [2, 2]);
    let t = text(&blocks);
    assert!(t.contains("🟡 確認待ち 25件") && t.contains("✅ 完了(最近7日) 0件"), "{t}");
    assert!(t.contains("\u{2060}・\u{2060}子\u{a0}1\u{2060}件") && t.contains("thread 5.1") && !t.contains("thread 6.1"), "{t}");
    assert!(!blocks.iter().any(|b| b["type"] == "table"), "a link in a table opens the table");
    // The rest of one group, and the way back to where it was opened from
    assert!(t.contains("残り 19 件 →"));
    let rest = s.press("group", "c");
    let blocks = draw(&f, &rest);
    assert_eq!(listed(&blocks).len(), 25);
    let back = |b: &[Value]| b[2]["elements"][0].clone();
    assert_eq!((&back(&blocks)["text"]["text"], &back(&blocks)["action_id"]), (&json!("← カンバンに戻る"), &json!("home:board")));
    assert_eq!(rest.press("board", ""), Shown::default().press("board", ""));
    let from_list = draw(&f, &Shown::default().press("group", "c"));
    assert_eq!((&back(&from_list)["text"]["text"], &back(&from_list)["action_id"]), (&json!("← 一覧に戻る"), &json!("home:list")));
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
    let scene = Scene { forest: &f, site: "https://w.slack.com", now: NOW, read_at: NOW, silent: &[] };
    let shown = Shown::default().press("done", "");
    let blocks = draw(&f, &shown);
    let elements = |b: &[Value]| -> Vec<Value> { b.iter().filter(|b| b["type"] == "actions").flat_map(|b| b["elements"].as_array().unwrap().clone()).collect() };
    let menu = elements(&blocks).into_iter().find(|e| e["type"] == "static_select").unwrap();
    assert!(menu["initial_option"].is_null());
    let total = |s: &Shown| -> usize { crate::i18n::with(Lang::Ja, || pages(&scene, s)).iter().map(|(_, b)| listed(b).len()).sum() };
    for o in menu["options"].as_array().unwrap() {
        let label = o["text"]["text"].as_str().unwrap();
        let n: usize = label.rsplit_once(' ').unwrap().1.trim_end_matches('件').parse().unwrap();
        let s = shown.clone().press("pick", o["value"].as_str().unwrap());
        assert_eq!(total(&s), n, "{label}");
        assert_eq!(s.press("pick", "all"), shown);
    }
    let days: Vec<Value> = elements(&blocks).into_iter().filter(|e| e["value"].as_str().is_some_and(|v| v.starts_with('d'))).collect();
    // The last day of November is in the first week of December
    assert_eq!(days.len(), 24);
    for b in days {
        let label = b["text"]["text"].as_str().unwrap();
        let s = shown.clone().press("pick", b["value"].as_str().unwrap());
        assert_eq!(total(&s), label.split_once("日 ").unwrap().1.parse::<usize>().unwrap(), "{label}");
        let again = elements(&draw(&f, &s)).into_iter().find(|e| e["text"]["text"] == label).unwrap();
        assert_eq!((&again["style"], &again["value"]), (&json!("primary"), &json!("all")), "pressed again: the whole month");
    }
}

#[test]
fn the_calendar_has_seven_buttons_a_week() {
    crate::clock::set_owner_zone("Asia/Tokyo");
    let f = forest((0..12).map(|i| row(&format!("{i}.1"), State::Done, NOW - i)).collect(), &[]);
    let blocks = draw(&f, &Shown::default().press("done", ""));
    let weeks: Vec<&Vec<Value>> = blocks.iter().filter_map(|b| b["elements"].as_array().filter(|e| e.len() == 7)).collect();
    assert_eq!(weeks.len(), 6, "the names of the days and five weeks");
    let after = |s: &Shown| draw(&f, s).iter().filter(|b| b["elements"].as_array().is_some_and(|e| e.len() == 7)).count();
    let shown = Shown::default().press("done", "");
    assert_eq!((after(&shown.clone().press("pick", "d2026-12-01")), after(&shown.press("pick", "w2026-12-20"))), (6, 6), "whatever is chosen");
    let of = |r: usize, d: usize| (weeks[r][d]["text"]["text"].as_str().unwrap(), weeks[r][d]["disabled"] == true);
    assert_eq!((of(0, 0), of(1, 0), of(4, 3), of(4, 4)), (("日", true), ("29日", true), ("23日 12", false), ("24日", true)));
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
    let w = s.press("pick", "w2026-12-20");
    assert_eq!((w.day, w.week.unwrap().to_string()), (None, "2026-12-20".to_string()));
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
fn a_link_opens_the_thread_at_its_newest_message() {
    let f = forest(vec![], &[]);
    let scene = Scene { forest: &f, site: "https://w.slack.com", now: NOW, read_at: NOW, silent: &[] };
    let mut r = row("1.5", State::Idle, NOW);
    assert_eq!(scene.link(&r), "https://w.slack.com/archives/C1/p15");
    r.last_ts = Some("2.7".into());
    assert_eq!(scene.link(&r), "https://w.slack.com/archives/C1/p27?thread_ts=1.5&cid=C1");
}

// ── through the gateway ─────────────────────────────────────────────────────

fn fleet(name: &str) -> (Arc<Fleet>, Arc<crate::chat::fake::FakeChat>) {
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

fn homes(api: &crate::chat::fake::FakeChat) -> Vec<String> {
    api.calls().into_iter().filter(|c| c.starts_with("home ")).collect()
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
}

/// A page the library can read comes through its types: what was pressed must still be all there.
#[test]
fn a_press_survives_the_librarys_types() {
    let f = forest(
        vec![row("1.1", State::Question, NOW), row("2.1", State::Idle, NOW), row("3.1", State::Idle, NOW - 1), row("4.1", State::Idle, NOW), row("5.1", State::Done, NOW)],
        &[("2.1", ask("1.1", false, false, None)), ("4.1", ask("3.1", false, false, None))],
    );
    let through = |s: &Shown, action: Value, state: Value| -> Shown {
        let mut v = view(crate::i18n::with(Lang::Ja, || Scene { forest: &f, site: "https://w.slack.com", now: NOW, read_at: NOW, silent: &[] }.draw(s)), s);
        name_afresh(&mut v, 1);
        // Slack sends the page back with a name for every block
        for (i, b) in v["blocks"].as_array_mut().unwrap().iter_mut().enumerate() {
            b["block_id"] = if b["block_id"].is_string() { b["block_id"].clone() } else { format!("x{i}").into() };
        }
        let find = |id: &str| v["blocks"].as_array().unwrap().iter().find(|b| b.to_string().contains(id)).unwrap()["block_id"].clone();
        let mut action = action;
        action["block_id"] = find(action["find"].as_str().unwrap());
        action["action_ts"] = "1.2".into();
        let mut values = json!({});
        for (id, picked) in state.as_object().unwrap() {
            values[find(id).as_str().unwrap()] = json!({"home:open": {"type": "checkboxes", "selected_options": picked}});
        }
        for (k, x) in [("id", json!("V1")), ("team_id", json!("T1")), ("state", json!({"values": values})), ("hash", json!("1.a")), ("callback_id", json!("")),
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
        Shown::of(view["private_metadata"].as_str().unwrap()).with_boxes(view, &action).press(&name, &chosen(&action))
    };
    let picked = |v: &str| json!([{"text": {"type": "mrkdwn", "text": "x", "verbatim": false}, "value": v}]);
    let press = json!({"type": "checkboxes", "action_id": "home:open", "find": "p11", "selected_options": picked("1.1")});
    let one = through(&Shown::default(), press.clone(), json!({"p11": picked("1.1"), "p31": []}));
    assert_eq!(one.open, ["1.1"]);
    let clear = json!({"type": "checkboxes", "action_id": "home:open", "find": "p11", "selected_options": []});
    assert_eq!(through(&one, clear, json!({"p11": []})).open, Vec::<String>::new());
    let refresh = json!({"type": "button", "action_id": "home:refresh", "find": "home:refresh", "text": {"type": "plain_text", "text": "x"}});
    assert_eq!(through(&one, refresh, json!({"p11": picked("1.1")})), one);
    crate::clock::set_owner_zone("Asia/Tokyo");
    let calendar = Shown::default().press("done", "");
    let day = json!({"type": "button", "action_id": "home:pick:4", "find": "d2026-12-23", "value": "d2026-12-23", "text": {"type": "plain_text", "text": "x"}});
    assert_eq!(through(&calendar, day, json!({})).day.unwrap().to_string(), "2026-12-23");
    let week = json!({"type": "static_select", "action_id": "home:pick", "find": "w2026-12-20", "selected_option": {"text": {"type": "plain_text", "text": "x", "emoji": true}, "value": "w2026-12-20"}});
    assert_eq!(through(&calendar, week, json!({})).week.unwrap().to_string(), "2026-12-20");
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
    let now = now_ms();
    let t = std::time::Instant::now();
    let rows: Vec<Row> = serde_json::from_value(crate::bridge::threads_here(&dir, None, &book, now)["rows"].clone()).unwrap();
    let asks = crate::bridge::state::Threads::load(&dir).asked();
    let f = Forest::of(rows.into_iter().map(|r| (r, None)).collect(), &asks, now);
    println!("{} threads, {} at the top, in {:?}", f.nodes.len(), f.roots.len(), t.elapsed());
    for g in Group::ALL {
        println!("{g:?}: {}", f.roots.iter().filter(|i| f.nodes[**i].group == g).count());
    }
    for i in f.roots.iter().filter(|i| f.nodes[**i].group == Group::Owner) {
        let n = &f.nodes[*i];
        println!("OWNER {} {} {} | {} | {}", n.row.channel, n.row.ts, time_words(n.row.since, now), n.why.text(), plain_title(&n.row.title));
    }
    let site = std::env::var("HOME_SITE").unwrap_or_else(|_| "https://w.slack.com".into());
    let scene = Scene { forest: &f, site: &site, now, read_at: now, silent: &[] };
    let lang = if std::env::var("HOME_LANG").is_ok_and(|l| l == "en") { Lang::En } else { Lang::Ja };
    let first = f.roots.iter().find(|i| !f.nodes[**i].kids.is_empty()).map(|i| f.nodes[*i].row.ts.clone()).unwrap();
    let list = opened(&first);
    let done = Shown::default().press("done", "");
    for (name, s) in [
        ("list", list.clone()),
        ("check", list.press("group", "c")),
        ("board", Shown::default().press("board", "")),
        ("rest", Shown::default().press("board", "").press("group", "c")),
        ("done", done.clone()),
        ("day", done.clone().press("pick", "d2026-12-21")),
        ("week", done.press("pick", "w2026-12-20")),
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
    let opened = Shown { open: f.roots.iter().filter(|i| !f.nodes[**i].kids.is_empty()).take(OPEN_MAX).map(|i| f.nodes[*i].row.ts.clone()).collect(), ..Default::default() };
    let mut screens = vec![Shown::default(), opened.clone(), Shown::default().press("board", "")];
    screens.extend(Group::ALL.iter().flat_map(|g| [Shown::default().press("group", g.code()), opened.clone().press("group", g.code())]));
    let mut months: Vec<NaiveDate> = f.finished().iter().map(|(d, _)| first_of(*d)).collect();
    months.dedup();
    screens.extend(months.iter().flat_map(|m| [Shown::default(), opened.clone()].map(|s| s.press("done", "").press("month", &m.to_string()))));
    let mut n = 0;
    for s in screens {
        for (s, blocks) in crate::i18n::with(lang, || pages(&scene, &s)) {
            std::fs::write(all.join(format!("{n:03}.json")), view(blocks, &s).to_string()).unwrap();
            n += 1;
        }
    }
    println!("{n} pages in all");
}
