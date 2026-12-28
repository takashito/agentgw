//! Matching Claude Code's own confirmations to the prompts agentgw passed on, and the agents'
//! settings for agentgw's state folder.
//!
//! **agentgw does not read a command to decide who answers it** (the Owner, 2026-12-06 22:23 JST).
//! Every prompt goes to the thread that asked for the work, which allows, denies or passes it up.
//! What is left here only keeps that working:
//! - a confirmation on the agent's screen is matched to the prompt it repeats, so one question is
//!   asked once ([`dialog_defers_to_tool`], [`screen_shows_command`]);
//! - the answer presses the right row on that screen ([`dialog_row`]);
//! - the agents read agentgw's state folder without asking, except its sign-in files
//!   ([`state_dir_permissions`]): those ask through Claude Code's own rules.

use serde_json::Value;

/// The screen confirmation that only restates a rule the hook already asked about: the answer
/// given to the hook's prompt holds for it.
pub fn dialog_defers_to_tool(title: &str) -> bool {
    let t = title.trim();
    (t.starts_with("Rule ") && t.contains("overrides auto mode")) || t.starts_with("Do you want to proceed")
}

/// Whether a confirmation on the screen is about `command`: its first line, as shown, is some line
/// of the command (the hook's wait ran out and Claude Code asks the same thing itself — the line it
/// shows first need not be the command's first).
pub fn screen_shows_command(title: &str, command: &str) -> bool {
    let flat = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let t = flat(title);
    let t = t.trim_end_matches('\u{2026}').trim_end_matches("...").trim();
    // Too short to tell one command from another
    t.chars().count() >= 12 && flat(command).contains(t)
}

/// The rows of a permission dialog that mean "yes, once" and "no". None when the screen has no
/// such row — then nothing is pressed.
pub fn dialog_row(options: &[String], allow: bool) -> Option<usize> {
    options.iter().position(|o| {
        let o = o.trim().to_lowercase();
        if allow {
            o.starts_with("yes") && !o.contains("don't ask") && !o.contains("don\u{2019}t ask") && !o.contains("always") && !o.contains("all ")
        } else {
            o.starts_with("no")
        }
    })
}

/// A screen whose rows are a choice, not a yes/no question: no row says yes (Claude Code's
/// account screens, the usage-limit screen). Allow and Deny cannot answer it; a person picks a row.
pub fn is_choice(options: &[String]) -> bool {
    !options.is_empty() && !options.iter().any(|o| row_outcome(o) == "allow")
}

/// The MCP server's form a screen with this first line is, if it is one.
pub fn screen_form(title: &str, context: &[String], options: &[String]) -> Option<crate::agent::confirmation::Confirmation> {
    crate::agent::Dialog {
        title: title.trim().to_string(),
        footer: String::new(),
        options: options.to_vec(),
        details: Vec::new(),
        selected: 0,
        asked: false,
        context: context.to_vec(),
    }
    .form()
}

/// What pressing a row on a screen comes to, for the thread that asked: `allow` (a yes row of any
/// kind), `deny` (a no row), or `picked` (any other row: a choice, neither).
pub fn row_outcome(row: &str) -> &'static str {
    let o = row.trim().to_lowercase();
    if o.starts_with("yes") {
        "allow"
    } else if o.starts_with("no") {
        "deny"
    } else {
        "picked"
    }
}

/// A choice screen said in plain words, for a person who is not looking at the agent's terminal:
/// what stopped it, and for each row a short name (a button's label) and what choosing it does.
#[derive(Debug, PartialEq)]
pub struct ChoiceWords {
    pub situation: String,
    /// One per row: (label, what it does — empty when there is nothing to add).
    pub rows: Vec<(String, String)>,
}

/// The account a screen says Claude Code is signed in as now ("Logged in as …").
fn signed_in_as(context: &[String]) -> Option<String> {
    context
        .iter()
        .find_map(|c| c.trim().strip_prefix("Logged in as"))
        .map(|a| a.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|a| !a.is_empty())
}

/// Slack's limit on a button's label.
const LABEL_MAX: usize = 75;

