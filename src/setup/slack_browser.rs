//! Signing in to Slack in a browser window of agentgw's own, when this machine has a screen: the person
//! signs in as usual, and agentgw reads the sign-in from that window. Nothing to look for or copy.
//!
//! The window is a Chrome (or a browser built on it) with an empty profile in a private folder, driven
//! over its debugging port on this machine. The window, the profile and everything in it are gone when
//! this returns; what was read is kept by the caller.

use crate::bridge::owner_todos::Login;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

/// How long the person has to sign in (a code by mail, a password manager, two factors).
const SIGN_IN_WITHIN: Duration = Duration::from_secs(15 * 60);
/// How long the browser has to start answering.
const STARTS_WITHIN: Duration = Duration::from_secs(20);
const LOOK_EVERY: Duration = Duration::from_secs(1);

const NAMES: [&str; 8] = [
    "google-chrome", "google-chrome-stable", "chromium", "chromium-browser", "microsoft-edge", "microsoft-edge-stable",
    "brave-browser", "chrome",
];
const MAC_APPS: [&str; 4] = [
    "Google Chrome.app/Contents/MacOS/Google Chrome",
    "Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
    "Brave Browser.app/Contents/MacOS/Brave Browser",
    "Chromium.app/Contents/MacOS/Chromium",
];

/// Whether a window opened here is in front of the person: a screen, and not an ssh session (on a Mac,
/// a window opened over ssh appears on the Mac).
fn has_screen(ssh: bool, display: bool) -> bool {
    !ssh && (cfg!(target_os = "macos") || display)
}

/// A browser this can use, if a window opened here would be seen.
pub fn find() -> Option<PathBuf> {
    let set = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
    if !has_screen(set("SSH_CONNECTION"), set("DISPLAY") || set("WAYLAND_DISPLAY")) {
        return None;
    }
    if cfg!(target_os = "macos") {
        let folders = [PathBuf::from("/Applications"), PathBuf::from(crate::state_dir::StateDir::home()).join("Applications")];
        return folders.iter().flat_map(|f| MAC_APPS.iter().map(move |a| f.join(a))).find(|p| p.exists());
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).flat_map(|d| NAMES.iter().map(move |n| d.join(n))).find(|p| p.is_file())
}

/// Removes the profile, whatever way this ends. The browser is ended first (`kill_on_drop` alone does
/// not wait, and a browser still closing writes into the folder again).
struct Window {
    child: tokio::process::Child,
    profile: PathBuf,
}

