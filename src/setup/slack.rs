//! Checking with Slack, during setup, what the person pasted: the app's tokens. Each check answers with what is wrong and what to do about it.
//!
//! Through `curl`, which the installer needs anyway. Secrets go in on its standard input, not on its
//! command line (which other users of the machine can read).

use crate::bridge::owner_todos::{SCOPES, curl_line};
use serde_json::Value;
use std::io::Write;
use std::process::{Command, Stdio};

/// Why a check did not pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trouble {
    /// Slack was not reached, so nothing is known about the value.
    Unreachable(String),
    /// Slack said no, with this error.
    Refused(String),
}

/// One call. Returns the answer and the scopes Slack says the token has.
fn call(method: &str, token: &str, form: &[(&str, &str)]) -> Result<(Value, String), Trouble> {
    let mut config = curl_line("url", &format!("https://slack.com/api/{method}"));
    config += &curl_line("header", &format!("Authorization: Bearer {token}"));
    for (k, v) in form {
        config += &curl_line("form-string", &format!("{k}={v}"));
    }
    if form.is_empty() {
        config += &curl_line("data", "");
    }
    let lost = |e: std::io::Error| Trouble::Unreachable(format!("curl: {e}"));
    let mut child = Command::new("curl")
        .args(["-sS", "-i", "--max-time", "20", "-K", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(lost)?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(config.as_bytes()).map_err(lost)?;
    }
    let out = child.wait_with_output().map_err(lost)?;
    if !out.status.success() {
        return Err(Trouble::Unreachable(String::from_utf8_lossy(&out.stderr).trim().to_string()));
    }
    read_answer(&String::from_utf8_lossy(&out.stdout))
}

/// An answer with its headers in front (`curl -i`): a proxy adds a block of its own before Slack's.
fn read_answer(text: &str) -> Result<(Value, String), Trouble> {
    let (mut rest, mut scopes) = (text, String::new());
    while rest.starts_with("HTTP/") {
        let Some((head, body)) = rest.split_once("\r\n\r\n") else { break };
        scopes = head
            .lines()
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| k.eq_ignore_ascii_case("x-oauth-scopes"))
            .map(|(_, v)| v.trim().to_string())
            .unwrap_or_default();
        rest = body;
    }
    let v: Value = serde_json::from_str(rest.trim())
        .map_err(|_| Trouble::Unreachable(crate::t!("the answer did not come from Slack", "返ってきた物が Slack の答えではありません")))?;
    match v["ok"].as_bool() {
        Some(true) => Ok((v, scopes)),
        _ => Err(Trouble::Refused(v["error"].as_str().unwrap_or("unknown").to_string())),
    }
}

fn text(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or_default().to_string()
}

/// The bot, as its token tells it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Bot {
    pub name: String,
    pub team: String,
    pub team_id: String,
    /// Empty when Slack did not say (an app made by hand without `users:read`).
    pub app_id: String,
    /// The workspace's own address, `https://acme.slack.com/`.
    pub url: String,
    /// Permissions agentgw asks for that this app was not given.
    pub missing: Vec<String>,
}

impl Bot {
    pub fn check(token: &str) -> Result<Bot, Trouble> {
        let (v, scopes) = call("auth.test", token, &[])?;
        let app_id = call("bots.info", token, &[("bot", &text(&v, "bot_id"))])
            .map(|(b, _)| text(&b["bot"], "app_id"))
            .unwrap_or_default();
        Ok(Bot {
            name: text(&v, "user"),
            team: text(&v, "team"),
            team_id: text(&v, "team_id"),
            app_id,
            url: text(&v, "url"),
            missing: missing_scopes(&scopes),
        })
    }

    /// The page of the app's settings with its permissions and the tokens of the workspace.
    pub fn oauth_page(&self) -> String {
        match self.app_id.is_empty() {
            true => "https://api.slack.com/apps".into(),
            false => format!("https://api.slack.com/apps/{}/oauth", self.app_id),
        }
    }

    /// Opens a direct message with the bot (in the Slack app, or in the browser).
    pub fn dm_link(&self) -> Option<String> {
        (!self.app_id.is_empty()).then(|| format!("https://slack.com/app_redirect?app={}&team={}", self.app_id, self.team_id))
    }
}

