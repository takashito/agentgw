//! An MCP server's confirmation ([`Confirmation`]) in a thread: the form a person fills, and what
//! the post becomes once it is answered.

use super::{button_label, who};
use crate::agent::confirmation::{Confirmation, Given, Kind};
use serde_json::{Value, json};
use slack_morphism::prelude::SlackBlock;

/// The buttons under the form, as the click's action names them.
pub const SUBMIT: &str = "dlg-submit";
pub const DECLINE: &str = "dlg-decline";
/// A permission's answers are buttons themselves: this and the answer's place in the list.
pub const PICK: &str = "dlg-pick-";
pub const CANCEL: &str = "dlg-cancel";

/// The server's words can be long; a post cannot.
const MESSAGE_MAX: usize = 2500;
/// Slack draws radio buttons and checkboxes up to this many; more go into a menu.
const DRAWN_MAX: usize = 10;

/// The server's own words, on one paragraph each, unable to mention anyone or break out of the list.
fn quoted(s: &str) -> String {
    let s = s.replace('<', "<\u{200b}");
    let mut out: String = s.chars().take(MESSAGE_MAX).collect();
    if s.chars().count() > MESSAGE_MAX {
        out.push('\u{2026}');
    }
    out.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join("\n   ")
}

/// What is asked, by whom, and for which call.
fn body(c: &Confirmation) -> String {
    let server = quoted(&c.server);
    let mut out = if c.is_permission() {
        crate::t!(
            ":closed_lock_with_key: **Claude needs your permission to use \u{201c}{server}\u{201d}**",
            ":closed_lock_with_key: **Claude が「{server}」を使う許可を待っています**"
        )
    } else {
        crate::t!(
            ":speech_balloon: **\u{201c}{server}\u{201d}, which Claude is using, asks you to confirm**",
            ":speech_balloon: **Claude が使っている「{server}」から確認が来ています**"
        )
    };
    if let Some((tool, given)) = &c.call {
        let (tool, given) = (tool.replace('`', "'"), given.replace('`', "'"));
        let given: String = given.lines().map(|l| format!("\n   \u{25e6} `{l}` ")).collect();
        out.push_str(&crate::t!("\n\u{2022} What Claude wants to do: `{tool}` ", "\n\u{2022} Claude がしようとしている操作: `{tool}` "));
        if !given.is_empty() {
            out.push_str(&crate::t!("\n\u{2022} With:{given}", "\n\u{2022} 操作の中身:{given}"));
        }
    }
    let message = quoted(&c.message);
    if !message.is_empty() {
        out.push_str(&crate::t!("\n\u{2022} What \u{201c}{server}\u{201d} says: {message}", "\n\u{2022} 「{server}」からの説明(原文): {message}"));
    }
    out
}

/// Whether the form is drawn as one button for each answer: a permission, whose answers are few and
/// say themselves what they do.
fn as_buttons(c: &Confirmation) -> bool {
    c.is_permission() && c.fields[0].choices().len() <= 5
}

/// What a permission's lasting answers do from then on, one a line.
fn answer_notes(c: &Confirmation) -> String {
    c.sole_choice()
        .unwrap_or_default()
        .iter()
        .filter(|ch| !ch.note().is_empty())
        .map(|ch| {
            let (label, note) = (ch.label(), ch.note());
            crate::t!("\n\u{2022} \u{201c}{label}\u{201d}: {note}", "\n\u{2022} 「{label}」を押すと、{note}")
        })
        .collect()
}

/// A field's heading. A permission's own ("Allow claude-code to use …?") only repeats the call in
/// English, so in Japanese it is asked in words.
pub fn heading(c: &Confirmation, i: usize) -> String {
    let f = &c.fields[i];
    if c.is_permission() && crate::i18n::lang() == crate::i18n::Lang::Ja {
        return "どうしますか?".into();
    }
    let title = quoted(&f.title);
    if f.required { title } else { crate::t!("{title} (optional)", "{title}(空のままでもよい)") }
}

