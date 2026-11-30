//! A program on the gateway's host posts **one line to the top of a chain of asks**, without going
//! through any agent: `agentgw notify --from <channel>:<thread_ts> --text "…"`.
//!
//! Something a person is waiting on (a sign-in that was received, say) used to reach them only after
//! every agent up the chain had woken, read it and passed it on: minutes for a line that needs none of
//! them. Here the gateway follows the asks up from `--from` to the thread a person started, and posts
//! the line there. The threads in between get nothing, and no agent is woken (the bot's own posts are
//! not delivered to agents). A thread nobody asked is its own top.
//!
//! What is posted is masked like the activity lines (anything that looks like a secret), and the same
//! line to the same thread within [`REPEAT_MS`] is posted once.
//!
//! Switched by `AGENTGW_DIRECT_NOTIFY` in the gateway's `.env`: `off` (the default — refused),
//! `observe` (nothing is posted; where it would go is written to the log and answered), `on`.
//! Read at each call, so changing it needs no restart.

use super::*;
use crate::bridge::asks::Switch;
use serde::{Deserialize, Serialize};

pub const MODE_KEY: &str = "AGENTGW_DIRECT_NOTIFY";
/// The same line to the same thread within this long is posted once.
pub const REPEAT_MS: u64 = 10 * 60 * 1000;
/// Longer lines are cut: this is one line for a person, not a report.
const MAX_CHARS: usize = 1000;

/// One request from the CLI (`POST /notify`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifyRequest {
    pub from_channel: String,
    pub from_thread: String,
    pub text: String,
}

/// Where the line goes: the top of the chain above `channel`/`thread` (closed links followed too —
/// a closed exchange does not make the person at the top stop waiting), or the thread itself when
/// nobody asked it.
pub fn top_of(rows: &HashMap<String, (String, crate::bridge::state::AskedFrom)>, channel: &str, thread: &str) -> (String, String) {
    crate::bridge::asks::notify_targets_closed_too(rows, channel, thread)
        .into_iter()
        .find(|t| t.mention_owner)
        .map(|t| (t.channel, t.thread_ts))
        .unwrap_or_else(|| (channel.to_string(), thread.to_string()))
}

/// The line as posted: masked, cut, and saying which channel it came from.
pub fn line(from_label: &str, text: &str) -> String {
    let text = crate::bridge::activity::redact(text.trim());
    let cut: String = text.chars().take(MAX_CHARS).collect();
    let cut = if cut.chars().count() < text.chars().count() { format!("{cut}…") } else { cut };
    format!("📨 {from_label}: {cut}")
}

/// Lines posted lately: (channel, thread, text) → when. Kept in memory: a restart forgets them, and
/// the worst that does is one repeated line.
static RECENT: std::sync::Mutex<Vec<((String, String, String), u64)>> = std::sync::Mutex::new(Vec::new());

/// Whether this line may go now (and remember it if so). `false` = the same line went there lately.
fn first_time(key: &(String, String, String), now: u64) -> bool {
    let mut recent = RECENT.lock().unwrap_or_else(|e| e.into_inner());
    recent.retain(|(_, at)| now.saturating_sub(*at) < REPEAT_MS);
    if recent.iter().any(|(k, _)| k == key) {
        return false;
    }
    recent.push((key.clone(), now));
    true
}

fn forget(key: &(String, String, String)) {
    RECENT.lock().unwrap_or_else(|e| e.into_inner()).retain(|(k, _)| k != key);
}

