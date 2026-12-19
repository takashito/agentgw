//! The Claude Code output style every agent runs with: how to write to the Owner.
//!
//! An output style is Claude Code's own setting for this: its text goes to the model with every
//! request, where the end of the system prompt (`system_prompt`) is read once and loses its hold
//! over a long run of work.
//!
//! **Handed over as a plugin of agentgw's own, not written into anyone's settings.** The style sits in
//! a small plugin folder in the state directory ([`DIR`]), and claude is pointed there with
//! `--plugin-dir` when it is started. `force-for-plugin` makes the style apply by itself, over an
//! `outputStyle` in the user's or a folder's settings. So a new machine or folder needs nothing
//! installed, and a `claude` a person starts is left alone.
//!
//! **One copy, kept by the gateway**, the same way as the system prompt text: the file
//! `output-style.md` beside the gateway's rules file (`AGENTGW_SYSTEM_PROMPT_FILE`) — no setting of its
//! own. Each machine gets its text at the handshake and after an edit. Claude Code reads a style when it starts, so an agent already running takes it the next time
//! it is started or woken. No source (or an empty one) = agents run without it.

use crate::log::LogCtx;
use crate::state_dir::StateDir;

/// Which source this is, for [`crate::system_prompt::read_or_log`] (not a setting: there is none).
pub const SOURCE_KEY: &str = "output style";
/// The source's file name, in the same folder as the rules file.
pub const SOURCE_NAME: &str = "output-style.md";

/// The plugin folder in the state directory.
const DIR: &str = "output-style";
const STYLE: &str = "output-style/output-styles/agentgw.md";
const MANIFEST: &str = "output-style/.claude-plugin/plugin.json";
const MANIFEST_TEXT: &str = r#"{"name": "agentgw-style", "version": "1.0.0", "description": "How agents started by agentgw write"}"#;

/// The gateway's side: read the source, keep it as this Bridge's plugin, and return its text for the
/// machines.
pub fn load_source(dir: &StateDir) -> Option<String> {
    let text = crate::system_prompt::read_or_log(dir, SOURCE_KEY, "output style");
    adopt(dir, text.clone());
    text
}

/// Keep `text` as this Bridge's plugin (`None` removes it). Logs only when it changes.
pub fn adopt(dir: &StateDir, text: Option<String>) {
    let ctx = LogCtx::default();
    let now = std::fs::read_to_string(dir.join(STYLE)).ok();
    match text.filter(|t| !t.trim().is_empty()).map(|t| applied_by_itself(&t)) {
        Some(style) => {
            if now.as_deref() == Some(style.as_str()) && dir.join(MANIFEST).is_file() {
                return;
            }
            // The style last: it is what `for_spawn` looks for
            let kept = [(MANIFEST, MANIFEST_TEXT), (STYLE, style.as_str())].into_iter().try_for_each(|(file, body)| dir.write_atomic(file, body));
            match kept {
                Ok(()) => ctx.info("bridge", &format!("output style: kept {} bytes at {}", style.len(), dir.join(STYLE).display())),
                Err(e) => ctx.error("bridge", &format!("output style: cannot write {} ({e})", dir.join(DIR).display())),
            }
        }
        None if now.is_some() => {
            let _ = std::fs::remove_dir_all(dir.join(DIR));
            ctx.info("bridge", "output style: none from the gateway — agents start without one");
        }
        None => {}
    }
}

/// The plugin folder to hand a claude being started, when there is a style.
pub fn for_spawn() -> Option<String> {
    let dir = StateDir::resolve();
    dir.join(STYLE).is_file().then(|| dir.join(DIR).to_string_lossy().into_owned())
}

/// The words of the style agents are started with now (its body, without the front matter), to
/// tell an agent still running on an older one (or none). `None` = no style.
pub fn current_words() -> Option<String> {
    let text = std::fs::read_to_string(StateDir::resolve().join(STYLE)).ok()?;
    Some(body(&text).to_string())
}

/// A style's body: what Claude Code sends the model, and records as the style's `prompt`.
pub fn body(text: &str) -> &str {
    let rest = text.strip_prefix("---\n").and_then(|r| r.split_once("\n---\n").map(|(_, b)| b));
    rest.unwrap_or(text).trim()
}

/// The style with `force-for-plugin: true` in its front matter: without it a plugin's style is only
/// one more choice in the menu.
fn applied_by_itself(text: &str) -> String {
    let text = text.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    match text.strip_prefix("---\n") {
        Some(rest) => format!("---\nforce-for-plugin: true\n{rest}"),
        None => format!("---\nforce-for-plugin: true\nkeep-coding-instructions: true\n---\n{text}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_body_is_what_follows_the_front_matter() {
        assert_eq!(body("---\nname: a\n---\nAnswer first.\n"), "Answer first.");
        assert_eq!(body("Answer first.\n"), "Answer first.");
        assert_eq!(body(&applied_by_itself("No front matter.")), "No front matter.");
    }

    fn tmp(name: &str) -> StateDir {
        let d = std::env::temp_dir().join(format!("agentgw-os-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        StateDir::at(d)
    }

    #[test]
    fn the_source_becomes_a_plugin_whose_style_applies_by_itself() {
        let dir = tmp("source");
        let src = dir.join(SOURCE_NAME);
        let text = "---\nname: plain\nkeep-coding-instructions: true\n---\nAnswer first.\n";
        std::fs::write(&src, text).unwrap();
        std::fs::write(dir.join(".env"), format!("{}={}\n", crate::system_prompt::SOURCE_KEY, dir.join("rules.md").display())).unwrap();
        assert_eq!(load_source(&dir).as_deref(), Some(text), "machines get the source as it is");
        assert_eq!(
            std::fs::read_to_string(dir.join(STYLE)).unwrap(),
            "---\nforce-for-plugin: true\nname: plain\nkeep-coding-instructions: true\n---\nAnswer first.\n"
        );
        let manifest: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join(MANIFEST)).unwrap()).unwrap();
        assert_eq!(manifest["name"], "agentgw-style");
    }

    #[test]
    fn no_style_from_the_gateway_removes_the_plugin() {
        for gone in [None, Some(" \n".to_string())] {
            let dir = tmp("gone");
            adopt(&dir, Some("Answer first.".into()));
            assert!(dir.join(STYLE).is_file());
            adopt(&dir, gone);
            assert!(!dir.join(DIR).exists());
        }
    }

    #[test]
    fn a_style_without_front_matter_keeps_the_coding_instructions() {
        assert_eq!(applied_by_itself("Answer first."), "---\nforce-for-plugin: true\nkeep-coding-instructions: true\n---\nAnswer first.");
        assert!(applied_by_itself("---\r\nname: x\r\n---\r\ny").starts_with("---\nforce-for-plugin: true\nname: x\n---\n"));
    }
}
