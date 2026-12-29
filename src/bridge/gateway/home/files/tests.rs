use super::super::tests::{fleet, homes};
use super::*;
use crate::i18n::Lang;

const NOW: u64 = 1_798_524_000_000; // 2026-12-29 06:00 UTC

fn file(name: &str, modified: &str) -> Value {
    json!({"name": name, "url": format!("https://files.example.com/{name}"), "modified": modified})
}

fn some_files() -> Files {
    let said = json!({"folders": [
        {"name": "reports", "files": [file("old.html", "2026-12-20T00:00:00Z"), file("new.html", "2026-12-28T00:00:00Z")]},
        {"name": "slides", "files": [file("deck.pptx", "2026-12-27T00:00:00Z")]},
        {"name": "empty", "files": []},
    ]});
    Files { folders: folders_of(&said.to_string()).unwrap(), at: NOW, trouble: None }
}

fn drawn(files: Option<&Files>, s: &Shown, lang: Lang) -> Vec<Value> {
    let f = Forest::without(&Default::default(), Vec::new(), &Default::default(), NOW);
    let posts = Posts::default();
    let scene = Scene { forest: &f, site: "", now: NOW, silent: &[], posts: &posts, files, unsure: Default::default(), bare: Default::default() };
    crate::i18n::with(lang, || scene.draw(s))
}

fn text(blocks: &[Value]) -> String {
    serde_json::to_string(blocks).unwrap().replace('\u{2060}', "")
}

fn on_files() -> Shown {
    Shown::default().press("files", "")
}