/// The form as Slack blocks. The ids are the question form's (`q0` / `qa0`, `t0` / `ta0`), read
/// back by [`given`].
pub fn confirmation_blocks(req_id: &str, c: &Confirmation) -> Result<Vec<SlackBlock>, String> {
    let plain = |t: &str| json!({"type": "plain_text", "text": button_label(t)});
    let mut text = body(c);
    if c.unreadable {
        text.push_str(&crate::t!(
            "\n\nIt asks for something that cannot be filled in from Slack. Press Decline or Cancel, and Claude goes on without it.",
            "\n\nSlack からは答えを入れられない種類の確認です。「断る」か「取り消す」を押すと、Claude はこの操作をせずに続けます。"
        ));
    } else if let Some(url) = &c.url {
        text.push_str(&crate::t!(
            "\n\n1. Open this page and finish what it asks: {url}\n2. Then press \"I've done it\".",
            "\n\n1. このページを開いて、求められたことを済ませてください: {url}\n2. 済んだら「済ませた」を押してください。"
        ));
    }
    let mut blocks = vec![json!({"type": "markdown", "text": text})];
    let buttons_only = as_buttons(c);
    if buttons_only {
        let notes = answer_notes(c);
        if !notes.is_empty() {
            blocks[0]["text"] = json!(format!("{text}{notes}"));
        }
    }
    let fields = if c.unreadable || buttons_only { &[][..] } else { &c.fields[..] };
    for (i, f) in fields.iter().enumerate() {
        let note = [quoted(&f.description), f.hint()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n");
        let title = heading(c, i);
        let head = if note.is_empty() { format!("**{title}**") } else { format!("**{title}**\n{note}") };
        blocks.push(json!({"type": "markdown", "text": head}));
        let options: Vec<Value> = f
            .choices()
            .iter()
            .enumerate()
            .map(|(k, ch)| {
                let mut o = json!({"text": plain(&ch.label()), "value": k.to_string()});
                let note = ch.note();
                if !note.is_empty() {
                    o["description"] = plain(&note);
                }
                o
            })
            .collect();
        let many = options.len() > DRAWN_MAX;
        let element = match &f.kind {
            Kind::One(_) if many => "static_select",
            Kind::One(_) => "radio_buttons",
            Kind::Many { .. } if many => "multi_static_select",
            Kind::Many { .. } => "checkboxes",
            Kind::Text { .. } | Kind::Number { .. } => {
                blocks.push(json!({
                    "type": "input", "block_id": format!("t{i}"), "optional": true, "label": plain("\u{270f}\u{fe0f}"),
                    "element": {"type": "plain_text_input", "action_id": format!("ta{i}")},
                }));
                continue;
            }
        };
        let mut e = json!({"type": element, "action_id": format!("qa{i}"), "options": options});
        if many {
            e["placeholder"] = plain(&crate::t!("Choose", "選んでください"));
        }
        // `multi_static_select` is not allowed in an actions block
        blocks.push(if element == "multi_static_select" {
            json!({"type": "input", "block_id": format!("q{i}"), "optional": true, "label": plain("\u{2611}\u{fe0f}"), "element": e})
        } else {
            json!({"type": "actions", "block_id": format!("q{i}"), "elements": [e]})
        });
    }
    let button = |action: &str, label: String, style: Option<&str>| {
        let mut b = json!({"type": "button", "action_id": format!("perm:{action}:{req_id}"), "text": plain(&label)});
        if let Some(s) = style {
            b["style"] = json!(s);
        }
        b
    };
    let mut buttons = Vec::new();
    // Declining says the same as "Don't allow", when that is one of the answers
    let mut declines = true;
    if buttons_only {
        for (i, ch) in c.fields[0].choices().iter().enumerate() {
            let style = match () {
                _ if ch.denies() => Some("danger"),
                _ if ch.note().is_empty() => Some("primary"),
                _ => None,
            };
            declines &= !ch.denies();
            buttons.push(button(&format!("{PICK}{i}"), ch.label(), style));
        }
    } else if !c.unreadable {
        let label = if c.url.is_some() {
            crate::t!("I've done it", "済ませた")
        } else if c.fields.is_empty() {
            crate::t!("Accept", "承認する")
        } else {
            crate::t!("Submit", "送信")
        };
        buttons.push(button(SUBMIT, label, Some("primary")));
    }
    if declines {
        buttons.push(button(DECLINE, crate::t!("Decline", "断る"), Some("danger")));
    }
    buttons.push(button(CANCEL, crate::t!("Cancel", "取り消す"), None));
    blocks.push(json!({"type": "actions", "elements": buttons}));
    let foot = if !declines {
        crate::t!(
            "Cancel closes this without an answer. It allows nothing, and Claude goes on.",
            "「取り消す」は、答えずに閉じます。許可にはならず、Claude は続きを始めます。"
        )
    } else {
        crate::t!(
        "Decline tells it no. Cancel closes this without an answer. Neither allows anything, and Claude goes on either way.",
        "「断る」は、断ったと相手に伝えます。「取り消す」は、答えずに閉じます。どちらも許可にはならず、Claude は続きを始めます。"
        )
    };
    blocks.push(json!({"type": "context", "elements": [{"type": "mrkdwn", "text": foot}]}));
    serde_json::from_value(Value::Array(blocks)).map_err(|e| e.to_string())
}

/// What the person put into each field, from the state Slack sends with a button.
pub fn given(c: &Confirmation, state: &Value) -> Vec<Given> {
    let values = &state["values"];
    let index = |o: &Value| o["value"].as_str().and_then(|v| v.parse::<usize>().ok());
    (0..c.fields.len())
        .map(|i| {
            if let Some(t) = values[format!("t{i}")][format!("ta{i}")]["value"].as_str() {
                return Given::Text(t.to_string());
            }
            let e = &values[format!("q{i}")][format!("qa{i}")];
            let picks: Vec<usize> = match e["selected_options"].as_array() {
                Some(a) => a.iter().filter_map(index).collect(),
                None => index(&e["selected_option"]).into_iter().collect(),
            };
            if picks.is_empty() { Given::Nothing } else { Given::Picks(picks) }
        })
        .collect()
}

/// How a confirmation ended.
pub enum Ended<'a> {
    /// Answered with what is in each field, by whom.
    Accepted(&'a [Given], &'a str),
    Declined(&'a str),
    Cancelled(&'a str),
    /// Not answered here: why.
    Over(String),
}

/// The post once it is over: what was asked, and how it ended.
pub fn confirmation_done(c: &Confirmation, end: &Ended) -> String {
    let mut out = body(c);
    let line = match end {
        Ended::Accepted([Given::Picks(p)], by) if as_buttons(c) && p.len() == 1 => {
            let ch = &c.fields[0].choices()[p[0]];
            format!("{} {} \u{2014} {}", if ch.denies() { "\u{1f6ab}" } else { "\u{2705}" }, ch.label(), who(by))
        }
        Ended::Accepted(given, by) => {
            for (i, f) in c.fields.iter().enumerate() {
                let said = match given.get(i) {
                    Some(Given::Picks(p)) => p.iter().filter_map(|k| f.choices().get(*k)).map(|ch| ch.label()).collect::<Vec<_>>().join(" / "),
                    Some(Given::Text(t)) if !t.trim().is_empty() => format!("\u{201c}{}\u{201d}", quoted(t.trim())),
                    _ => continue,
                };
                let title = heading(c, i);
                out.push_str(&format!("\n**{title}**\n\u{2192} {said}"));
            }
            format!("\u{2705} {} \u{2014} {}", crate::t!("Answered", "回答済み"), who(by))
        }
        Ended::Declined(by) => format!("\u{1f6ab} {} \u{2014} {}", crate::t!("Declined", "断りました"), who(by)),
        Ended::Cancelled(by) => format!("\u{1f6ab} {} \u{2014} {}", crate::t!("Cancelled", "取り消しました"), who(by)),
        Ended::Over(why) => format!("\u{26a0}\u{fe0f} {why}"),
    };
    format!("{out}\n{line}")
}

/// The body of the post for a form found on Claude Code's screen: with its choices as buttons
/// (drawn by the caller), or, when it has none to offer, what to do about it.
pub(super) fn screen_form_body(c: &Confirmation, open: bool) -> String {
    let mut out = body(c);
    if open {
        out.push_str(&answer_notes(c));
    }
    if open && c.unreadable {
        out.push_str(&crate::t!(
            "\n\nThis form can no longer be filled in from Slack (agentgw restarted while it waited, for example). Press Cancel, then ask Claude to do it again: a form you can fill in is posted here.",
            "\n\nこの確認には、Slack から答えを入れられなくなりました(待っている間に agentgw が再起動した時などに起きます)。「取り消す」を押してから、もう一度 Claude に頼んでください。答えを入れられる確認が、ここに出ます。"
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::confirmation::tests::{form_payload, permission_payload};
    use crate::i18n::{Lang, with};

    fn shown(c: &Confirmation, l: Lang) -> Value {
        serde_json::to_value(with(l, || confirmation_blocks("r1", c)).unwrap()).unwrap()
    }

    #[test]
    fn a_permission_shows_every_answer_and_none_is_chosen_for_the_person() {
        let mut c = Confirmation::from_hook(&permission_payload());
        c.call = Some(("search_threads".into(), "{\"query\":\"invoice\"}".into()));
        let ja = shown(&c, Lang::Ja).to_string();
        for t in ["今回だけ許可", "この操作は今後も許可", "許可しない", "取り消す", "dlg-pick-2", "search_threads", "This agent needs your permission"] {
            assert!(ja.contains(t), "{t} is missing: {ja}");
        }
        assert!(!ja.contains("initial_option"), "{ja}");
        assert!(!ja.contains("not set") && !ja.contains("dlg-submit") && !ja.contains("断る"), "one press, and one way to say no: {ja}");
        let en = shown(&c, Lang::En).to_string();
        for t in ["Allow once", "Always allow this tool", "Don't allow", "Cancel"] {
            assert!(en.contains(t), "{t} is missing: {en}");
        }
    }

    #[test]
    fn a_form_is_drawn_and_its_state_read_back() {
        let c = Confirmation::from_hook(&form_payload());
        let blocks = shown(&c, Lang::Ja);
        let ids: Vec<&str> = blocks.as_array().unwrap().iter().filter_map(|b| b["block_id"].as_str()).collect();
        assert_eq!(ids.len(), 5, "one input for each field: {blocks}");
        let state = json!({"values": {
            "q0": {"qa0": {"type": "radio_buttons", "selected_option": {"value": "1"}}},
            "t1": {"ta1": {"type": "plain_text_input", "value": "a@b.c"}},
            "q2": {"qa2": {"type": "checkboxes", "selected_options": [{"value": "0"}, {"value": "2"}]}},
            "t3": {"ta3": {"type": "plain_text_input", "value": null}},
        }});
        assert_eq!(
            given(&c, &state),
            [Given::Picks(vec![1]), Given::Text("a@b.c".into()), Given::Picks(vec![0, 2]), Given::Nothing, Given::Nothing]
        );
    }

    #[test]
    fn a_servers_words_cannot_call_anyone() {
        let mut c = Confirmation::from_hook(&permission_payload());
        c.message = "<!channel> hello <@U1>".into();
        let b = shown(&c, Lang::Ja).to_string();
        assert!(!b.contains("<!channel>") && !b.contains("<@U1>"), "{b}");
    }

    #[test]
    fn more_choices_than_slack_draws_go_into_a_menu() {
        let many: Vec<String> = (0..30).map(|i| format!("v{i}")).collect();
        let p = json!({"mcp_server_name": "s", "mode": "form", "requested_schema": {"properties": {
            "a": {"type": "string", "enum": many}, "b": {"type": "array", "items": {"enum": many}}}}});
        let b = shown(&Confirmation::from_hook(&p), Lang::Ja).to_string();
        assert!(b.contains("\"static_select\"") && b.contains("\"multi_static_select\""), "{b}");
    }

    /// The posts as they go out, for reading: `cargo test --lib confirmation_posts -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn confirmation_posts() {
        let mut p = Confirmation::from_hook(&permission_payload());
        p.call = Some(("search_threads".into(), "query: from:bob invoice".into()));
        let f = Confirmation::from_hook(&form_payload());
        let link = Confirmation::from_hook(&json!({"mcp_server_name": "drive", "mode": "url", "message": "Connect your account", "url": "https://example.com/connect"}));
        let odd = Confirmation::from_hook(&json!({"mcp_server_name": "odd", "mode": "form", "message": "Fill this", "requested_schema": {"properties": {"a": {"type": "object"}}}}));
        let row = |o: &[&str]| crate::agent::Dialog {
            title: "MCP server \u{201c}gmail\u{201d} requests your input".into(),
            footer: "x".into(),
            options: o.iter().map(|s| s.to_string()).collect(),
            details: vec![String::new(); o.len()],
            selected: 0,
            asked: false,
            context: vec!["Do you want to allow this?".into(), "Allow it?".into()],
        };
        for l in [Lang::Ja, Lang::En] {
            for c in [&p, &f, &link, &odd] {
                println!("@@ {l:?}\n{}", shown(c, l));
            }
            with(l, || {
                println!("@@ done\n{}", confirmation_done(&p, &Ended::Accepted(&[Given::Picks(vec![1])], "U1")));
                println!("@@ done\n{}", confirmation_done(&f, &Ended::Cancelled("U1")));
                println!("@@ screen\n{}", super::super::dialog_body(&row(&["Allow once", "Don't allow"]), true));
                println!("@@ screen\n{}", super::super::dialog_body(&row(&[]), true));
                let w = crate::bridge::perm_screen::choice_words(
                    "MCP server \u{201c}gmail\u{201d} requests your input",
                    &["Do you want to allow this?".into(), "Allow it?".into(), "send_message".into(), "to: a@example.com".into()],
                    &["Allow once".into(), "Always allow this tool".into(), "Don't allow".into()],
                );
                println!("@@ notice\n{} {:?}", w.situation, w.rows);
            });
        }
    }
}
