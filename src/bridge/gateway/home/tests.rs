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
    for b in &blocks {
        assert!(b["text"]["text"].as_str().unwrap_or("").chars().count() <= 3_000);
    }
    blocks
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
    assert!(text(&closed).contains("➕ 依頼先 2") && !text(&closed).contains("thread 3.1"));
    let open = draw(&f, &Shown::default().press("open", "1.1"));
    let t = text(&open);
    assert!(t.contains("➖ 閉じる") && t.contains("┗ 🟡 <https://w.slack.com/archives/C1/p21|thread 2.1>"), "{t}");
    assert!(t.contains("\u{2003}┗ 🔵 <https://w.slack.com/archives/C1/p31|thread 3.1>"), "a grandchild, one step in: {t}");
    assert_eq!(draw(&f, &Shown::default().press("open", "1.1").press("open", "1.1")), closed);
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
        for g in Group::ALL {
            let mut s = Shown { open: open.clone(), ..Default::default() }.press("group", g.code());
            let want = f.roots_in(g, NOW).len();
            let mut seen = std::collections::BTreeSet::new();
            loop {
                let blocks = draw(&f, &s);
                let t = text(&blocks);
                seen.extend(f.roots_in(g, NOW).into_iter().filter(|i| t.contains(&format!("|{}>*", f.nodes[*i].row.title))));
                let next = blocks.last().unwrap()["elements"].as_array().and_then(|e| e.iter().find(|b| b["text"]["text"].as_str().unwrap_or("").starts_with("次へ")).cloned());
                let Some(b) = next else { break };
                s = s.press("from", &chosen(&b));
            }
            assert_eq!(seen.len(), want, "{g:?}");
        }
    }
}

#[test]
fn the_board_has_a_column_for_each_group() {
    let f = forest((0..12).map(|i| row(&format!("{i}.1"), State::Idle, NOW - i)).chain([row("50.1", State::Working, NOW)]).collect(), &[]);
    let s = Shown::default().press("board", "");
    let blocks = draw(&f, &s);
    let table = blocks.iter().find(|b| b["type"] == "table").unwrap();
    assert_eq!(table["rows"][0].as_array().unwrap().len(), 4);
    assert_eq!(table["rows"].as_array().unwrap().len(), 1 + COLUMN);
    assert!(text(&blocks).contains("🟡 確認待ち 12件"));
    let t = text(&draw(&f, &s.press("from", "10")));
    assert!(t.contains("thread 11.1") && !t.contains("thread 3.1\""), "{t}");
}

fn days(f: &Forest, s: &Shown) -> (Value, usize) {
    let blocks = draw(f, s);
    let listed = blocks.iter().filter(|b| b["type"] == "section").count();
    (blocks.into_iter().find(|b| b["type"] == "data_table").unwrap(), listed)
}

/// The number on a day is the number of threads listed when it is chosen; so is a week's row.
#[test]
fn a_day_and_a_week_list_what_the_calendar_counts() {
    crate::clock::set_owner_zone("Asia/Tokyo");
    let rows: Vec<Row> = (0..70).map(|i| row(&format!("{i}.1"), State::Done, NOW - i * DAY / 3)).collect();
    let mut asked = row("100.1", State::Done, NOW);
    asked.title = "asked".into();
    let f = forest([rows, vec![asked]].concat(), &[("100.1", ask("0.1", false, false, None))]);
    let shown = Shown::default().press("done", "");
    let (cal, _) = days(&f, &shown);
    let weeks = cal["rows"].as_array().unwrap();
    assert_eq!(weeks.len(), 1 + 5, "December 2026: five weeks from Sunday the 29th");
    let mut checked = 0;
    for w in &weeks[1..] {
        let mut in_week = 0;
        for c in &w.as_array().unwrap()[1..] {
            if c["type"] != "action_cell" {
                continue;
            }
            let label = c["element"]["text"]["text"].as_str().unwrap();
            let n: usize = label.split_once('(').unwrap().1.trim_end_matches(')').parse().unwrap();
            let chosen_day = shown.clone().press("day", c["element"]["value"].as_str().unwrap());
            assert_eq!(days(&f, &chosen_day).1, n, "{label}");
            assert_eq!(chosen_day.press("all", ""), Shown { month: Some("2026-12-01".parse().unwrap()), ..shown.clone() }.with_month_of(c));
            in_week += n;
            checked += 1;
        }
        let week = shown.clone().press("week", w[0]["element"]["value"].as_str().unwrap());
        assert_eq!(days(&f, &week).1, in_week);
    }
    assert!(checked > 20, "{checked}");
}

impl Shown {
    /// The month a pressed day belongs to (a neighbouring month's day turns the calendar to it).
    fn with_month_of(mut self, cell: &Value) -> Shown {
        self.month = cell["element"]["value"].as_str().unwrap().parse().ok().map(first_of);
        self
    }
}

#[test]
fn a_day_begins_at_midnight_in_the_shown_zone() {
    crate::clock::set_owner_zone("Asia/Tokyo");
    // 14:59 and 15:00 UTC on the 20th: the 20th and the 21st in Tokyo
    assert_eq!(day_of(1_797_778_740_000).to_string(), "2026-12-20");
    assert_eq!(day_of(1_797_778_800_000).to_string(), "2026-12-21");
}

#[test]
fn pressing_the_chosen_day_again_takes_it_back() {
    let s = Shown { done: true, ..Default::default() }.press("day", "2026-12-21");
    assert_eq!(s.day.unwrap().to_string(), "2026-12-21");
    assert_eq!(s.clone().press("day", "2026-12-21").day, None);
    let w = s.press("week", "2026-12-21");
    assert_eq!((w.day, w.week.unwrap().to_string()), (None, "2026-12-20".to_string()));
    let back = Shown::of(&serde_json::to_string(&w).unwrap());
    assert_eq!(back, w, "what is shown survives in the view");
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
    f.show_home("U_OTHER", Shown::default(), true).await;
    f.show_home("U_OWNER", Shown::default(), true).await;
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
    let shown = tokio::spawn(async move { g.show_home("U_OWNER", Shown::default(), true).await });
    let raw = wire.recv().await.unwrap();
    let Some(link::LinkFrame::ReadThreads { req_id }) = link::decode(&raw) else { panic!("{raw}") };
    let activity = json!({"rows": [row("2.1", State::Working, NOW)]});
    f.on_machine_frame("mac", link::LinkFrame::ActivityRead { req_id, activity }).await;
    shown.await.unwrap();
    assert!(homes(&api)[0].contains("thread 2.1") && !homes(&api)[0].contains("offline"), "{}", homes(&api)[0]);
    // It does not answer now
    f.show_home("U_OWNER", Shown::default(), true).await;
    let last = homes(&api).pop().unwrap();
    assert!(last.contains("thread 2.1") && last.contains("mac is offline"), "{last}");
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
    let list = Shown::default().press("open", &first);
    let done = Shown::default().press("done", "");
    for (name, s) in [
        ("list", list.clone()),
        ("check", list.press("group", "c")),
        ("board", Shown::default().press("board", "")),
        ("done", done.clone()),
        ("day", done.clone().press("day", "2026-12-21")),
        ("week", done.press("week", "2026-12-20")),
    ] {
        let blocks = crate::i18n::with(lang, || scene.draw(&s));
        let v = view(blocks, &s);
        println!("{name}: {} blocks, {} bytes", v["blocks"].as_array().unwrap().len(), v.to_string().len());
        std::fs::write(out.join(format!("{name}.json")), serde_json::to_string_pretty(&v).unwrap()).unwrap();
    }
}