#[test]
fn the_files_are_listed_folder_by_folder_newest_first() {
    let files = some_files();
    let t = text(&drawn(Some(&files), &on_files(), Lang::Ja));
    let at = |w: &str| t.find(w).unwrap_or_else(|| panic!("{w} is not in {t}"));
    assert!(at("📁 reports 2件") < at("new.html") && at("new.html") < at("old.html") && at("old.html") < at("📁 slides 1件"));
    assert!(at("📁 slides 1件") < at("deck.pptx") && at("deck.pptx") < at("📁 empty 0件") && at("📁 empty 0件") < at("ありません"));
    assert!(t.contains(r#""url":"https://files.example.com/new.html""#) && !t.contains("⇅"), "{t}");
}

#[test]
fn without_the_setting_there_is_no_button_and_an_old_page_shows_the_list() {
    assert!(!text(&drawn(None, &Shown::default(), Lang::En)).contains("Reports"));
    assert_eq!(drawn(None, &on_files(), Lang::En), drawn(None, &Shown::default(), Lang::En));
    assert!(text(&drawn(Some(&some_files()), &Shown::default(), Lang::En)).contains("Reports"));
    let ja = text(&drawn(Some(&some_files()), &on_files().press("folder", "reports"), Lang::Ja));
    assert!(ja.contains("レポート") && !ja.contains("Reports"), "{ja}");
}

/// Every file can be reached, however many there are, and no page has more than Slack takes.
#[test]
fn a_long_folder_goes_on_over_its_own_pages() {
    let many: Vec<Value> = (0..130).map(|i| file(&format!("f{i:03}.html"), "2026-12-28T00:00:00Z")).collect();
    let folders = folders_of(&json!({"folders": [{"name": "reports", "files": many}]}).to_string()).unwrap();
    let files = Files { folders, at: NOW, trouble: None };
    let first = text(&drawn(Some(&files), &on_files(), Lang::Ja));
    assert!(first.contains("残り 120 件 →"), "{first}");
    let mut seen = std::collections::BTreeSet::new();
    let mut s = on_files().press("folder", "reports");
    loop {
        let t = text(&drawn(Some(&files), &s, Lang::Ja));
        assert!(t.contains("← レポートに戻る") && t.contains("📁 reports 130件"));
        seen.extend(files.folders[0].files.iter().filter(|f| t.contains(&f.url)).map(|f| f.name.clone()));
        if !t.contains("残り") {
            break;
        }
        s = s.clone().press("from", &(s.from + MANY).to_string());
    }
    assert_eq!(seen.len(), 130);
    let folders = (0..60).map(|i| Folder { name: format!("d{i}"), files: vec![File { name: "a".into(), url: "https://a.example/a".into(), modified: None }] }).collect();
    let blocks = drawn(Some(&Files { folders, at: NOW, trouble: None }), &on_files(), Lang::Ja);
    assert!(blocks.len() <= MAX_BLOCKS && text(&blocks).contains("個のフォルダがあります"), "{}", blocks.len());
}

#[test]
fn the_filter_looks_at_the_names_of_the_files() {
    let files = some_files();
    let t = text(&drawn(Some(&files), &on_files().press("find", "DECK"), Lang::Ja));
    assert!(t.contains("deck.pptx") && !t.contains("new.html") && !t.contains("📁 empty") && t.contains("「DECK」1件"), "{t}");
    assert!(text(&drawn(Some(&files), &on_files().press("find", "zzz"), Lang::Ja)).contains("ありません"));
    // The words stay when another screen is chosen
    let s = on_files().press("find", "deck").press("list", "");
    assert_eq!((s.files, s.find.as_deref()), (false, Some("deck")));
}

/// The filter's button turns into its field and into the words it filters by, all in one place: whatever is
/// before it in the row stays as it was, on every screen and in both orders.
#[test]
fn only_the_filters_place_changes_in_the_first_row() {
    let files = some_files();
    let calendar = Shown::calendar_at(NOW);
    for lang in [Lang::Ja, Lang::En] {
        for files in [None, Some(&files)] {
            for s in [Shown::default(), calendar.clone(), on_files()] {
                for s in [s.clone(), s.press("order", BY_CHANNEL)] {
                    let row = |s: &Shown| drawn(files, s, lang)[0]["elements"].as_array().unwrap().clone();
                    let (before, asking) = (row(&s), row(&s.clone().press(ASK, "")));
                    let found = row(&s.clone().press("find", "ops"));
                    let typing = row(&Shown { asking: true, ..s.clone().press("find", "ops") });
                    let last = before.len() - 1;
                    assert_eq!(before.iter().any(|b| b["text"]["text"].as_str().unwrap().starts_with("⇅ ")), !(s.files && files.is_some()));
                    for other in [&asking, &found, &typing] {
                        assert_eq!(other.len(), before.len());
                        assert_eq!(other[..last], before[..last]);
                    }
                    assert_eq!(asking[last]["type"], "external_select");
                }
            }
        }
    }
}

#[test]
fn a_reading_that_failed_is_said_over_the_files_from_before() {
    let failed = |trouble, at| Files { trouble: Some(trouble), at, ..some_files() };
    let t = text(&drawn(Some(&failed(Trouble::SignIn, NOW)), &on_files(), Lang::Ja));
    assert!(t.contains("サインインのやり直しを頼んでください。下は") && t.contains("new.html"), "{t}");
    let t = text(&drawn(Some(&failed(Trouble::Failed, NOW)), &on_files(), Lang::En));
    assert!(t.contains("every 10 minutes. These are from") && !t.contains("sign-in"), "{t}");
    let never = Files { trouble: Some(Trouble::Failed), ..Default::default() };
    assert!(text(&drawn(Some(&never), &on_files(), Lang::Ja)).contains("新しい一覧を読めませんでした。10分ごとに読み直します。\""));
    assert!(text(&drawn(Some(&Files::default()), &on_files(), Lang::Ja)).contains("読み込み中です"));
    // The other screens say nothing of it
    let ok = drawn(Some(&some_files()), &Shown::default(), Lang::Ja);
    assert_eq!(drawn(Some(&failed(Trouble::SignIn, NOW)), &Shown::default(), Lang::Ja), ok);
}

/// Slack refuses the whole page over one bad link, so such a file is a name alone.
#[test]
fn a_link_slack_would_refuse_is_left_out() {
    for url in ["", "javascript:alert(1)", "https://a b.example", &format!("https://a.example/{}", "x".repeat(3_000))] {
        assert_eq!(File { name: "a".into(), url: url.into(), modified: None }.link(), None, "{url:.40}");
    }
    assert!(folders_of("not json").is_none() && folders_of("{}").is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn the_program_is_read_and_a_failure_keeps_what_was_there() {
    use std::os::unix::fs::PermissionsExt;
    let (f, api) = fleet("files");
    let _ = std::fs::remove_file(f.dir.join(FILE));
    let program = f.dir.join("list.sh");
    let write = |body: &str| {
        std::fs::write(&program, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    assert_eq!(f.files(), None);
    std::fs::write(f.dir.join(".env"), format!("{SETTING}={}\n", program.display())).unwrap();
    write(&format!("echo '{}'", json!({"folders": [{"name": "reports", "files": [file("a.html", "2026-12-28T00:00:00Z")]}]})));
    // Someone else's page does not start it
    f.look_at_files("U_OTHER").await;
    assert_eq!(f.files(), Some(Files::default()));
    f.look_at_files("U_OWNER").await;
    let read = f.files().unwrap();
    assert_eq!((read.folders[0].files.len(), read.trouble), (1, None));
    // Just read: not again
    write("exit 11");
    f.look_at_files("U_OWNER").await;
    assert_eq!(f.files().unwrap(), read);
    f.read_files(0).await;
    assert_eq!(f.files().unwrap(), Files { trouble: Some(Trouble::SignIn), ..read.clone() });
    write("echo '{'");
    f.read_files(0).await;
    assert_eq!(f.files().unwrap().trouble, Some(Trouble::Failed));
    // A restart goes on from the file
    f.home.lock().unwrap().files = None;
    assert_eq!(f.files().unwrap().folders, read.folders);
    // The names go to nobody but the Owner
    f.draw_home("U_OTHER", on_files(), true, f.next_turn("U_OTHER")).await;
    f.draw_home("U_OWNER", on_files(), true, f.next_turn("U_OWNER")).await;
    let got = homes(&api);
    assert!(!got[0].contains("a.html") && got[1].contains("a.html"), "{got:?}");
}
