//! Text added to the end of every agent's system prompt (`--append-system-prompt-file`).
//!
//! **One copy, kept by the gateway.** `AGENTGW_SYSTEM_PROMPT_FILE` in the gateway's `.env` names the
//! file; the gateway reads it for itself and hands its text to every machine in each handshake
//! (`LinkFrame::Ready`), so all machines start their agents with the same words — a machine needs no
//! copy of its own to begin with. An edit to the source reaches connected machines within seconds
//! ([`SourceWatch`]), and any other machine the next time it connects. Each side keeps the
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
    let text = read_or_log(dir, SOURCE_KEY, "system prompt");
    adopt(dir, text.clone());
    text
}

/// The text of the source `key` names in `.env`. One that cannot be read is logged as `what`, and is none.
pub(crate) fn read_or_log(dir: &StateDir, key: &str, what: &str) -> Option<String> {
    read_source(dir, key).unwrap_or_else(|(path, e)| {
        LogCtx::default().error("bridge", &format!("{what}: cannot read {path} ({e}) — agents start without it"));
        None
    })
}

/// Read the source `key` names in `.env` without keeping or logging anything. `Ok(None)` = no source set;
/// `Err` names the path that could not be read.
fn read_source(dir: &StateDir, key: &str) -> Result<Option<String>, (String, std::io::Error)> {
    let named = |k: &str| {
        dir.load_env()
            .unwrap_or_default()
            .into_iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    // The output style has no setting of its own: it is the file `output-style.md` beside the rules
    // (in the same repository), so the two are found together and nothing more is set by hand.
    // That file missing is "no style", not an error
    if key == crate::output_style::SOURCE_KEY {
        let Some(rules) = named(SOURCE_KEY) else { return Ok(None) };
        let path = std::path::Path::new(&rules).with_file_name(crate::output_style::SOURCE_NAME);
        if !path.exists() {
            return Ok(None);
        }
        return read_capped(&path).map(Some).map_err(|e| (path.display().to_string(), e));
    }
    match named(key) {
        None => Ok(None),
        Some(path) => read_capped(std::path::Path::new(&path)).map(Some).map_err(|e| (path, e)),
    }
}

/// The gateway looks at its source every few seconds, so an edit reaches machines that stay
/// connected (a machine that connects later gets the text in its handshake anyway).
///
/// **A change counts once two looks in a row agree.** An editor that saves by emptying the file and
/// writing it again, or by deleting and renaming, shows a half-written or missing file for a moment;
/// handing that on would strip every machine's text until the next look.
#[derive(Default)]
pub struct SourceWatch {
    /// What the machines were last given (`None` = not looked yet: the first look only records it,
    /// since every connected machine got that text in its handshake).
    sent: Option<Option<String>>,
    /// A different text seen on the last look, waiting for a second look to agree.
    pending: Option<Option<String>>,
}

impl SourceWatch {
    /// Look at the source `key` names now. `Some(text)` = it changed: keep it and hand it to the machines.
    pub fn look(&mut self, dir: &StateDir, key: &str) -> Option<Option<String>> {
        // An unreadable source reads as none, the same as at a handshake
        self.see(read_source(dir, key).unwrap_or(None))
    }

    fn see(&mut self, now: Option<String>) -> Option<Option<String>> {
        let Some(sent) = &self.sent else {
            self.sent = Some(now);
            return None;
        };
        if *sent == now {
            self.pending = None;
            return None;
        }
        if self.pending.as_ref() == Some(&now) {
            self.pending = None;
            self.sent = Some(now.clone());
            return Some(now);
        }
        self.pending = Some(now);
        None
    }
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

    #[test]
    fn a_change_is_handed_on_once_two_looks_agree() {
        let mut w = SourceWatch::default();
        assert_eq!(w.see(Some("a".into())), None, "the first look only records");
        assert_eq!(w.see(Some("a".into())), None, "unchanged");
        assert_eq!(w.see(Some("b".into())), None, "one look is not enough");
        assert_eq!(w.see(Some("b".into())), Some(Some("b".into())));
        assert_eq!(w.see(Some("b".into())), None, "handed on once");
        // A moment of a missing file between two looks of the same text changes nothing
        assert_eq!(w.see(None), None);
        assert_eq!(w.see(Some("b".into())), None);
        // A half-written file followed by the finished one: only the finished one goes
        assert_eq!(w.see(Some("c-half".into())), None);
        assert_eq!(w.see(Some("c".into())), None);
        assert_eq!(w.see(Some("c".into())), Some(Some("c".into())));
        // The source going away for good is handed on too
        assert_eq!(w.see(None), None);
        assert_eq!(w.see(None), Some(None));
    }

    #[test]
    fn the_watch_reads_the_source_named_in_env() {
        let dir = tmp("watch");
        let src = dir.join("rules.md");
        std::fs::write(&src, "one").unwrap();
        std::fs::write(dir.join(".env"), format!("{SOURCE_KEY}={}\n", src.display())).unwrap();
        let mut w = SourceWatch::default();
        assert_eq!(w.look(&dir, SOURCE_KEY), None);
        std::fs::write(&src, "two").unwrap();
        assert_eq!(w.look(&dir, SOURCE_KEY), None);
        assert_eq!(w.look(&dir, SOURCE_KEY), Some(Some("two".into())));
        assert!(!dir.join(FILE).exists(), "looking keeps nothing; the caller adopts");
    }
}