/// The words for a choice screen, in the language in scope. `title` is the screen's first line,
/// `context` what it shows under it, `options` its rows. Claude Code's two account screens are said
/// in words; any other screen is quoted, since its words cannot be translated here.
pub fn choice_words(title: &str, context: &[String], options: &[String]) -> ChoiceWords {
    let cut = |s: &str| {
        let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
        if s.chars().count() <= LABEL_MAX { s } else { format!("{}\u{2026}", s.chars().take(LABEL_MAX - 1).collect::<String>()) }
    };
    let copy_warning = || {
        crate::t!(
            "Copying hands the conversation so far (including the files Claude read) to that account, and its organization's admins may be able to read it.",
            "写すと、これまでの会話(Claude が読んだファイルを含む)がそのアカウントに渡り、その組織の管理者が読めることがあります。"
        )
    };
    let title = title.trim();
    if let Some(form) = screen_form(title, context, options) {
        let server = form.server.replace('`', "'");
        let mut situation = if form.is_permission() {
            crate::t!("It waits for permission to use \u{201c}{server}\u{201d}.", "「{server}」を使う許可を待っています。")
        } else {
            crate::t!("\u{201c}{server}\u{201d}, which it is using, asks it to confirm.", "使っている「{server}」から確認が来ています。")
        };
        // The call, when it is known: its tool, then what it was given
        if let Some(tool) = context.get(2) {
            let call = context[2..].iter().map(|l| format!("`{}` ", l.replace('`', "'"))).collect::<Vec<_>>();
            let given = call[1..].join("");
            let tool = tool.replace('`', "'");
            situation.push_str(&crate::t!("\n   \u{25e6} What it wants to do: `{tool}` {given}", "\n   \u{25e6} しようとしている操作: `{tool}` {given}"));
        }
        let message = form.message.replace('<', "<\u{200b}");
        if !message.is_empty() {
            situation.push_str(&crate::t!("\n   \u{25e6} What \u{201c}{server}\u{201d} says: {message}", "\n   \u{25e6} 「{server}」からの説明(原文): {message}"));
        }
        let rows = form.sole_choice().unwrap_or_default().iter().map(|c| (cut(&c.label()), c.note())).collect();
        return ChoiceWords { situation, rows };
    }
    if title.starts_with("This session belongs to another account") {
        let account = signed_in_as(context);
        let situation = match &account {
            Some(a) => crate::t!(
                "This Claude's conversation was started on another account, and Claude Code is signed in as {a} now. So it stopped before reading the new messages.",
                "この Claude の会話は別のアカウントで始めた物で、今の Claude Code は {a} でサインインしています。そのため、新しいメッセージを読む前に止まっています。"
            ),
            None => crate::t!(
                "This Claude's conversation was started on another account than the one Claude Code is signed in to now. So it stopped before reading the new messages.",
                "この Claude の会話は、今 Claude Code がサインインしているのとは別のアカウントで始めた物です。そのため、新しいメッセージを読む前に止まっています。"
            ),
        };
        let to = account.clone().unwrap_or_else(|| crate::t!("the account signed in now", "今のアカウント"));
        let rows = options
            .iter()
            .map(|o| {
                let o = o.trim();
                if o.starts_with("Exit") {
                    (crate::t!("Close Claude Code", "Claude Code を閉じる"), crate::t!("Close Claude Code without continuing the conversation.", "会話を続けずに、Claude Code を閉じます。"))
                } else if o.starts_with("Change login") {
                    (
                        crate::t!("Sign in again", "サインインし直す"),
                        crate::t!("Sign in again as the account that started the conversation.", "会話を始めたアカウントでサインインし直します。"),
                    )
                } else if o.starts_with("Copy to ") {
                    let warn = copy_warning();
                    (
                        crate::t!("Copy to this account and continue", "今のアカウントに写して続ける"),
                        crate::t!("Copy the conversation to {to} and continue. {warn}", "会話を {to} に写して続けます。{warn}"),
                    )
                } else {
                    (cut(o), String::new())
                }
            })
            .collect();
        return ChoiceWords { situation, rows };
    }
    if let Some(to) = title.strip_prefix("Copy this session to ").map(|t| t.trim_end_matches('?').trim().to_string()) {
        let warn = copy_warning();
        let situation = crate::t!(
            "The last check before copying this Claude's conversation to {to}. {warn}",
            "この Claude の会話を {to} に写す前の、最後の確認です。{warn}"
        );
        let rows = options
            .iter()
            .map(|o| match o.trim() {
                "Continue" => (
                    crate::t!("Copy and continue", "写して続ける"),
                    crate::t!("Copy it and continue. The waiting messages are then read.", "写して続けます。待っているメッセージが読まれます。"),
                ),
                "Go Back" | "Go back" => (crate::t!("Go back", "戻る"), crate::t!("Back to the previous choice, without copying.", "写さずに、前の選択に戻ります。")),
                other => (cut(other), String::new()),
            })
            .collect();
        return ChoiceWords { situation, rows };
    }
    let shown = cut(title).replace('`', "'");
    ChoiceWords {
        situation: crate::t!(
            "Claude Code's screen is asking it to choose (the screen says: `{shown}` )",
            "Claude Code の画面に選択が出ています(画面の表示: `{shown}` )"
        ),
        rows: options.iter().map(|o| (cut(o), String::new())).collect(),
    }
}