/// The manifest's bot scopes that are not in Slack's list (`a,b,c`). An empty list says nothing.
fn missing_scopes(has: &str) -> Vec<String> {
    let has: Vec<&str> = has.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
    if has.is_empty() {
        return Vec::new();
    }
    let manifest: Value = serde_json::from_str(super::SlackApp::MANIFEST).unwrap_or_default();
    manifest["oauth_config"]["scopes"]["bot"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|s| !has.contains(s))
        .map(str::to_string)
        .collect()
}

/// The app token can open the connection messages come through.
pub fn check_app_token(token: &str) -> Result<(), Trouble> {
    call("apps.connections.open", token, &[]).map(|_| ())
}

/// The app an app token belongs to: `xapp-1-<app>-…`.
pub fn app_of(app_token: &str) -> Option<&str> {
    app_token.split('-').nth(2).filter(|a| a.starts_with('A') && a.len() > 6)
}

/// Whose user token it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Person {
    pub id: String,
    pub name: String,
    pub team: String,
    pub team_id: String,
}

impl Person {
    /// The person, once their To-do list can be reached with the token.
    pub fn check(token: &str) -> Result<Person, Trouble> {
        let (v, scopes) = call("auth.test", token, &[])?;
        if lacks_todos(&scopes) {
            return Err(Trouble::Refused("missing_scope".into()));
        }
        // Some workspaces don't have it (`feature_not_enabled`)
        call("todos.list", token, &[("limit", "1")])?;
        Ok(Person { id: text(&v, "user_id"), name: text(&v, "user"), team: text(&v, "team"), team_id: text(&v, "team_id") })
    }
}

/// A user token's permissions, as Slack lists them. An empty list says nothing.
fn lacks_todos(scopes: &str) -> bool {
    let has: Vec<&str> = scopes.split(',').map(str::trim).collect();
    !scopes.is_empty() && SCOPES.iter().any(|s| !has.contains(s))
}

/// The channels the bot is in, as (id, name).
pub fn channels(bot_token: &str) -> Result<Vec<(String, String)>, Trouble> {
    let (mut found, mut cursor) = (Vec::new(), String::new());
    loop {
        let (v, _) = call(
            "users.conversations",
            bot_token,
            &[("types", "public_channel,private_channel"), ("exclude_archived", "true"), ("limit", "500"), ("cursor", &cursor)],
        )?;
        found.extend(v["channels"].as_array().into_iter().flatten().map(|c| (text(c, "id"), text(c, "name"))));
        cursor = text(&v["response_metadata"], "next_cursor");
        if cursor.is_empty() {
            return Ok(found);
        }
    }
}

/// What to tell the person about a bot token that did not pass.
pub fn bot_advice(t: &Trouble) -> String {
    match t {
        Trouble::Unreachable(why) => unreachable(why),
        Trouble::Refused(e) if matches!(e.as_str(), "account_inactive" | "token_revoked" | "token_expired") => crate::t!(
            "This token no longer works: the app was removed from the workspace, or the token was replaced. Press Install App again and copy the new one.",
            "このトークンはもう使えません(アプリがワークスペースから外されたか、トークンが作り直されています)。もう一度 Install App を押して、新しい方をコピーしてください。"
        ),
        Trouble::Refused(e) if e == "invalid_auth" => crate::t!(
            "Slack doesn't know this token. Copy it again with the Copy button, so that nothing is missing at the end.",
            "Slack がこのトークンを知らないと答えました。終わりが欠けないように、Copy ボタンでもう一度コピーしてください。"
        ),
        Trouble::Refused(e) => crate::t!("Slack didn't accept this token ({e}).", "Slack がこのトークンを受け付けませんでした({e})。"),
    }
}

