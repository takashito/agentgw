//! Running a scheduled task's check program on this machine ([`crate::schedule_check`]): in the task's
//! folder, as the user agentgw runs as, with no standard input, no shell, and none of agentgw's own
//! `AGENTGW_` settings in its environment. It is stopped — with every process it started — when it
//! takes longer than its time, and what it writes is kept within limits.

use crate::schedule_check::{OUTPUT_MAX, RawRun, STDERR_KEPT};
use std::collections::HashSet;
use std::sync::Mutex;
use tokio::io::AsyncReadExt;

/// The process (group) IDs of the checks running now, so they can be stopped when agentgw stops.
static RUNNING: Mutex<Option<HashSet<u32>>> = Mutex::new(None);

fn running(add: Option<u32>, remove: Option<u32>) -> Vec<u32> {
    let mut g = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
    let set = g.get_or_insert_with(HashSet::new);
    if let Some(a) = add {
        set.insert(a);
    }
    if let Some(r) = remove {
        set.remove(&r);
    }
    set.iter().copied().collect()
}

/// Stop every check program running now (agentgw is stopping or being replaced).
pub fn stop_all() {
    for pid in running(None, None) {
        kill_tree(pid);
    }
}

/// Stop a check program and every process it started.
fn kill_tree(pid: u32) {
    #[cfg(unix)]
    {
        // Its own process group (`process_group(0)`): the group's ID is its own
        let _ = std::process::Command::new("kill").args(["-KILL", "--", &format!("-{pid}")]).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill").args(["/T", "/F", "/PID", &pid.to_string()]).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
    }
}

/// What the gateway is told when a folder is not there (read back by the gateway's words).
pub const FOLDER_MISSING: &str = "the folder is missing";

/// Run `command` in `folder` (empty = the home folder) for at most `timeout_seconds`.
pub async fn run(folder: &str, command: &[String], timeout_seconds: u64) -> RawRun {
    run_up_to(folder, command, timeout_seconds, OUTPUT_MAX).await
}

/// [`run`] for a program that may write up to `output_max` bytes to standard output.
pub async fn run_up_to(folder: &str, command: &[String], timeout_seconds: u64, output_max: usize) -> RawRun {
    let cwd = if folder.is_empty() { crate::bridge::Host::home() } else { folder.to_string() };
    if !std::path::Path::new(&cwd).is_dir() {
        return RawRun { start_error: Some(FOLDER_MISSING.into()), ..Default::default() };
    }
    let Some(first) = command.first() else {
        return RawRun { start_error: Some("no program".into()), ..Default::default() };
    };
    // A relative path with a folder in it is found from the folder the program runs in
    let program = if (first.contains('/') || first.contains('\\')) && std::path::Path::new(first).is_relative() {
        std::path::Path::new(&cwd).join(first).to_string_lossy().into_owned()
    } else {
        first.clone()
    };
    let mut cmd = tokio::process::Command::new(&program);
    cmd.args(&command[1..])
        .current_dir(&cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("AGENTGW_") {
            cmd.env_remove(&k);
        }
    }
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return RawRun { start_error: Some(format!("{program}: {e}")), ..Default::default() },
    };
    let pid = child.id();
    if let Some(p) = pid {
        running(Some(p), None);
    }
    let mut out = child.stdout.take();
    let mut err = child.stderr.take();
    let read_out = async {
        let mut kept = Vec::new();
        let mut total = 0usize;
        if let Some(o) = out.as_mut() {
            let mut buf = [0u8; 8192];
            while let Ok(n) = o.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                total += n;
                if kept.len() < output_max + 1 {
                    let room = output_max + 1 - kept.len();
                    kept.extend_from_slice(&buf[..n.min(room)]);
                }
            }
        }
        (kept, total > output_max)
    };
    let read_err = async {
        let mut tail: Vec<u8> = Vec::new();
        if let Some(e) = err.as_mut() {
            let mut buf = [0u8; 8192];
            while let Ok(n) = e.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                tail.extend_from_slice(&buf[..n]);
                if tail.len() > STDERR_KEPT * 8 {
                    tail.drain(..tail.len() - STDERR_KEPT * 4);
                }
            }
        }
        tail
    };
    let all = async { tokio::join!(read_out, read_err, child.wait()) };
    let got = tokio::time::timeout(std::time::Duration::from_secs(timeout_seconds), all).await;
    let raw = match got {
        Ok(((stdout, too_long), stderr, status)) => {
            // Anything it left running goes with it
            if let Some(p) = pid {
                kill_tree(p);
            }
            RawRun {
                start_error: None,
                timed_out: false,
                exit_code: status.ok().and_then(|s| s.code()),
                stdout: String::from_utf8_lossy(&stdout).into_owned(),
                too_long,
                stderr_tail: tail_of(&stderr),
            }
        }
        Err(_) => {
            if let Some(p) = pid {
                kill_tree(p);
            }
            let _ = child.kill().await;
            RawRun { timed_out: true, ..Default::default() }
        }
    };
    if let Some(p) = pid {
        running(None, Some(p));
    }
    raw
}