impl Fleet {
    /// Post (or, observing, only say where it would go). `Ok` = the line for the caller.
    pub(crate) async fn notify_top(&self, req: NotifyRequest) -> Result<String, String> {
        let mode = Switch::of(self.setting(&[MODE_KEY]).as_deref());
        if mode == Switch::Off {
            return Err(crate::t!(
                "Direct notices are switched off on this gateway ({MODE_KEY}=on in its .env turns them on).",
                "このゲートウェイでは直接の知らせが切になっています(.env の {MODE_KEY}=on で入ります)。"
            ));
        }
        let (channel, thread) = (req.from_channel.trim(), req.from_thread.trim());
        if channel.is_empty() || thread.is_empty() || req.text.trim().is_empty() {
            return Err(usage());
        }
        let (to_ch, to_ts) = top_of(&*self.asks.lock().await, channel, thread);
        let from_label = self.channel_label(channel).await;
        let text = line(&from_label, &req.text);
        let to_label = self.channel_label(&to_ch).await;
        if mode == Switch::Observe {
            rlog("info", &format!("notify: observe — would post to {to_ch}/{to_ts} (from {channel}/{thread}): {text}"));
            return Ok(crate::t!(
                "Not posted ({MODE_KEY}=observe). It would go to {to_label}, thread {to_ts}.",
                "出していません({MODE_KEY}=observe)。出すなら {to_label} のスレッド {to_ts} です。"
            ));
        }
        let key = (to_ch.clone(), to_ts.clone(), text.clone());
        if !first_time(&key, now_ms()) {
            rlog("info", &format!("notify: same line to {to_ch}/{to_ts} lately, not posted again"));
            return Ok(crate::t!(
                "Not posted: the same line went to {to_label} in the last 10 minutes.",
                "出していません: 同じ文を10分以内に {to_label} へ出しています。"
            ));
        }
        match self.api.post_message_no_unfurl(&to_ch, &text, Some(&to_ts)).await {
            Ok(ts) => {
                rlog("info", &format!("notify: posted to {to_ch}/{to_ts} (from {channel}/{thread})"));
                let link = self.api.get_permalink(&to_ch, &ts).await.unwrap_or_default();
                Ok(crate::t!("Posted to {to_label}: {link}", "{to_label} に出しました: {link}"))
            }
            Err(e) => {
                forget(&key);
                rlog("error", &format!("notify: could not post to {to_ch}/{to_ts}: {e}"));
                Err(crate::t!("Slack refused the post: {e}", "Slack が投稿を断りました: {e}"))
            }
        }
    }
}

pub(super) async fn on_notify(State(fleet): State<Arc<Fleet>>, headers: HeaderMap, body: String) -> axum::response::Response {
    if !secret_eq(&header(&headers, "x-api-token"), &fleet.token) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let Ok(req) = serde_json::from_str::<NotifyRequest>(&body) else {
        return (StatusCode::BAD_REQUEST, "unreadable request").into_response();
    };
    match fleet.notify_top(req).await {
        Ok(text) => (StatusCode::OK, text).into_response(),
        Err(why) => (StatusCode::BAD_REQUEST, why).into_response(),
    }
}

pub fn usage() -> String {
    crate::t!(
        "Usage: agentgw notify --from <channel ID>:<thread ts> --text <line>\n       \
         agentgw notify --json   (standard input: {{\"channel\": \"C…\", \"thread_ts\": \"…\", \"text\": \"…\"}})\n  \
         Post one line to the top of the chain of asks above that thread (the thread a person started),\n  \
         without waking any agent. Run it on the gateway. A thread nobody asked gets the line itself.",
        "使い方: agentgw notify --from <チャンネルID>:<スレッドの ts> --text <1行>\n       \
         agentgw notify --json   (標準入力に {{\"channel\": \"C…\", \"thread_ts\": \"…\", \"text\": \"…\"}})\n  \
         そのスレッドの上にある依頼の木のいちばん上(人が始めたスレッド)へ、Agent を起こさずに1行を出します。\n  \
         ゲートウェイで打ちます。誰にも頼まれていないスレッドなら、そのスレッドに出します。"
    )
}

/// `--json`: one JSON object on standard input, `{"channel", "thread_ts", "text"}` (or `from_channel` /
/// `from_thread`). Other fields are ignored, so a caller can hand over what it already has.
pub fn parse_json(input: &str) -> Result<NotifyRequest, String> {
    let v: serde_json::Value = serde_json::from_str(input.trim()).map_err(|_| usage())?;
    let get = |keys: &[&str]| keys.iter().find_map(|k| v.get(*k).and_then(|x| x.as_str())).unwrap_or("").to_string();
    let req = NotifyRequest {
        from_channel: get(&["channel", "from_channel"]),
        from_thread: get(&["thread_ts", "from_thread"]),
        text: get(&["text"]),
    };
    if req.from_channel.is_empty() || req.from_thread.is_empty() || req.text.trim().is_empty() {
        return Err(usage());
    }
    Ok(req)
}

