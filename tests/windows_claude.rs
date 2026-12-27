//! **On a real Windows PC, with real psmux and Claude Code**: started in the home folder, whose trust
//! question comes up every time, Claude stays and is given the first message whole. What it was given
//! shows in what it sends to `ANTHROPIC_BASE_URL` (point it at a server that records it).
//!
//! Build with `cargo zigbuild --test windows_claude --target x86_64-pc-windows-gnullvm`, copy the
//! program to a PC with no agentgw running, set `AGENTGW_TEST_SESSION` to a new UUID and run it with
//! `--ignored --nocapture`. `AGENTGW_TEST_CWD` starts it in another folder.
#![cfg(windows)]

use agentgw::agent::claude::Claude;
use agentgw::agent::{Agent, SessionId, SpawnOutcome, SpawnReq, WorkerState};
use agentgw::log::LogCtx;

#[tokio::test]
#[ignore = "starts psmux and Claude Code"]
async fn claude_starts_at_home_with_its_first_message() {
    let dir = std::env::temp_dir().join("agentgw-windows-claude");
    std::fs::create_dir_all(&dir).unwrap();
    let put = |name: &str, text: &str| {
        std::fs::write(dir.join(name), text).unwrap();
        dir.join(name).to_string_lossy().into_owned()
    };
    let sid = SessionId::from(std::env::var("AGENTGW_TEST_SESSION").expect("a new UUID"));
    let c = Claude::real();
    let w = Agent::spawn(
        &c,
        &SpawnReq {
            window: sid.window_name(),
            session_id: sid,
            cwd: std::env::var("AGENTGW_TEST_CWD").or_else(|_| std::env::var("USERPROFILE")).expect("a folder"),
            prompt: Some("<channel source=\"a:b\" folder=\"C:\\x\\\">\n日本語の本文 \"引用\" END-OF-BODY\n</channel>".into()),
            resume_from: None,
            fork: false,
            state: WorkerState::Absent,
            hooks_file: put("hooks.json", "{}"),
            mcp_config: put("mcp.json", r#"{"mcpServers":{}}"#),
            moved_from: None,
            config_dir: None,
        },
    )
    .expect("spawn");
    let out = Agent::watch_spawn_screens(&c, &w, 25_000, 500, &LogCtx::default()).await;
    println!("outcome: {out:?}\n{}", c.screen_tail(&w).unwrap_or_default());
    assert_ne!(out, SpawnOutcome::Exited, "Claude exited");
}

/// `login` gets as far as the sign-in link with no Claude Code on the PATH (run it with a PATH that
/// has none). It signs in to a throwaway folder, and nobody opens the link: nothing changes.
#[tokio::test]
#[ignore = "starts psmux and Claude Code"]
async fn a_sign_in_shows_its_link() {
    let on_path = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).any(|d| d.join("claude.exe").is_file());
    let dir = std::env::temp_dir().join("agentgw-windows-login");
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.to_string_lossy().into_owned();
    let c = Claude::real();
    let status = Agent::auth_status(&c, Some(dir.clone())).await;
    Agent::login_begin(&c, "test", &std::env::var("USERPROFILE").unwrap(), Some(&dir)).expect("the sign-in window");
    let mut url = None;
    for _ in 0..20 {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        url = Agent::login_url(&c, "test");
        if url.is_some() {
            break;
        }
    }
    let screen = Agent::login_screen(&c, "test");
    Agent::login_kill(&c, "test");
    let _ = std::fs::remove_dir_all(&dir);
    println!("claude.exe on the PATH: {on_path}\ncommand: {}\nstatus: {status:?}", Agent::sign_in_command(&c, Some(&dir)));
    // The link itself is a sign-in in progress: only its start is shown
    println!("link: {:?}", url.as_deref().and_then(|u| u.split('?').next()));
    assert!(url.is_some(), "no link; the screen:\n{screen}");
    assert_eq!(status.map(|s| s.logged_in), Some(false), "auth status did not answer");
}
