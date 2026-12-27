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