/// `--from C…:1234.5678 --text "…"` (or `--from=…`, `--text=…`; words after the options join the text).
pub fn parse_cli(args: &[String]) -> Result<NotifyRequest, String> {
    let mut from = None;
    let mut text: Option<String> = None;
    let mut rest = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if let Some(v) = a.strip_prefix("--from=") {
            from = Some(v.to_string());
        } else if a == "--from" {
            from = it.next().cloned();
        } else if let Some(v) = a.strip_prefix("--text=") {
            text = Some(v.to_string());
        } else if a == "--text" {
            text = it.next().cloned();
        } else {
            rest.push(a.clone());
        }
    }
    let text = match (text, rest.is_empty()) {
        (Some(t), true) => t,
        (Some(t), false) => format!("{t} {}", rest.join(" ")),
        (None, false) => rest.join(" "),
        (None, true) => return Err(usage()),
    };
    let Some((ch, ts)) = from.as_deref().and_then(|f| f.split_once(':')) else {
        return Err(usage());
    };
    if ch.is_empty() || ts.is_empty() || text.trim().is_empty() {
        return Err(usage());
    }
    Ok(NotifyRequest { from_channel: ch.to_string(), from_thread: ts.to_string(), text })
}

/// The CLI side: ask the gateway on this host.
pub async fn cli(dir: &StateDir, args: &[String]) -> i32 {
    let parsed = if args.iter().any(|a| a == "--json") {
        let mut input = String::new();
        let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut input);
        parse_json(&input)
    } else {
        parse_cli(args)
    };
    let req = match parsed {
        Ok(r) => r,
        Err(u) => {
            eprintln!("{u}");
            return 2;
        }
    };
    let env = Cli::env_of(dir);
    let role = env.get("AGENTGW_BRIDGE_ROLE").map(|r| r.trim().to_lowercase());
    let token = env.get("AGENTGW_LINK_TOKEN").filter(|t| !t.is_empty());
    let (false, Some(token)) = (role.as_deref() == Some("machine"), token) else {
        eprintln!(
            "{}",
            crate::t!(
                "Run this on the gateway: only it keeps the chains of asks.",
                "ゲートウェイで打ってください。依頼の木を持っているのはゲートウェイだけです。"
            )
        );
        return 2;
    };
    let port = crate::bridge::machine::link_port(|k| env.get(k).cloned());
    let url = format!("http://127.0.0.1:{port}/notify");
    let body = serde_json::to_string(&req).unwrap_or_default();
    let out = tokio::process::Command::new("curl")
        .args(["-s", "--max-time", "7", "-w", "\n%{http_code}", "-H"])
        .arg(format!("x-api-token: {token}"))
        .args(["-H", "content-type: application/json", "--data-binary", "@-", &url])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn();
    let out = match out {
        Ok(mut child) => {
            use tokio::io::AsyncWriteExt;
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(body.as_bytes()).await;
            }
            child.wait_with_output().await
        }
        Err(e) => Err(e),
    };
    let text = out.map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default();
    let (said, code) = text.rsplit_once('\n').unwrap_or(("", ""));
    match code {
        "200" => {
            println!("{said}");
            0
        }
        "" | "000" => {
            eprintln!(
                "{}",
                crate::t!("The gateway did not answer at {url}. Is it running?", "ゲートウェイが {url} で応答しません。動いていますか?")
            );
            1
        }
        "404" => {
            eprintln!(
                "{}",
                crate::t!(
                    "The running gateway does not know `notify` yet: update it first.",
                    "動いているゲートウェイはまだ notify を知りません。先に上げてください。"
                )
            );
            1
        }
        _ => {
            eprintln!("{said}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::state::{AskState, AskedFrom};

    fn row(ch: &str, ts: &str, state: AskState) -> AskedFrom {
        let mut r: AskedFrom = serde_json::from_value(serde_json::json!({"channel": ch, "thread_ts": ts, "state": "approved"})).unwrap();
        r.state = state;
        r
    }

    #[test]
    fn the_line_goes_to_the_top_of_the_chain_only() {
        // Owner (C0/0.1) → CoS (C1/1.1) → project (C2/2.1)
        let mut rows = HashMap::new();
        rows.insert("1.1".to_string(), ("C1".to_string(), row("C0", "0.1", AskState::Approved)));
        rows.insert("2.1".to_string(), ("C2".to_string(), row("C1", "1.1", AskState::Approved)));
        assert_eq!(top_of(&rows, "C2", "2.1"), ("C0".to_string(), "0.1".to_string()));
        assert_eq!(top_of(&rows, "C1", "1.1"), ("C0".to_string(), "0.1".to_string()));
        // A closed link still leads up: the person at the top is still waiting
        rows.get_mut("1.1").unwrap().1.state = AskState::Ended;
        assert_eq!(top_of(&rows, "C2", "2.1"), ("C0".to_string(), "0.1".to_string()));
    }

    #[test]
    fn a_thread_nobody_asked_is_its_own_top() {
        assert_eq!(top_of(&HashMap::new(), "C5", "5.1"), ("C5".to_string(), "5.1".to_string()));
        // The same ts in another channel is not this thread's record
        let mut rows = HashMap::new();
        rows.insert("5.1".to_string(), ("C9".to_string(), row("C0", "0.1", AskState::Approved)));
        assert_eq!(top_of(&rows, "C5", "5.1"), ("C5".to_string(), "5.1".to_string()));
    }

    #[test]
    fn the_line_is_masked_cut_and_says_where_it_came_from() {
        let l = line("#3dm-ms365", "  サインインを受け取りました  ");
        assert_eq!(l, "📨 #3dm-ms365: サインインを受け取りました");
        let l = line("#x", "token=abcdefghijklmnopqrstuvwxyz0123456789 ok");
        assert!(!l.contains("abcdefghijklmnopqrstuvwxyz0123456789"), "{l}");
        let l = line("#x", &"あ".repeat(MAX_CHARS + 5));
        assert!(l.ends_with('…') && l.chars().count() < MAX_CHARS + 20, "{l}");
    }

    #[test]
    fn the_same_line_to_the_same_thread_goes_once_in_a_while() {
        let key = ("CNOTIFYTEST".to_string(), "9.9".to_string(), "hello".to_string());
        assert!(first_time(&key, 1_000));
        assert!(!first_time(&key, 1_000 + REPEAT_MS - 1));
        assert!(first_time(&key, 1_000 + REPEAT_MS + 1), "after a while it may go again");
        let other = ("CNOTIFYTEST".to_string(), "9.9".to_string(), "another".to_string());
        assert!(first_time(&other, 1_000 + REPEAT_MS + 2));
    }

    #[test]
    fn the_cli_reads_from_and_text() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let want = NotifyRequest { from_channel: "C1".into(), from_thread: "1.2".into(), text: "got it".into() };
        assert_eq!(parse_cli(&a(&["--from", "C1:1.2", "--text", "got it"])).unwrap(), want);
        assert_eq!(parse_cli(&a(&["--from=C1:1.2", "--text=got it"])).unwrap(), want);
        assert_eq!(parse_cli(&a(&["--from", "C1:1.2", "got", "it"])).unwrap(), want);
        assert!(parse_cli(&a(&["--from", "C1", "--text", "x"])).is_err(), "no thread");
        assert!(parse_cli(&a(&["--from", "C1:1.2"])).is_err(), "no text");
        assert!(parse_cli(&a(&["--text", "x"])).is_err(), "no from");
    }

    #[test]
    fn json_on_standard_input_takes_what_the_caller_has() {
        let got = parse_json(r#"{"channel":"C1","thread_ts":"1.2","text":"got it","tenant_id":"t","purpose":"p","next":"n"}"#).unwrap();
        assert_eq!(got, NotifyRequest { from_channel: "C1".into(), from_thread: "1.2".into(), text: "got it".into() });
        assert!(parse_json(r#"{"from_channel":"C1","from_thread":"1.2","text":"x"}"#).is_ok());
        assert!(parse_json(r#"{"channel":"C1","text":"x"}"#).is_err(), "no thread");
        assert!(parse_json("not json").is_err());
    }
}
