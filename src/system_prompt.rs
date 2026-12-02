//! Text added to the end of every agent's system prompt (`--append-system-prompt-file`).
//!
//! **One copy, kept by the gateway.** `AGENTGW_SYSTEM_PROMPT_FILE` in the gateway's `.env` names the
//! file; the gateway reads it for itself and hands its text to every machine in each handshake
//! (`LinkFrame::Ready`), so all machines start their agents with the same words — a machine needs no
//! copy of its own to begin with, and an edit reaches it the next time it connects. Each side keeps the
//! text in its state directory ([`FILE`]) and points claude there when it spawns one.
//!
//! **A missing text never stops an agent from starting**: it starts without one, and the log says so.

use crate::log::LogCtx;
use crate::state_dir::StateDir;

/// Where the text lives in the state directory.
pub const FILE: &str = "system-prompt.md";

/// The `.env` key on the gateway (or a Bridge that runs alone) naming the source file.
pub const SOURCE_KEY: &str = "AGENTGW_SYSTEM_PROMPT_FILE";

/// More than any rule sheet needs; a bigger file is a wrong path, not a longer text.
const MAX_BYTES: u64 = 64 * 1024;

/// The gateway's side: read the source named in `.env`, keep it as this Bridge's copy, and return its
/// text for the machines. `None` (no source set, or it can't be read) removes the copy, so nothing
/// stale is handed on.
pub fn load_source(dir: &StateDir) -> Option<String> {
    let source = dir
        .load_env()
        .unwrap_or_default()
        .into_iter()
        .find(|(k, _)| k == SOURCE_KEY)
        .map(|(_, v)| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let text = match &source {
        None => None,
        Some(path) => match read_capped(std::path::Path::new(path)) {
            Ok(text) => Some(text),
            Err(e) => {
                LogCtx::default().error(
                    "bridge",
                    &format!("system prompt: cannot read {path} ({e}) — agents start without it"),
                );
                None
            }
        },
    };
    adopt(dir, text.clone());
    text
}

/// Keep `text` as this Bridge's copy (`None` removes it). Logs only when the copy changes.
pub fn adopt(dir: &StateDir, text: Option<String>) {
    let path = dir.join(FILE);
    let now = std::fs::read_to_string(&path).ok();
    if now == text {
        return;
    }
    let ctx = LogCtx::default();
    match text {
        Some(t) => match dir.write_atomic(FILE, &t) {
            Ok(()) => ctx.info("bridge", &format!("system prompt: kept {} bytes at {}", t.len(), path.display())),
            Err(e) => ctx.error("bridge", &format!("system prompt: cannot write {} ({e})", path.display())),
        },
        None => {
            let _ = std::fs::remove_file(&path);
            ctx.info("bridge", "system prompt: none from the gateway — agents start without one");
        }
    }
}

/// The file to hand a claude being spawned, when there is one. Logs when there isn't.
pub fn for_spawn() -> Option<String> {
    let path = StateDir::resolve().join(FILE);
    if path.is_file() {
        Some(path.to_string_lossy().into_owned())
    } else {
        LogCtx::default().info(
            "worker",
            &format!("system prompt: no {} — starting the agent without one", path.display()),
        );
        None
    }
}

fn read_capped(path: &std::path::Path) -> std::io::Result<String> {
    let len = std::fs::metadata(path)?.len();
    if len > MAX_BYTES {
        return Err(std::io::Error::other(format!("{len} bytes, over {MAX_BYTES}")));
    }
    std::fs::read_to_string(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> StateDir {
        let d = std::env::temp_dir().join(format!("agentgw-sp-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        StateDir::at(d)
    }

    #[test]
    fn the_gateway_keeps_the_source_and_hands_it_on() {
        let dir = tmp("source");
        let src = dir.join("rules.md");
        std::fs::write(&src, "# rules\n1. write plainly\n").unwrap();
        std::fs::write(dir.join(".env"), format!("{SOURCE_KEY}={}\n", src.display())).unwrap();
        assert_eq!(load_source(&dir).as_deref(), Some("# rules\n1. write plainly\n"));
        assert_eq!(std::fs::read_to_string(dir.join(FILE)).unwrap(), "# rules\n1. write plainly\n");
    }

    #[test]
    fn a_missing_source_leaves_no_copy() {
        let dir = tmp("missing");
        std::fs::write(dir.join(FILE), "old").unwrap();
        std::fs::write(dir.join(".env"), format!("{SOURCE_KEY}=/no/such/file.md\n")).unwrap();
        assert_eq!(load_source(&dir), None);
        assert!(!dir.join(FILE).exists());
        // No key at all: the same
        std::fs::write(dir.join(FILE), "old").unwrap();
        std::fs::write(dir.join(".env"), "").unwrap();
        assert_eq!(load_source(&dir), None);
        assert!(!dir.join(FILE).exists());
    }

    #[test]
    fn a_machine_takes_what_the_gateway_sends() {
        let dir = tmp("adopt");
        adopt(&dir, Some("rules".into()));
        assert_eq!(std::fs::read_to_string(dir.join(FILE)).unwrap(), "rules");
        adopt(&dir, None);
        assert!(!dir.join(FILE).exists());
    }
}