impl Window {
    async fn close(mut self) {
        let _ = self.child.kill().await;
        let _ = tokio::time::timeout(Duration::from_secs(5), self.child.wait()).await;
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
        for _ in 0..20 {
            if std::fs::remove_dir_all(&self.profile).is_ok() || !self.profile.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Opens `workspace` (`https://acme.slack.com/`) in a window of its own and waits for the sign-in.
/// `Err` says why there is none.
pub async fn sign_in(browser: &Path, private: &Path, workspace: &str, team_id: &str) -> Result<Login, String> {
    let profile = private.join("slack-sign-in");
    let _ = std::fs::remove_dir_all(&profile);
    crate::state_dir::private_dir(&profile).map_err(|e| format!("{}: {e}", profile.display()))?;
    let child = tokio::process::Command::new(browser)
        .arg(format!("--user-data-dir={}", profile.display()))
        .args(["--remote-debugging-port=0", "--no-first-run", "--no-default-browser-check", "--new-window"])
        .arg(workspace)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("{}: {e}", browser.display()))?;
    let mut window = Window { child, profile };
    let got = tokio::select! {
        r = watch(&mut window, team_id) => r,
        // Ctrl-C: leave through here, so that the profile goes too
        _ = tokio::signal::ctrl_c() => Err(crate::t!("stopped", "中止しました")),
    };
    window.close().await;
    got
}

async fn watch(window: &mut Window, team_id: &str) -> Result<Login, String> {
    let port_file = window.profile.join("DevToolsActivePort");
    let started = std::time::Instant::now();
    let port = loop {
        if let Some(p) = std::fs::read_to_string(&port_file).ok().and_then(|t| t.lines().next()?.parse::<u16>().ok()) {
            break p;
        }
        if started.elapsed() > STARTS_WITHIN || !matches!(window.child.try_wait(), Ok(None)) {
            return Err(crate::t!("the browser did not start", "ブラウザーが起動しませんでした"));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let mut sent_to_client = false;
    while started.elapsed() < SIGN_IN_WITHIN {
        tokio::time::sleep(LOOK_EVERY).await;
        if !matches!(window.child.try_wait(), Ok(None)) {
            return Err(crate::t!("the window was closed before the sign-in finished", "サインインが終わる前に、ウィンドウが閉じられました"));
        }
        // A page that is loading or closing does not answer: look again
        for tab in tabs(port).await.unwrap_or_default() {
            let Ok(found) = look(&tab, team_id).await else { continue };
            match found {
                Found { token: Some(token), cookie: Some(cookie), .. } => return Ok(Login { token, cookie }),
                // Signed in, but Slack stays on a page that offers its desktop app: open the web client, which
                // is what puts the token there
                Found { token: None, cookie: Some(_), signed_in_page: true } if !sent_to_client => {
                    sent_to_client = true;
                    let _ = ask(&tab, "Page.navigate", json!({ "url": format!("https://app.slack.com/client/{team_id}") })).await;
                }
                _ => {}
            }
        }
    }
    Err(crate::t!("nobody signed in within 15 minutes", "15分以内にサインインされませんでした"))
}

/// The web-socket addresses of the pages open in the window.
async fn tabs(port: u16) -> Result<Vec<String>, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let read = async {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
        s.write_all(format!("GET /json/list HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n").as_bytes()).await?;
        let (mut all, mut buf) = (Vec::new(), [0u8; 8192]);
        // The browser may keep the connection open: stop once the list is whole
        loop {
            let n = s.read(&mut buf).await?;
            all.extend_from_slice(&buf[..n]);
            let list = body(&all);
            if n == 0 || list.is_some() {
                return std::io::Result::Ok(list);
            }
        }
    };
    let list = tokio::time::timeout(Duration::from_secs(5), read).await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
    Ok(list
        .as_ref()
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|t| t["type"] == "page")
        .filter_map(|t| t["webSocketDebuggerUrl"].as_str().map(str::to_string))
        .collect())
}

fn body(answer: &[u8]) -> Option<Value> {
    let text = String::from_utf8_lossy(answer);
    serde_json::from_str(text.split_once("\r\n\r\n")?.1.trim()).ok()
}

/// One question to a page.
async fn ask(tab: &str, method: &str, params: Value) -> Result<Value, String> {
    let work = async {
        let (mut ws, _) = tokio_tungstenite::connect_async(tab).await.map_err(|e| e.to_string())?;
        let q = json!({ "id": 1, "method": method, "params": params }).to_string();
        ws.send(Message::text(q)).await.map_err(|e| e.to_string())?;
        while let Some(m) = ws.next().await {
            let m = m.map_err(|e| e.to_string())?;
            let Ok(v) = serde_json::from_str::<Value>(m.to_text().unwrap_or_default()) else { continue };
            if v["id"] == 1 {
                return Ok(v["result"].clone());
            }
        }
        Err("closed".to_string())
    };
    tokio::time::timeout(Duration::from_secs(5), work).await.map_err(|e| e.to_string())?
}

struct Found {
    token: Option<String>,
    cookie: Option<String>,
    /// The page is one of Slack's own, past the sign-in form.
    signed_in_page: bool,
}

async fn look(tab: &str, team_id: &str) -> Result<Found, String> {
    let cookies = ask(tab, "Network.getCookies", json!({ "urls": ["https://app.slack.com/", "https://slack.com/"] })).await?;
    let cookie = cookies["cookies"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|c| c["name"] == "d" && c["value"].as_str().is_some_and(|v| v.starts_with("xoxd-")))
        .and_then(|c| c["value"].as_str())
        .map(str::to_string);
    // The web client keeps one token per workspace, under the workspace's ID
    let script = format!(
        "(() => {{ const at = {{ host: location.hostname, path: location.pathname, token: '' }}; \
         try {{ const t = (JSON.parse(localStorage.localConfig_v2 || '{{}}').teams || {{}})[{}]; at.token = (t && t.token) || ''; }} catch (e) {{}} \
         return JSON.stringify(at); }})()",
        json!(team_id)
    );
    let answer = ask(tab, "Runtime.evaluate", json!({ "expression": script, "returnByValue": true })).await?;
    let at: Value = serde_json::from_str(answer["result"]["value"].as_str().unwrap_or("{}")).unwrap_or_default();
    let host = at["host"].as_str().unwrap_or_default();
    let path = at["path"].as_str().unwrap_or_default();
    Ok(Found {
        token: at["token"].as_str().filter(|t| t.starts_with("xoxc-")).map(str::to_string),
        cookie,
        signed_in_page: host.ends_with("slack.com") && host != "app.slack.com" && !path.contains("signin"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_over_ssh_is_not_in_front_of_the_person() {
        assert!(!has_screen(true, true));
        assert!(has_screen(false, true));
        assert_eq!(has_screen(false, false), cfg!(target_os = "macos"));
    }

    #[test]
    fn the_list_of_pages_is_read_once_it_is_whole() {
        assert_eq!(body(b"HTTP/1.1 200 OK\r\n\r\n[{\"type\":"), None);
        assert_eq!(body(b"HTTP/1.1 200 OK\r\n\r\n[]").unwrap(), json!([]));
    }
}