/// The files in agentgw's state folder that hold sign-ins, keys or tokens, as file names or
/// gitignore-style patterns below it. Everything else there (logs, the files people post, Claude's
/// memory and conversations, the threads) is the agent's to read.
const STATE_SECRETS: &[&str] = &[".env", "access.json", "owner-web-login.json", "**/.credentials.json", "**/.claude.json"];

/// The `permissions` for the agents' settings: agentgw's state folder is one of their working
/// directories, so Claude Code reads there without asking — except the sign-in files, which ask.
/// `Edit(…)` covers every tool that changes a file, Write included.
pub fn state_dir_permissions(state: &std::path::Path) -> Value {
    let dir = state.to_string_lossy().replace('\\', "/");
    let dir = dir.trim_end_matches('/');
    // A rule's absolute path starts with `//` (one `/` would be from the settings file's folder)
    // and names a Windows drive `c`, not `C:` — `//C:/…` never matches, and nothing warns about it
    let rule_dir = match dir.split_once(':') {
        Some((drive, rest)) if drive.len() == 1 => format!("//{}{rest}", drive.to_ascii_lowercase()),
        _ if dir.starts_with('/') => format!("/{dir}"),
        _ => format!("//{dir}"),
    };
    let ask: Vec<String> = STATE_SECRETS
        .iter()
        .flat_map(|f| ["Read", "Edit"].map(|t| format!("{t}({rule_dir}/{f})")))
        .collect();
    serde_json::json!({ "additionalDirectories": [state.to_string_lossy()], "ask": ask })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_state_folder_is_a_working_directory_but_its_sign_ins_ask() {
        let v = state_dir_permissions(std::path::Path::new("/home/u/.local/state/agentgw"));
        assert_eq!(v["additionalDirectories"], json!(["/home/u/.local/state/agentgw"]));
        let ask: Vec<&str> = v["ask"].as_array().unwrap().iter().map(|r| r.as_str().unwrap()).collect();
        assert!(ask.contains(&"Read(//home/u/.local/state/agentgw/.env)"), "{ask:?}");
        assert!(ask.contains(&"Read(//home/u/.local/state/agentgw/**/.credentials.json)"), "{ask:?}");
        assert!(ask.contains(&"Edit(//home/u/.local/state/agentgw/access.json)"), "{ask:?}");
        // Every file asks before it is read and before it is changed. No `Write(…)` rule: Claude Code
        // never matches one and warns about it on its start screen; `Edit(…)` covers the Write tool
        assert_eq!(ask.len(), STATE_SECRETS.len() * 2, "{ask:?}");
        for f in STATE_SECRETS {
            for tool in ["Read", "Edit"] {
                let rule = format!("{tool}(//home/u/.local/state/agentgw/{f})");
                assert!(ask.contains(&rule.as_str()), "{rule} is missing: {ask:?}");
            }
        }
        let w = state_dir_permissions(std::path::Path::new("C:\\Users\\u\\AppData\\Local\\agentgw"));
        // On Windows Claude Code matches `//c/…`; a rule that names the drive `C:` matches nothing
        let rules: Vec<&str> = w["ask"].as_array().unwrap().iter().map(|r| r.as_str().unwrap()).collect();
        assert_eq!(rules.len(), STATE_SECRETS.len() * 2, "{rules:?}");
        for f in STATE_SECRETS {
            for tool in ["Read", "Edit"] {
                let rule = format!("{tool}(//c/Users/u/AppData/Local/agentgw/{f})");
                assert!(rules.contains(&rule.as_str()), "{rule} is missing: {rules:?}");
            }
        }
    }

    #[test]
    fn a_screen_showing_a_line_of_the_command_is_the_same_stop() {
        // The screen of 2026-12-04 22:36 JST showed a line from the middle of the held command
        let command = "cat > pv.js <<'E'\nconst kids=[...s.children];\n        if (a.width) probs.push('overlap: '+kids[i].className+' / '+kids[j].className); }\nE";
        assert!(screen_shows_command("probs.push('overlap: '+kids[i].className+' / '+kids[j].className); }", command));
        assert!(screen_shows_command("probs.push('overlap: '+kids[i].className\u{2026}", command));
        assert!(!screen_shows_command("Dangerous rm operation on working directory", command));
        assert!(!screen_shows_command("}", command), "too short to tell");
    }

    #[test]
    fn screens() {
        assert!(dialog_defers_to_tool("Rule Bash(rm -rf ~/.local/state/webapp/* *) from shared project settings overrides auto mode."));
        assert!(!dialog_defers_to_tool("Dangerous rm operation on working directory or its ancestor: /x"));
        assert!(!dialog_defers_to_tool("Teach auto mode about your environment?"));
        let rows: Vec<String> = ["Yes", "Yes, and don't ask again for rm commands", "No, and tell Claude what to do differently"]
            .iter().map(|s| s.to_string()).collect();
        assert_eq!(dialog_row(&rows, true), Some(0));
        assert_eq!(dialog_row(&rows, false), Some(2));
        assert_eq!(dialog_row(&["Continue".to_string()], true), None);
    }

    fn strings(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    /// A screen with no yes row is a choice; what a pressed row comes to is what the row is.
    #[test]
    fn a_choice_is_neither_yes_nor_no() {
        assert!(is_choice(&strings(&["Exit Claude Code", "Change login", "Copy to a@b (B) and continue"])));
        assert!(is_choice(&strings(&["Continue", "Go Back"])));
        assert!(!is_choice(&strings(&["Yes", "No"])));
        assert!(!is_choice(&strings(&["Yes, and don't ask again", "No"])), "a yes row of any kind makes it yes/no");
        assert!(!is_choice(&[]));
        assert_eq!(row_outcome("Yes, and don't ask again for rm commands"), "allow");
        assert_eq!(row_outcome("No, and tell Claude what to do differently"), "deny");
        assert_eq!(row_outcome("Copy to a@b (B) and continue"), "picked");
    }

    /// The account screens in words, each row named for a button; any other screen quoted.
    #[test]
    fn choice_screens_in_words() {
        let rows = strings(&["Exit Claude Code", "Change login", "Copy to alice@example.com (Example) and continue"]);
        let context = strings(&["Started as another account", "Logged in as   alice@example.com (Example)"]);
        let ja = crate::i18n::with(crate::i18n::Lang::Ja, || choice_words("This session belongs to another account", &context, &rows));
        assert!(ja.situation.contains("今の Claude Code は alice@example.com (Example) でサインインしています"), "{}", ja.situation);
        assert!(!ja.situation.contains("Started as"));
        let labels: Vec<&str> = ja.rows.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(labels, ["Claude Code を閉じる", "サインインし直す", "今のアカウントに写して続ける"]);
        assert!(ja.rows[2].1.contains("その組織の管理者が読めることがあります"), "{}", ja.rows[2].1);
        let en = crate::i18n::with(crate::i18n::Lang::En, || choice_words("This session belongs to another account", &context, &rows));
        let labels: Vec<&str> = en.rows.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(labels, ["Close Claude Code", "Sign in again", "Copy to this account and continue"]);

        let confirm = crate::i18n::with(crate::i18n::Lang::Ja, || {
            choice_words("Copy this session to alice@example.com (Example)?", &[], &strings(&["Continue", "Go Back"]))
        });
        assert!(confirm.situation.starts_with("この Claude の会話を alice@example.com (Example) に写す前の、最後の確認です。"), "{}", confirm.situation);
        assert_eq!(confirm.rows.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>(), ["写して続ける", "戻る"]);

        let other = crate::i18n::with(crate::i18n::Lang::Ja, || {
            choice_words("What do you want to do?", &[], &strings(&["Stop and wait for the limit to reset", "x".repeat(90).as_str()]))
        });
        assert_eq!(other.situation, "Claude Code の画面に選択が出ています(画面の表示: `What do you want to do?` )");
        assert_eq!(other.rows[0], ("Stop and wait for the limit to reset".to_string(), String::new()));
        assert_eq!(other.rows[1].0.chars().count(), 75, "a button's label fits Slack's limit");
    }
}