/// The same for a user token. `page`: [`Bot::oauth_page`].
pub fn user_advice(t: &Trouble, page: &str) -> String {
    let scopes = SCOPES.join(", ");
    match t {
        Trouble::Refused(e) if e == "feature_not_enabled" => crate::t!(
            "Slack doesn't let apps use the To-do list in this workspace (feature_not_enabled). Press Enter to skip; everything else works without it.",
            "このワークスペースでは、アプリから To-do を使えないと Slack が答えました(feature_not_enabled)。Enter でスキップしてください。ほかの機能は、これが無くても動きます。"
        ),
        Trouble::Refused(e) if e == "missing_scope" => crate::t!(
            "This token lacks a permission for the To-do list. Open {page}\n    \
             Under User Token Scopes, add {scopes}. Then press Reinstall → Allow, and copy the User OAuth Token again.",
            "このトークンには、To-do のための権限が足りません。{page} を開いてください。\n    \
             User Token Scopes に {scopes} を足し、Reinstall → 許可する(Allow)と押してから、User OAuth Token をコピーし直します。"
        ),
        other => bot_advice(other),
    }
}

/// The same for an app token.
pub fn app_advice(t: &Trouble) -> String {
    match t {
        Trouble::Refused(e) if matches!(e.as_str(), "missing_scope" | "no_permission") => crate::t!(
            "This token can't open a connection. Generate a new one, and add the scope connections:write before pressing Generate.",
            "このトークンでは接続できません。新しいトークンを作り直し、Generate を押す前に connections:write を足してください。"
        ),
        Trouble::Refused(e) if matches!(e.as_str(), "invalid_auth" | "token_revoked" | "not_allowed_token_type") => crate::t!(
            "Slack doesn't know this token. Copy it again from App-Level Tokens (click the token's name to see it).",
            "Slack がこのトークンを知らないと答えました。App-Level Tokens でトークンの名前を押して、もう一度コピーしてください。"
        ),
        Trouble::Refused(e) => crate::t!("Slack didn't accept this token ({e}).", "Slack がこのトークンを受け付けませんでした({e})。"),
        Trouble::Unreachable(why) => unreachable(why),
    }
}

pub fn unreachable(why: &str) -> String {
    crate::t!(
        "Couldn't reach Slack from this machine: {why}",
        "このマシンから Slack につながりませんでした: {why}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_answer_is_read_past_a_proxys_headers() {
        let (v, scopes) = read_answer(
            "HTTP/1.1 200 Connection established\r\n\r\nHTTP/2 200\r\nx-oauth-scopes: chat:write,im:read\r\n\r\n{\"ok\":true,\"team\":\"Acme\"}",
        )
        .unwrap();
        assert_eq!((v["team"].as_str(), scopes.as_str()), (Some("Acme"), "chat:write,im:read"));
        assert_eq!(read_answer("HTTP/2 200\r\n\r\n{\"ok\":false,\"error\":\"invalid_auth\"}"), Err(Trouble::Refused("invalid_auth".into())));
        // A captive portal or a company's proxy answers with a page
        assert!(matches!(read_answer("HTTP/1.1 200 OK\r\n\r\n<html>"), Err(Trouble::Unreachable(_))));
    }

    #[test]
    fn an_app_made_by_hand_is_told_which_permissions_are_missing() {
        assert!(missing_scopes("").is_empty(), "Slack said nothing");
        let missing = missing_scopes("chat:write,im:history");
        assert!(missing.contains(&"app_mentions:read".to_string()) && !missing.contains(&"chat:write".to_string()), "{missing:?}");
    }

    #[test]
    fn a_user_token_needs_both_permissions_for_the_to_do_list() {
        assert!(lacks_todos("todos:read") && lacks_todos("identify,chat:write"));
        assert!(!lacks_todos("identify,todos:read,todos:write") && !lacks_todos(""));
        let told = |e: &str| user_advice(&Trouble::Refused(e.into()), "https://page.example");
        assert!(told("missing_scope").contains("https://page.example") && told("missing_scope").contains("todos:read, todos:write"));
        assert!(told("feature_not_enabled").contains("in this workspace"));
    }

    #[test]
    fn the_app_is_read_off_its_token() {
        assert_eq!(app_of("xapp-1-A0EXAMPLE1-123-abc"), Some("A0EXAMPLE1"));
        assert_eq!(app_of("xapp-nonsense"), None);
    }

    #[test]
    fn the_direct_message_link_names_the_app_and_the_workspace() {
        let bot = Bot { app_id: "A1".into(), team_id: "T1".into(), ..Default::default() };
        assert_eq!(bot.dm_link().unwrap(), "https://slack.com/app_redirect?app=A1&team=T1");
        assert_eq!(Bot::default().dm_link(), None);
    }
}