/// The end of standard error, with tokens hidden.
fn tail_of(bytes: &[u8]) -> String {
    let s = String::from_utf8_lossy(bytes);
    let s = crate::bridge::activity::redact(&s);
    let n = s.chars().count();
    s.chars().skip(n.saturating_sub(STDERR_KEPT)).collect()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(script: &str) -> Vec<String> {
        vec!["sh".into(), "-c".into(), script.into()]
    }

    #[tokio::test]
    async fn a_program_that_ends() {
        let r = run("", &sh("echo '{\"items\":[]}'; echo oops >&2"), 10).await;
        assert_eq!(r.exit_code, Some(0));
        assert_eq!(r.stdout.trim(), "{\"items\":[]}");
        assert_eq!(r.stderr_tail.trim(), "oops");
        assert!(!r.timed_out && !r.too_long && r.start_error.is_none());
        let r = run("", &sh("exit 3"), 10).await;
        assert_eq!(r.exit_code, Some(3));
    }

    #[tokio::test]
    async fn a_program_that_does_not_end_is_stopped_with_its_children() {
        let dir = std::env::temp_dir().join(format!("check-run-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mark = dir.join("grandchild-alive");
        let script = format!("(sleep 2; touch {}) & sleep 30", mark.display());
        let t0 = std::time::Instant::now();
        let r = run(dir.to_str().unwrap(), &sh(&script), 1).await;
        assert!(r.timed_out);
        assert!(t0.elapsed().as_secs() < 5, "{:?}", t0.elapsed());
        tokio::time::sleep(std::time::Duration::from_millis(2_500)).await;
        assert!(!mark.exists(), "the grandchild was stopped too");
        assert!(running(None, None).is_empty());
    }

    #[tokio::test]
    async fn a_lot_of_output_is_cut() {
        let r = run("", &sh("head -c 300000 /dev/zero | tr '\\0' a"), 10).await;
        assert!(r.too_long);
        assert_eq!(r.stdout.len(), OUTPUT_MAX + 1);
        assert_eq!(r.exit_code, Some(0));
    }

    #[tokio::test]
    async fn missing_programs_and_folders() {
        let r = run("", &["/no/such/program".into()], 10).await;
        assert!(r.start_error.is_some());
        let r = run("/no/such/folder", &sh("true"), 10).await;
        assert_eq!(r.start_error.as_deref(), Some(FOLDER_MISSING));
    }

    #[tokio::test]
    async fn relative_programs_are_found_in_the_folder_and_agentgw_settings_are_not_passed() {
        let dir = std::env::temp_dir().join(format!("check-run-rel-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("tools")).unwrap();
        let p = dir.join("tools/x.sh");
        std::fs::write(&p, "#!/bin/sh\nenv | grep -c '^AGENTGW_' || true\npwd\n").unwrap();
        #[allow(clippy::permissions_set_readonly_false)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // SAFETY: the variable is only read by the child started below
        unsafe { std::env::set_var("AGENTGW_CHECK_RUN_TEST", "secret") };
        let r = run(dir.to_str().unwrap(), &["tools/x.sh".into()], 10).await;
        let lines: Vec<&str> = r.stdout.lines().collect();
        assert_eq!(lines.first(), Some(&"0"), "{}", r.stdout);
        assert!(lines.get(1).is_some_and(|l| l.ends_with(&format!("check-run-rel-{}", std::process::id()))), "{}", r.stdout);
    }
}
