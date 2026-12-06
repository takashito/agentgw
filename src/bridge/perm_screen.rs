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

/// The files in agentgw's state folder that hold sign-ins, keys or tokens, as file names or
/// gitignore-style patterns below it. Everything else there (logs, the files people post, Claude's
/// memory and conversations, the threads) is the agent's to read.
const STATE_SECRETS: &[&str] = &[".env", "access.json", "owner-web-login.json", "**/.credentials.json", "**/.claude.json"];

/// The `permissions` for the agents' settings: agentgw's state folder is one of their working
/// directories, so Claude Code reads there without asking — except the sign-in files, which ask.
pub fn state_dir_permissions(state: &std::path::Path) -> Value {
    let dir = state.to_string_lossy().replace('\\', "/");
    let dir = dir.trim_end_matches('/');
    // A rule's absolute path starts with `//` (one `/` would be from the settings file's folder)
    let rule_dir = if dir.starts_with('/') { format!("/{dir}") } else { format!("//{dir}") };
    let ask: Vec<String> = STATE_SECRETS
        .iter()
        .flat_map(|f| ["Read", "Edit", "Write"].map(|t| format!("{t}({rule_dir}/{f})")))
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
        let w = state_dir_permissions(std::path::Path::new("C:\\Users\\u\\AppData\\Local\\agentgw"));
        assert!(w["ask"][0].as_str().unwrap().starts_with("Read(//C:/Users/u/AppData/Local/agentgw/"), "{w}");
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
        assert!(dialog_defers_to_tool("Rule Bash(rm -rf ~/.local/state/3dm-ms365/* *) from shared project settings overrides auto mode."));
        assert!(!dialog_defers_to_tool("Dangerous rm operation on working directory or its ancestor: /x"));
        assert!(!dialog_defers_to_tool("Teach auto mode about your environment?"));
        let rows: Vec<String> = ["Yes", "Yes, and don't ask again for rm commands", "No, and tell Claude what to do differently"]
            .iter().map(|s| s.to_string()).collect();
        assert_eq!(dialog_row(&rows, true), Some(0));
        assert_eq!(dialog_row(&rows, false), Some(2));
        assert_eq!(dialog_row(&["Continue".to_string()], true), None);
    }
}
