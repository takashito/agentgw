//! Traffic in and out of Slack. slack-morphism types never leave this file.

pub mod confirm;
pub mod rich_text;
pub mod sticky;
pub use sticky::{StickyAction, StickyBoard, ToolStatus};

use crate::chat::{
    ChannelKind, Edited, FetchedMsg, InboundFile, InboundMsg, MessageAt, Reaction, deletion_notice,
};
use crate::log::LogCtx;
use crate::chat::ThreadKey;
use crate::chat::Chat;
use slack_morphism::prelude::*;
use std::sync::Arc;

// ── the Slack Web API ──────────────────────────────────────────────────────

/// Slack Web API. Callers never see slack-morphism types.
pub struct Api {
    client: Arc<SlackHyperClient>,
    token: SlackApiToken,
    bot_token: String,
    /// Channel and user names already looked up. Notices that name a channel are rewritten every few
    /// seconds, and `conversations.info` is rate-limited: asking Slack each time ran out of quota and
    /// showed the bare id (`#C0…`) instead of the name.
    names: NameCache,
    /// Links already asked for, by (channel, message ts). A message's link never changes, so `status`
    /// asks Slack only for messages it has not linked before
    links: std::sync::Mutex<std::collections::HashMap<(String, String), String>>,
}

/// Names by id. A name is asked again after `FRESH`; until then, and whenever Slack refuses
/// (rate limit, outage), the last name is used. An id Slack could not name is not asked again for `RETRY`.
#[derive(Default)]
struct NameCache {
    known: std::sync::Mutex<std::collections::HashMap<String, (Option<String>, std::time::Instant)>>,
}

impl NameCache {
    const FRESH: std::time::Duration = std::time::Duration::from_secs(3600);
    const RETRY: std::time::Duration = std::time::Duration::from_secs(60);

    /// `Ok(name)` when no lookup is needed; `Err(stale)` when it is, carrying the last name to fall back on.
    fn get(&self, id: &str) -> Result<Option<String>, Option<String>> {
        let known = self.known.lock().unwrap();
        match known.get(id) {
            Some((Some(n), at)) if at.elapsed() < Self::FRESH => Ok(Some(n.clone())),
            Some((None, at)) if at.elapsed() < Self::RETRY => Ok(None),
            Some((n, _)) => Err(n.clone()),
            None => Err(None),
        }
    }

    /// Record a lookup. A failed one keeps the last good name (and asks again after `RETRY`).
    fn put(&self, id: &str, looked_up: Result<Option<String>, ()>) -> Option<String> {
        let mut known = self.known.lock().unwrap();
        let now = std::time::Instant::now();
        let name = match looked_up {
            Ok(n) => n,
            Err(()) => {
                let stale = known.get(id).and_then(|(n, _)| n.clone());
                if let Some(n) = stale {
                    // Keep it, but ask again soon rather than in an hour.
                    let at = now.checked_sub(Self::FRESH - Self::RETRY).unwrap_or(now);
                    known.insert(id.to_string(), (Some(n.clone()), at));
                    return Some(n);
                }
                None
            }
        };
        known.insert(id.to_string(), (name.clone(), now));
        name
    }
}

/// Where the Web API is. `AGENTGW_SLACK_API_URL` (environment only) points a test instance at a stand-in
/// Slack; nobody sets it otherwise.
fn connector() -> std::io::Result<SlackClientHyperHttpsConnector> {
    let c = SlackClientHyperConnector::new()?;
    Ok(match std::env::var("AGENTGW_SLACK_API_URL") {
        Ok(url) if !url.is_empty() => c.with_slack_api_url(&url),
        _ => c,
    })
}

impl Api {
    pub fn new(bot_token: &str) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Self {
            client: Arc::new(SlackClient::new(connector()?)),
            token: SlackApiToken::new(bot_token.to_string().into()),
            bot_token: bot_token.to_string(),
            names: NameCache::default(),
            links: Default::default(),
        })
    }

    /// Returns the posted ts.
    pub async fn post_message(
        &self,
        channel: &str,
        text: &str,
        thread_ts: Option<&str>,
    ) -> Result<String, String> {
        self.post(channel, text, thread_ts, true).await
    }

    /// Posting path for commands the Bridge answers itself. Suppresses link previews —
    /// the `status` body is full of thread permalinks, and unfurled each one becomes a big card
    /// and the post becomes unreadable (all command replies go out this way).
    pub async fn post_message_no_unfurl(
        &self,
        channel: &str,
        text: &str,
        thread_ts: Option<&str>,
    ) -> Result<String, String> {
        self.post(channel, text, thread_ts, false).await
    }

    /// Post as standard Markdown (Slack's `markdown` block).
    ///
    /// Unlike mrkdwn (`*bold*`, no headings, **no tables**), `##` headings, tables, checkboxes and
    /// code blocks with a language render as is. Slack added it in 2025-02 and extended it to tables in 2026-03.
    /// **Keep `text`** — notifications (push, list previews) read that one, and
    /// a blocks-only post gives an empty notification.
    pub async fn post_markdown(
        &self,
        channel: &str,
        text: &str,
        thread_ts: Option<&str>,
    ) -> Result<String, String> {
        self.post_with(channel, text, thread_ts, true, true).await
    }

    async fn post(
        &self,
        channel: &str,
        text: &str,
        thread_ts: Option<&str>,
        unfurl: bool,
    ) -> Result<String, String> {
        self.post_with(channel, text, thread_ts, unfurl, false)
            .await
    }

    /// Post a body the caller laid out itself. **Keep `text`** — it is the notification fallback,
    /// and a blocks-only post gives an empty notification.
    pub async fn post_blocks(
        &self,
        channel: &str,
        text: &str,
        blocks: serde_json::Value,
        thread_ts: Option<&str>,
    ) -> Result<String, String> {
        let blocks: Vec<SlackBlock> = serde_json::from_value(blocks).map_err(|e| e.to_string())?;
        let content = SlackMessageContent::new()
            .with_text(text.to_string())
            .with_blocks(blocks);
        let mut req = SlackApiChatPostMessageRequest::new(channel.into(), content);
        if let Some(ts) = thread_ts {
            req = req.with_thread_ts(ts.into());
        }
        let res = self
            .client
            .open_session(&self.token)
            .chat_post_message(&req)
            .await
            .map_err(|e| e.to_string())?;
        Ok(res.ts.to_string())
    }

    /// Rewrite a post made by `post_blocks`.
    pub async fn update_blocks(
        &self,
        channel: &str,
        ts: &str,
        text: &str,
        blocks: serde_json::Value,
    ) -> Result<(), String> {
        let blocks: Vec<SlackBlock> = serde_json::from_value(blocks).map_err(|e| e.to_string())?;
        let content = SlackMessageContent::new()
            .with_text(text.to_string())
            .with_blocks(blocks);
        let req = SlackApiChatUpdateRequest::new(channel.into(), content, ts.into());
        self.client
            .open_session(&self.token)
            .chat_update(&req)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    async fn post_with(
        &self,
        channel: &str,
        text: &str,
        thread_ts: Option<&str>,
        unfurl: bool,
        markdown: bool,
    ) -> Result<String, String> {
        let mut content = SlackMessageContent::new().with_text(text.to_string());
        if markdown {
            content = content.with_blocks(vec![SlackBlock::Markdown(SlackMarkdownBlock {
                block_id: None,
                text: text.to_string(),
            })]);
        }
        let mut req = SlackApiChatPostMessageRequest::new(channel.into(), content);
        if let Some(ts) = thread_ts {
            req = req.with_thread_ts(ts.into());
        }
        // Only touched when suppressing — the default path (the agent's reply) must look the same as before
        if !unfurl {
            req = req.with_unfurl_links(false).with_unfurl_media(false);
        }
        let res = self
            .client
            .open_session(&self.token)
            .chat_post_message(&req)
            .await
            .map_err(|e| e.to_string())?;
        Ok(res.ts.to_string())
    }

    /// Open the DM channel with the Owner and return its id (`conversations.open`).
    /// The notification target when there is no home channel — if it is already open the same id comes back,
    /// so calling it again never creates a new conversation.
    pub async fn open_dm(&self, user_id: &str) -> Result<String, String> {
        let req = SlackApiConversationsOpenRequest::new().with_users(vec![user_id.into()]);
        let res = self
            .client
            .open_session(&self.token)
            .conversations_open(&req)
            .await
            .map_err(|e| e.to_string())?;
        Ok(res.channel.id.to_string())
    }

    /// Block Kit prompt asking a person for tool permission. Returns the post's ts, which
    /// is deleted on expiry (otherwise an Allow pressed later reaches an agent that has long since
    /// moved on, and "pressing it does nothing").
    ///
    /// In a DM `channel_grant_label` is "Allow for User" — a DM has one person, so the same
    /// allow-channel means "never ask this person again".
    pub async fn post_perm_prompt(
        &self,
        channel: &str,
        thread_ts: &str,
        req_id: &str,
        tool_name: &str,
        tool_input: &serde_json::Value,
    ) -> Result<String, String> {
        let body = perm_prompt_body(tool_name, tool_input);
        // The buttons speak the thread's language too: they are what the person reads last
        let channel_grant_label = if channel.starts_with('D') {
            crate::t!("Allow in this DM", "この DM で許可")
        } else {
            crate::t!("Allow in this channel", "このチャンネルで許可")
        };
        // "Once" against the two that remember: a bare "Allow" did not say how far it reached
        let allow_label = crate::t!("Allow once", "今回だけ許可");
        let thread_label = crate::t!("Allow in this thread", "このスレッドで許可");
        let deny_label = crate::t!("Deny", "拒否");
        let fallback = crate::t!("Permission requested: {tool_name}", "許可の確認: {tool_name}");
        let button = |label: &str, action: &str| {
            SlackBlockButtonElement::new(
                format!("perm:{action}:{req_id}").into(),
                SlackBlockPlainTextOnly::from(label),
            )
        };
        let blocks: Vec<SlackBlock> = vec![
            // Same reason as the dialog prompt: what is being approved has to be readable
            SlackBlock::Markdown(SlackMarkdownBlock {
                block_id: None,
                text: body.clone(),
            }),
            SlackActionsBlock::new(vec![
                button(&allow_label, "allow")
                    .with_style(SlackBlockButtonStyle::Primary)
                    .into(),
                button(&thread_label, "allow-thread").into(),
                button(&channel_grant_label, "allow-channel").into(),
                button(&deny_label, "deny")
                    .with_style(SlackBlockButtonStyle::Danger)
                    .into(),
            ])
            .into(),
        ];
        let req = SlackApiChatPostMessageRequest::new(
            channel.into(),
            SlackMessageContent::new()
                .with_text(fallback)
                .with_blocks(blocks),
        )
        .with_thread_ts(thread_ts.into())
        .with_unfurl_links(false);
        let res = self
            .client
            .open_session(&self.token)
            .chat_post_message(&req)
            .await
            .map_err(|e| e.to_string())?;
        Ok(res.ts.to_string())
    }

    /// The question tool's questions as a form in the thread. See [`question_blocks`].
    pub async fn post_questions(
        &self,
        channel: &str,
        thread_ts: &str,
        req_id: &str,
        questions: &[crate::agent::Question],
    ) -> Result<String, String> {
        let blocks = question_blocks(req_id, questions)?;
        let title = questions.first().map_or("", |q| q.title.as_str());
        let req = SlackApiChatPostMessageRequest::new(
            channel.into(),
            SlackMessageContent::new()
                .with_text(format!("Question: {title}"))
                .with_blocks(blocks),
        )
        .with_thread_ts(thread_ts.into())
        .with_unfurl_links(false);
        let res = self
            .client
            .open_session(&self.token)
            .chat_post_message(&req)
            .await
            .map_err(|e| e.to_string())?;
        Ok(res.ts.to_string())
    }

    /// An MCP server's confirmation as a form in the thread. See [`confirm::confirmation_blocks`].
    pub async fn post_confirmation(
        &self,
        channel: &str,
        thread_ts: &str,
        req_id: &str,
        c: &crate::agent::confirmation::Confirmation,
    ) -> Result<String, String> {
        let blocks = confirm::confirmation_blocks(req_id, c)?;
        let server = &c.server;
        let req = SlackApiChatPostMessageRequest::new(
            channel.into(),
            SlackMessageContent::new()
                .with_text(crate::t!("\u{201c}{server}\u{201d} asks you to confirm", "「{server}」から確認が来ています"))
                .with_blocks(blocks),
        )
        .with_thread_ts(thread_ts.into())
        .with_unfurl_links(false);
        let res = self.client.open_session(&self.token).chat_post_message(&req).await.map_err(|e| e.to_string())?;
        Ok(res.ts.to_string())
    }

    /// Block Kit prompt offering a modal's rows as buttons. The rows are the agent's own, so
    /// the wording is its, not ours.
    pub async fn post_dialog_prompt(
        &self,
        channel: &str,
        thread_ts: &str,
        req_id: &str,
        dialog: &crate::agent::Dialog,
    ) -> Result<String, String> {
        let button = |label: &str, action: &str| {
            SlackBlockButtonElement::new(
                format!("perm:{action}:{req_id}").into(),
                SlackBlockPlainTextOnly::from(label),
            )
        };
        // Slack takes 75 characters in a button, and shows five of them per actions block
        let mut buttons: Vec<SlackActionBlockElement> = dialog
            .options
            .iter()
            .take(DIALOG_BUTTON_CAP)
            .enumerate()
            .map(|(i, o)| {
                // The sign-in wait's one row is a key, said in words
                let mut b = button(&row_button_label(dialog, i, o), &format!("dlg-{i}"));
                // Where the cursor already is, on a dialog nobody chose to open. **Not on a
                // question** -- there the cursor is only ever on the first row, and colouring
                // it reads as a recommendation the agent never made
                // Nor on an MCP server's form: a highlighted "Allow once" would be a choice made for them
                if i == dialog.selected && !dialog.asked && dialog.form().is_none() {
                    b = b.with_style(SlackBlockButtonStyle::Primary);
                }
                b.into()
            })
            .collect();
        // **No Esc button where Esc ends Claude Code** (the account screen's `Esc to exit`): it
        // would read as backing out, and the screen already offers exiting as a row of its own
        if !esc_exits(dialog) {
            buttons.push(
                button(
                    &if dialog.sign_in().is_some() {
                        crate::t!("Don't sign in", "サインインしない")
                    } else if dialog.form().is_some() {
                        crate::t!("Cancel", "取り消す")
                    } else {
                        crate::t!("Cancel (Esc)", "取り消す (Esc)")
                    },
                    "dlg-cancel",
                )
                    .with_style(SlackBlockButtonStyle::Danger)
                    .into(),
            );
        }
        let mut blocks: Vec<SlackBlock> = vec![
            // **A markdown block, not a section.** A section is for text with a control
            // beside it, and it folds behind "Show more" unless told otherwise -- useful where
            // folding is wanted (a long diff, a long command), wrong for a question someone has
            // to read before answering. Slack takes buttons alongside one either way
            SlackBlock::Markdown(SlackMarkdownBlock {
                block_id: None,
                text: dialog_body(dialog, true),
            }),
        ];
        // **Five to a block.** Slack shows five buttons of an actions block and folds the rest
        // behind "+ N more", so a ten-row list arrived with half its choices hidden. Blocks of
        // five each show in full — checked against the real API before relying on it
        blocks.extend(
            buttons
                .chunks(BUTTONS_PER_BLOCK)
                .map(|row| SlackActionsBlock::new(row.to_vec()).into()),
        );
        let req = SlackApiChatPostMessageRequest::new(
            channel.into(),
            SlackMessageContent::new()
                .with_text(format!("Dialog: {}", dialog.title))
                .with_blocks(blocks),
        )
        .with_thread_ts(thread_ts.into())
        .with_unfurl_links(false);
        let res = self
            .client
            .open_session(&self.token)
            .chat_post_message(&req)
            .await
            .map_err(|e| e.to_string())?;
        Ok(res.ts.to_string())
    }

    pub async fn add_reaction(&self, channel: &str, ts: &str, emoji: &str) -> Result<(), String> {
        let req = SlackApiReactionsAddRequest::new(channel.into(), emoji.into(), ts.into());
        self.client
            .open_session(&self.token)
            .reactions_add(&req)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    pub async fn remove_reaction(
        &self,
        channel: &str,
        ts: &str,
        emoji: &str,
    ) -> Result<(), String> {
        let req = SlackApiReactionsRemoveRequest::new(emoji.into())
            .with_channel(channel.into())
            .with_timestamp(ts.into());
        self.client
            .open_session(&self.token)
            .reactions_remove(&req)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    pub async fn delete_message(&self, channel: &str, ts: &str) -> Result<(), String> {
        let req = SlackApiChatDeleteRequest::new(channel.into(), ts.into());
        self.client
            .open_session(&self.token)
            .chat_delete(&req)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Rewrite as standard Markdown (`markdown` block).
    ///
    /// **Progress messages and permission prompts do not go through here** — they are hand-written mrkdwn
    /// (`*bold*`), and read as Markdown the bold turns into italics. Only the agent's
    /// `edit_message` (= replacing an answer) uses it.
    pub async fn update_markdown(&self, channel: &str, ts: &str, text: &str) -> Result<(), String> {
        self.update_with(channel, ts, text, true).await
    }

    pub async fn update_message(&self, channel: &str, ts: &str, text: &str) -> Result<(), String> {
        self.update_with(channel, ts, text, false).await
    }

    async fn update_with(
        &self,
        channel: &str,
        ts: &str,
        text: &str,
        markdown: bool,
    ) -> Result<(), String> {
        let mut content = SlackMessageContent::new().with_text(text.to_string());
        if markdown {
            content = content.with_blocks(vec![SlackBlock::Markdown(SlackMarkdownBlock {
                block_id: None,
                text: text.to_string(),
            })]);
        }
        let req = SlackApiChatUpdateRequest::new(channel.into(), content, ts.into());
        self.client
            .open_session(&self.token)
            .chat_update(&req)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Channel history (the caller puts it oldest-first).
    pub async fn history(&self, channel: &str, limit: u16) -> Result<Vec<FetchedMsg>, String> {
        let limit = limit.to_string();
        let page = self
            .get_json("conversations.history", &[("channel", channel), ("limit", &limit)])
            .await?;
        Ok(messages_of(&page).map(fetched_msg).collect())
    }

    /// `conversations.replies` as plain JSON. **Not through the library's types**: they know a
    /// fixed list of block kinds with no catch-all, so one post holding a kind they lack (a
    /// `rich_text_header`, which Slack makes from a Markdown `##`) failed the whole page — and
    /// with it every read of that thread, the check of the Owner's links among them.
    async fn replies_json(
        &self,
        channel: &str,
        ts: &str,
        limit: u16,
    ) -> Result<serde_json::Value, String> {
        let limit = limit.to_string();
        // inclusive: include the message at the given ts itself
        self.get_json(
            "conversations.replies",
            &[("channel", channel), ("ts", ts), ("limit", &limit), ("inclusive", "true")],
        )
        .await
    }

    /// Root of the thread the message at this ts belongs to.
    ///
    /// Edit and delete events **do not tell us the thread** (the library's types
    /// drop the nested `thread_ts`), so we ask Slack for this one message.
    /// If it is not a reply, the thread root is the message itself — then `ts` is returned as is.
    pub async fn parent_thread_of(&self, channel: &str, ts: &str) -> Option<String> {
        self.message_at(channel, ts).await.map(|m| m.thread_ts)
    }

    /// **Author and thread** of the message at this ts.
    ///
    /// Reaction notifications carry **neither** (`item` has only the type, channel and ts).
    /// We look it up once for that reason. Without it we cannot tell
    /// "whose post the reaction is on", and the thread would have to be approximated by the ts.
    ///
    /// **`conversations.history` cannot do this.** history returns only top-level channel posts and
    /// **contains no thread replies at all** — looking up a reply's ts returns "some earlier post",
    /// which the ts check then rejects (measured 2026-08-02: an ✗ on a post inside a thread
    /// failed with `could not read`). `conversations.replies` takes the reply's ts as is and
    /// returns **that post itself** with its author and `thread_ts` (confirmed by measurement).
    pub async fn message_at(&self, channel: &str, ts: &str) -> Option<MessageAt> {
        let page = self
            .replies_json(channel, ts, 1)
            .await
            .map_err(|e| {
                LogCtx::default().debug(
                    "slack",
                    &format!("parent lookup failed for {channel}:{ts}: {e}"),
                );
            })
            .ok()?;
        message_at_of(&page, ts)
    }

    /// Every post of a thread, following the cursor to its end (at most 20 pages of 200).
    pub async fn thread_posts(&self, channel: &str, thread_ts: &str) -> Result<Vec<FetchedMsg>, String> {
        let mut out = Vec::new();
        let mut cursor = String::new();
        for _ in 0..20 {
            let mut params = vec![("channel", channel), ("ts", thread_ts), ("limit", "200")];
            if !cursor.is_empty() {
                params.push(("cursor", cursor.as_str()));
            }
            let page = self.get_json("conversations.replies", &params).await?;
            out.extend(messages_of(&page).map(fetched_msg));
            cursor = page["response_metadata"]["next_cursor"].as_str().unwrap_or_default().to_string();
            if cursor.is_empty() {
                break;
            }
        }
        Ok(out)
    }

    pub async fn replies(
        &self,
        channel: &str,
        thread_ts: &str,
        limit: u16,
    ) -> Result<Vec<FetchedMsg>, String> {
        let page = self.replies_json(channel, thread_ts, limit).await?;
        Ok(messages_of(&page).map(fetched_msg).collect())
    }

    /// Whether the thread root is gone. Posting with `thread_ts` to a deleted root makes Slack
    /// drop it **as a top-level channel message**, which clutters the channel.
    ///
    /// **Only claim it is gone when we know it "does not exist"**. Network and other API
    /// errors are not evidence of deletion, so return `false` (= post) — if the connection is really broken
    /// the post fails too, so nothing gets cluttered, and swallowing a legitimate post over a brief glitch is worse.
    ///
    /// **Not called for DMs** (roots do not vanish that way there; the caller filters out ids starting with `D`).
    pub async fn thread_root_gone(&self, channel: &str, thread_ts: &str) -> bool {
        match self.replies(channel, thread_ts, 1).await {
            Ok(msgs) => msgs.is_empty(),
            Err(e) => {
                let gone = e.contains("thread_not_found") || e.contains("message_not_found");
                if !gone {
                    LogCtx::default().debug(
                        "slack",
                        &format!("thread-root probe {channel}:{thread_ts} inconclusive: {e}"),
                    );
                }
                gone
            }
        }
    }

    /// Fetch url_private with a Bearer token and write it to a file.
    /// ponytail: shells out to curl. Every slack-morphism HTTP helper assumes JSON deserialization and
    /// has no way to return raw bytes, and adding dependencies is not allowed. Revisit when attachments get serious.
    pub async fn download_to(&self, url: &str, dest: &std::path::Path) -> Result<(), String> {
        // **The token goes in on stdin, never in argv** — a bot token is workspace-wide, and anyone running
        // `ps auxww` during a download would read it off the command line.
        let config = format!("header = \"Authorization: Bearer {}\"\n", self.bot_token);
        // `--max-time` is the real limit on the process side. If the caller drops the future, curl lives on
        // and keeps writing into the inbox after we said "timed out", so the limit must apply to the child too
        let max_time = DOWNLOAD_TIMEOUT.as_secs().to_string();
        let mut child = tokio::process::Command::new("/usr/bin/curl")
            .args(["-sSfL", "--max-time", &max_time, "--config", "-", "-o"])
            .arg(dest)
            .arg(url)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("curl: {e}"))?;
        {
            use tokio::io::AsyncWriteExt;
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| "curl: no stdin".to_string())?;
            stdin
                .write_all(config.as_bytes())
                .await
                .map_err(|e| format!("curl: {e}"))?;
        }
        let out = child
            .wait_with_output()
            .await
            .map_err(|e| format!("curl: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "download failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(())
    }

    /// Upload one local file to Slack (getUploadURLExternal → raw byte PUT → completeUploadExternal).
    /// The content type is left to Slack's auto-detection (only the filename is passed).
    pub async fn upload_file(
        &self,
        channel: &str,
        thread_ts: Option<&str>,
        path: &std::path::Path,
    ) -> Result<String, String> {
        let bytes = tokio::fs::read(path)
            .await
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        if bytes.len() as u64 > MAX_ATTACHMENT_BYTES {
            return Err(format!(
                "{} is {} bytes (max {MAX_ATTACHMENT_BYTES})",
                path.display(),
                bytes.len()
            ));
        }
        let filename = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "file".to_string());
        let session = self.client.open_session(&self.token);
        let got = session
            .get_upload_url_external(&SlackApiFilesGetUploadUrlExternalRequest::new(
                filename,
                bytes.len(),
            ))
            .await
            .map_err(|e| e.to_string())?;
        session
            .files_upload_via_url(&SlackApiFilesUploadViaUrlRequest::new(
                got.upload_url,
                bytes,
                "application/octet-stream".to_string(),
            ))
            .await
            .map_err(|e| e.to_string())?;
        let file_id = got.file_id.to_string();
        let mut complete =
            SlackApiFilesCompleteUploadExternalRequest::new(vec![SlackApiFilesComplete::new(
                got.file_id,
            )])
            .with_channel_id(channel.into());
        if let Some(ts) = thread_ts {
            complete = complete.with_thread_ts(ts.into());
        }
        session
            .files_complete_upload_external(&complete)
            .await
            .map(|_| file_id)
            .map_err(|e| e.to_string())
    }

    /// Permalink to a message (attached to each thread line of `status`).
    pub async fn get_permalink(&self, channel: &str, ts: &str) -> Result<String, String> {
        let key = (channel.to_string(), ts.to_string());
        if let Some(known) = self.links.lock().unwrap().get(&key) {
            return Ok(known.clone());
        }
        let req = SlackApiChatGetPermalinkRequest::new(channel.into(), ts.into());
        let res = self
            .client
            .open_session(&self.token)
            .chat_get_permalink(&req)
            .await
            .map_err(|e| e.to_string())?;
        let link = res.permalink.to_string();
        let mut links = self.links.lock().unwrap();
        // A link is a hundred bytes; start over rather than grow without end
        if links.len() >= 10_000 {
            links.clear();
        }
        links.insert(key, link.clone());
        Ok(link)
    }

    /// Mark the thread's session busy or idle.
    ///
    /// Slack draws this one itself: while a session is `processing` it shows its own "working"
    /// indicator and, because the app subscribes to `agent_session_stopped`, a stop button next to
    /// it. **The wording no longer reaches the screen** (measured 2026-09-22 on a live thread: a
    /// status of "is checking the plumbing…" came out as "Claude is working…"), so the text that
    /// callers pass only decides busy from idle.
    ///
    pub async fn set_presence(
        &self,
        channel: &str,
        thread_ts: &str,
        presence: crate::chat::Presence,
    ) -> Result<(), String> {
        use crate::chat::Presence;
        let status = match presence {
            Presence::Working => SlackAgentSessionStatus::Processing,
            Presence::Idle => SlackAgentSessionStatus::Active,
            // "The agent cannot make progress until the user intervenes, for example when the
            // agent needs user clarification or a tool approval" (the method's reference). Shown
            // as an attention mark in the sidebar, where `processing` spins like every other
            Presence::Waiting => SlackAgentSessionStatus::Suspended,
            Presence::Closed => SlackAgentSessionStatus::Closed,
        };
        let req = SlackApiAgentsSessionsSetStatusRequest::new(status)
            .with_channel_id(channel.into())
            .with_thread_ts(thread_ts.into());
        self.client
            .open_session(&self.token)
            .agents_sessions_set_status(&req)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Rename a thread's session. **Only a rename** — if no session has been created for the thread
    /// yet this answers `not_authorized` (measured against a live channel thread). By the time an
    /// agent asks, one exists: the turn's first `setStatus` creates it.
    pub async fn rename_session(
        &self,
        channel: &str,
        thread_ts: &str,
        title: &str,
    ) -> Result<(), String> {
        let req = SlackApiAgentsSessionsRenameRequest::new(title.to_string())
            .with_channel_id(channel.into())
            .with_thread_ts(thread_ts.into());
        self.client
            .open_session(&self.token)
            .agents_sessions_rename(&req)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// GET read as raw JSON. For reading fields that slack-morphism's typed models **drop**
    /// (a DM's `channel.user`, `user.profile.bot_id` — neither is in the 2.24.0 models).
    /// `ok:false` is already turned into Err by the connector before it gets here.
    async fn get_json(
        &self,
        method: &str,
        params: &[(&str, &str)],
    ) -> Result<serde_json::Value, String> {
        let params: Vec<(&str, Option<&str>)> = params.iter().map(|&(k, v)| (k, Some(v))).collect();
        let session = self.client.open_session(&self.token);
        session
            .http_session_api
            .http_get(method, &params, None)
            .await
            .map_err(|e| e.to_string())
    }

    /// Human-readable channel name. For a DM (`is_im`) the other person's `@name`, for a channel `#name`.
    /// best-effort — None on failure.
    /// Channels the bot is in, as (id, name). One page of 200 is plenty for the fleets this serves;
    /// a workspace with more would need the cursor.
    pub async fn bot_channels(&self) -> Result<Vec<(String, String)>, String> {
        let page = self
            .get_json(
                "users.conversations",
                &[
                    ("types", "public_channel,private_channel"),
                    ("exclude_archived", "true"),
                    ("limit", "200"),
                ],
            )
            .await?;
        Ok(page["channels"]
            .as_array()
            .map(|cs| {
                cs.iter()
                    .filter_map(|c| {
                        let id = c["id"].as_str()?.to_string();
                        let name = c["name"].as_str().unwrap_or_default().to_string();
                        Some((id, name))
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    pub async fn channel_display_name(&self, channel: &str) -> Option<String> {
        // An empty string counts as "missing" and falls through to the next candidate
        let s = |v: &serde_json::Value, k: &str| {
            v.get(k)
                .and_then(|x| x.as_str())
                .filter(|x| !x.is_empty())
                .map(str::to_string)
        };
        if let Ok(known) = self.names.get(channel) {
            return known;
        }
        let resolved: Result<Option<String>, String> = async {
            let c = self
                .get_json("conversations.info", &[("channel", channel)])
                .await?;
            let c = c.get("channel").cloned().unwrap_or_default();
            if c.get("is_im").and_then(|v| v.as_bool()) != Some(true) {
                return Ok(s(&c, "name").map(|n| format!("#{n}")));
            }
            let Some(peer) = s(&c, "user") else {
                return Ok(None);
            };
            Ok(self.user_display_name(&peer).await)
        }
        .await;
        let looked_up = resolved.map_err(|e| {
            let ctx = LogCtx {
                session_id: None,
                thread_key: Some(ThreadKey::parse(channel)),
            };
            let m = format!("status: channel name resolve failed for {channel}: {e}");
            ctx.debug("bridge", &m);
        });
        self.names.put(channel, looked_up)
    }

    /// Human-readable `@name`. A raw `U…` tells nobody who it is, so the owner field of `status` and
    /// DM channel names go through this. best-effort — None on failure.
    pub async fn user_display_name(&self, user: &str) -> Option<String> {
        let s = |v: &serde_json::Value, k: &str| {
            v.get(k)
                .and_then(|x| x.as_str())
                .filter(|x| !x.is_empty())
                .map(str::to_string)
        };
        if let Ok(known) = self.names.get(user) {
            return known;
        }
        let resolved: Result<Option<String>, String> = async {
            let u = self.get_json("users.info", &[("user", user)]).await?;
            let u = u.get("user").cloned().unwrap_or_default();
            Ok(u.get("profile")
                .and_then(|p| s(p, "display_name"))
                .or_else(|| s(&u, "real_name"))
                .or_else(|| s(&u, "name"))
                .map(|n| format!("@{n}")))
        }
        .await;
        let looked_up = resolved.map_err(|e| {
            let m = format!("status: user name resolve failed for {user}: {e}");
            LogCtx::default().debug("bridge", &m);
        });
        self.names.put(user, looked_up)
    }

    /// This bot's own user id (`U…`) and display name. The id is needed to strip self-mentions from text commands,
    /// and the name goes into the startup notice in home (a raw `U…` means nothing to a person;
    /// the earlier implementation showed `authResult.user`). Called once at startup.
    pub async fn auth_test(&self) -> Result<(String, Option<String>), String> {
        self.client
            .open_session(&self.token)
            .auth_test()
            .await
            .map(|r| (r.user_id.to_string(), r.user))
            .map_err(|e| e.to_string())
    }

    /// If a mention (`<@U…>`) is a bot, return its `bot_id` (B…), the key for the ledger. Ok(None) for humans.
    /// A bot without `profile.bot_id` is Err — so an id that cannot be saved is never dropped silently.
    pub async fn resolve_bot_id(&self, user_id: &str) -> Result<Option<String>, String> {
        let v = self.get_json("users.info", &[("user", user_id)]).await?;
        let u = v
            .get("user")
            .ok_or_else(|| format!("users.info returned no user for {user_id}"))?;
        if u.get("is_bot").and_then(|v| v.as_bool()) != Some(true) {
            return Ok(None);
        }
        u.get("profile")
            .and_then(|p| p.get("bot_id"))
            .and_then(|v| v.as_str())
            .map(|b| Some(b.to_string()))
            .ok_or_else(|| format!("{user_id} is a bot but users.info exposed no profile.bot_id"))
    }

    /// An attachment's (url_private, file name, byte count). The size is used for the limit check —
    /// slack-morphism's `SlackFile` has no size, so it is read from raw JSON
    /// (same approach as `resolve_bot_id`).
    pub async fn file_info(&self, file_id: &str) -> Result<(String, String, u64), String> {
        let v = self.get_json("files.info", &[("file", file_id)]).await?;
        let f = v
            .get("file")
            .ok_or_else(|| format!("files.info returned no file for {file_id}"))?;
        let url = f
            .get("url_private")
            .and_then(|v| v.as_str())
            .ok_or("file has no url_private")?;
        let name = f.get("name").and_then(|v| v.as_str()).unwrap_or(file_id);
        let size = f.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
        Ok((url.to_string(), name.to_string(), size))
    }

    // ── Shared conventions for each Slack call the Bridge makes ──

    /// Open Socket Mode, normalize message events and stream them.
    /// AppMention is dropped — the same message also arrives as a Message (a second line of defense next to dedup).
    /// When `fleet` is `Some` (= a gateway with machines), events are handed there **raw, without folding**.
    /// Once it decides who handles them, only our own share comes back to `tx` / `clicks` — so
    /// local delivery goes through the same conversion as a direct connection ([`inbound_of`]).
    pub async fn listen(
        app_token: &str,
        bot_token: &str,
        tx: tokio::sync::mpsc::Sender<InboundMsg>,
        clicks: tokio::sync::mpsc::Sender<PermClick>,
        fleet: Option<tokio::sync::mpsc::Sender<FleetEvent>>,
        catch_up_since_ms: Option<u64>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        // Read back what was posted while no process of ours was connected, once this one is
        if let Some(since_ms) = catch_up_since_ms {
            tokio::spawn(catch_up(bot_token.to_string(), since_ms, tx.clone(), fleet.clone()));
        }
        let token = SlackApiToken::new(app_token.to_string().into());
        let client = Arc::new(SlackClient::new(connector()?));
        let mut listener_env = SlackClientEventsListenerEnvironment::new(client.clone())
            .with_error_handler(on_listener_error)
            .with_user_state(tx)
            .with_user_state(clicks)
            .with_user_state(ReadBackToken(SlackApiToken::new(bot_token.to_string().into())));
        if let Some(fleet) = fleet {
            listener_env = listener_env.with_user_state(fleet);
        }
        let env = Arc::new(listener_env);
        let callbacks = SlackSocketModeListenerCallbacks::new()
            .with_hello_events(|hello, _client, _state| async move {
                SAID_HELLO.store(true, std::sync::atomic::Ordering::SeqCst);
                match connection_warning(hello.num_connections) {
                    Some(w) => LogCtx::default().error("slack", &w),
                    None => LogCtx::default()
                        .info("slack", "socket mode: 1 connection (as it should be)"),
                }
            })
            .with_push_events(on_push_event)
            .with_interaction_events(on_interaction_event);
        let listener =
            SlackClientSocketModeListener::new(&SlackClientSocketModeConfig::new(), env, callbacks);
        listener.listen_for(&token).await?;
        LogCtx::default().info("slack", "socket mode connected");
        listener.serve().await;
        Ok(())
    }

    /// File name used in the inbox. `name` is **external input from Slack** and may contain path separators,
    /// like `a/b.txt` or `../../etc/passwd` — joining it as is could write outside the inbox
    /// (which is why the name is never used raw as a path, as in `{ts}-{fileId}{ext}`).
    /// Take only the last component, drop any remaining separators, and **always end up with one component**. If nothing
    /// usable is left, just the file_id.
    pub fn attachment_file_name(file_id: &str, name: &str) -> String {
        // `Path::file_name()` gives "a/b.txt" → "b.txt", and ".." or "" → None.
        // On Unix `\` is not a separator, so we drop it ourselves
        let one = |s: &str| -> String {
            // trim **before** passing to `Path::new` (so " .. " is not kept as "..")
            let base = std::path::Path::new(s.trim())
                .file_name()
                .map(|b| b.to_string_lossy().into_owned())
                .unwrap_or_default();
            // `"` breaks the envelope attribute (`file_paths="…"`), so drop it
            let base = base.replace(['/', '\\', '"', '\0'], "");
            match base.trim() {
                // Stripping can turn it into "." / ".." (e.g. `".."` wrapped in double quotes)
                "." | ".." => String::new(),
                b => b.to_string(),
            }
        };
        let id = one(file_id);
        let id = if id.is_empty() {
            "attachment".to_string()
        } else {
            id
        };
        match one(name) {
            n if n.is_empty() => id,
            n => format!("{id}-{n}"),
        }
    }

    /// Delete inbox files past their TTL.
    /// **Everything is best-effort** — one unreadable or undeletable file does not stop the sweep.
    /// A file right at the TTL boundary is kept (strict `>`).
    pub fn sweep_inbox(inbox: &std::path::Path, now_ms: u64) {
        let Ok(entries) = std::fs::read_dir(inbox) else {
            return; // not created yet / unreadable — nothing to sweep
        };
        let mut swept = 0usize;
        for e in entries.flatten() {
            let age = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| now_ms.saturating_sub(d.as_millis() as u64));
            if age.is_some_and(|a| a > INBOX_TTL_MS) && std::fs::remove_file(e.path()).is_ok() {
                swept += 1;
            }
        }
        if swept > 0 {
            LogCtx::default().info(
                "download",
                &format!("swept {swept} stale inbox file(s) (ttl {INBOX_TTL_MS}ms)"),
            );
        }
    }

    /// Give up on a Slack call during restart after 5 seconds. Everything sent here is decoration that is "nice if it lands",
    /// and one hang must not block writing the marker and exit(0).
    /// Failures and timeouts are logged and we move on.
    pub async fn brief_call<T>(
        label: &str,
        call: impl std::future::Future<Output = Result<T, String>>,
        ctx: &LogCtx,
    ) -> Option<T> {
        const CAP: std::time::Duration = std::time::Duration::from_secs(5);
        match tokio::time::timeout(CAP, call).await {
            Ok(Ok(v)) => Some(v),
            Ok(Err(e)) => {
                ctx.error("bridge", &format!("{label}: {e}"));
                None
            }
            Err(_) => {
                ctx.error(
                    "bridge",
                    &format!("{label}: timed out after {}s — carrying on", CAP.as_secs()),
                );
                None
            }
        }
    }

}

/// The `messages` of a `conversations.history` / `.replies` page (none when it has no such list).
fn messages_of(page: &serde_json::Value) -> impl Iterator<Item = &serde_json::Value> {
    page["messages"].as_array().into_iter().flatten()
}

fn str_of<'a>(m: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    m.get(key).and_then(|v| v.as_str())
}

/// One message of a page, read field by field — the blocks are never looked at.
/// What a post shows, as text. **A post made of blocks is read from its blocks**: its `text` is
/// only the notification's line ("許可の確認: Bash"), so a reader saw nothing of what a permission
/// prompt asked until it was answered (2026-12-06). Markdown blocks give their text, and the
/// buttons their labels in brackets.
fn shown_text(m: &serde_json::Value) -> String {
    let plain = str_of(m, "text").unwrap_or_default().to_string();
    // A person's post keeps its text: that is what they typed. Unless Slack stored only its
    // placeholder there — then the words are in the blocks (`rich_text::post_text`)
    let is_bot = m.get("bot_id").is_some_and(|b| !b.is_null());
    if !is_bot {
        return rich_text::post_text(Some(&plain), &m["blocks"]).unwrap_or(plain);
    }
    let Some(blocks) = m.get("blocks").and_then(|b| b.as_array()).filter(|_| is_bot) else { return plain };
    let mut parts: Vec<String> = Vec::new();
    for b in blocks {
        match b.get("type").and_then(|t| t.as_str()) {
            Some("markdown") => {
                if let Some(t) = str_of(b, "text") {
                    parts.push(t.to_string());
                }
            }
            // Slack keeps a markdown block as rich text: read it back as text
            Some("rich_text") => {
                let t = rich_text_of(b);
                if !t.trim().is_empty() {
                    parts.push(t.trim_end().to_string());
                }
            }
            Some("section") => {
                if let Some(t) = b.pointer("/text/text").and_then(|t| t.as_str()) {
                    parts.push(t.to_string());
                }
            }
            Some("actions") => {
                let labels: Vec<String> = b
                    .get("elements")
                    .and_then(|e| e.as_array())
                    .into_iter()
                    .flatten()
                    .filter_map(|e| e.pointer("/text/text").and_then(|t| t.as_str()))
                    .map(|t| format!("[{t}]"))
                    .collect();
                if !labels.is_empty() {
                    parts.push(labels.join(" "));
                }
            }
            _ => {}
        }
    }
    if parts.is_empty() { plain } else { parts.join("\n") }
}

/// A rich text block as plain text: its sections, lists, quotes and code blocks in order, with
/// code in backticks and bold in `**`, so the reader sees what the post shows.
fn rich_text_of(b: &serde_json::Value) -> String {
    fn inline(els: &serde_json::Value) -> String {
        let mut s = String::new();
        for e in els.as_array().into_iter().flatten() {
            let style = |k: &str| e.pointer(&format!("/style/{k}")).and_then(|v| v.as_bool()).unwrap_or(false);
            let t = match e.get("type").and_then(|t| t.as_str()) {
                Some("text") => e.get("text").and_then(|t| t.as_str()).unwrap_or_default().to_string(),
                Some("link") => e
                    .get("text")
                    .and_then(|t| t.as_str())
                    .or_else(|| e.get("url").and_then(|t| t.as_str()))
                    .unwrap_or_default()
                    .to_string(),
                Some("emoji") => format!(":{}:", e.get("name").and_then(|t| t.as_str()).unwrap_or_default()),
                Some("channel") => format!("<#{}>", e.get("channel_id").and_then(|t| t.as_str()).unwrap_or_default()),
                Some("user") => format!("<@{}>", e.get("user_id").and_then(|t| t.as_str()).unwrap_or_default()),
                _ => String::new(),
            };
            let t = if style("code") { format!("`{t}`") } else { t };
            let t = if style("bold") && !t.trim().is_empty() { format!("**{t}**") } else { t };
            s.push_str(&t);
        }
        s
    }
    fn walk(e: &serde_json::Value, out: &mut String, depth: usize) {
        match e.get("type").and_then(|t| t.as_str()) {
            Some("rich_text_section") | Some("rich_text_header") => {
                out.push_str(&inline(&e["elements"]));
                if !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            Some("rich_text_preformatted") => {
                out.push_str(&format!("```{}```\n", inline(&e["elements"])));
            }
            Some("rich_text_quote") => {
                out.push_str(&format!("> {}\n", inline(&e["elements"])));
            }
            Some("rich_text_list") => {
                let bullet = if e.get("style").and_then(|s| s.as_str()) == Some("ordered") { "1." } else { "•" };
                let indent = "    ".repeat(e.get("indent").and_then(|i| i.as_u64()).unwrap_or(0) as usize);
                for item in e["elements"].as_array().into_iter().flatten() {
                    out.push_str(&format!("{indent}{bullet} {}\n", inline(&item["elements"]).trim_end()));
                }
            }
            _ => {
                for c in e.get("elements").and_then(|x| x.as_array()).into_iter().flatten() {
                    if depth < 4 {
                        walk(c, out, depth + 1);
                    }
                }
            }
        }
    }
    let mut out = String::new();
    for e in b.get("elements").and_then(|x| x.as_array()).into_iter().flatten() {
        walk(e, &mut out, 0);
    }
    out
}

fn fetched_msg(m: &serde_json::Value) -> FetchedMsg {
    FetchedMsg {
        ts: str_of(m, "ts").unwrap_or_default().to_string(),
        user: str_of(m, "user").unwrap_or("bot").to_string(),
        text: shown_text(m),
        thread_ts: str_of(m, "thread_ts").map(str::to_string),
    }
}

/// The message at `ts` from a `conversations.replies` page asked for that ts. None when the page
/// holds something else first (the thread root can come back instead).
fn message_at_of(page: &serde_json::Value, ts: &str) -> Option<MessageAt> {
    let m = messages_of(page).next()?;
    if str_of(m, "ts") != Some(ts) {
        return None;
    }
    Some(MessageAt {
        user: str_of(m, "user").map(str::to_string),
        is_bot: m.get("bot_id").is_some_and(|b| !b.is_null()),
        thread_ts: str_of(m, "thread_ts").unwrap_or(ts).to_string(),
    })
}

/// The name for a thread's agent session, or `None` when nothing usable is left.
///
/// **Slack's reference gives no character set for a title** — only that `invalid_name` means
/// "not valid for a channel name", and the channel-name rule (lowercase, digits, `-` `_`) is not
/// what it does. Measured 2026-10-03, one rename per character: letters of any script, ASCII and
/// full-width digits, plain spaces, emoji and `- _ . , ! ? ( ) & ' " = |` pass. Everything else is
/// refused, and one refused character refuses the whole title: Japanese punctuation (`、` `。`
/// `「」` `・`), the full-width space, dashes, arrows, `…`, `²`, and ASCII
/// `: / @ # + * ~ % $ < > [ ] { } ; ` ^ \`.
///
/// So keep the accepted set and turn the rest into a space: `スレッド名、調査` reads as
/// `スレッド名 調査` rather than running together. The agent is told the same set in
/// `set_thread_title`'s description; this is for when it does not listen.
/// The limit is 200 characters, counted in chars so multi-byte text is not cut mid-character.
pub fn session_title(topic: &str) -> Option<String> {
    let spaced: String = without_markup(topic)
        .chars()
        .map(|c| if title_char(c) { c } else { ' ' })
        .collect();
    let kept = spaced.split_whitespace().collect::<Vec<_>>().join(" ");
    (!kept.is_empty()).then(|| kept.chars().take(200).collect())
}

/// One character Slack takes in a session title (measured — see [`session_title`]).
fn title_char(c: char) -> bool {
    c.is_alphabetic()
        || c.is_ascii_digit()
        || ('０'..='９').contains(&c)
        // Emoji. Only the block that was measured; symbols elsewhere (☆, ✓) are left out
        || ('\u{1F000}'..='\u{1FAFF}').contains(&c)
        || matches!(c, ' ' | '-' | '_' | '.' | ',' | '!' | '?' | '(' | ')' | '&' | '\'' | '"' | '=' | '|')
}

/// The text with Slack's `<@U…>` / `<#C…|name>` / `<!here>` spans taken out, and a link
/// `<https://…|label>` reduced to its label (a bare `<https://…>` goes entirely). A title is read
/// by a person, and Slack does not resolve the markup there — the first thread named this way came
/// out as `<U0B6P89FM4N> new session 2`, with even the `@` eaten, and a pasted link as
/// `<httpspersonal-bat1455.slack.comarchives`.
fn without_markup(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find('<') {
        let after = &rest[i + 1..];
        let markup = after.starts_with(['@', '#', '!'])
            || after.starts_with("http://")
            || after.starts_with("https://")
            || after.starts_with("mailto:");
        match after.find('>').filter(|_| markup) {
            Some(end) => {
                out.push_str(&rest[..i]);
                if after.starts_with(['@', '#', '!']) {
                    // A mention's label is not taken: `<#C…|name>` would put a channel in the title
                } else if let Some((_, label)) = after[..end].split_once('|') {
                    out.push_str(label);
                }
                rest = &after[end + 1..];
            }
            // Not markup, or an unclosed `<@…`: just text
            None => {
                out.push_str(&rest[..i + 1]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Helpers every Slack port gets, real or fake.
impl dyn Chat {
    /// Send one assistant status call and log it. **best-effort, but never silent** —
    /// both success and failure are logged. Not blocking the caller is the caller's responsibility.
    pub async fn presence(&self, channel: &str, thread_ts: &str, presence: crate::chat::Presence) {
        let ctx = LogCtx {
            session_id: None,
            thread_key: Some(ThreadKey::new(channel, thread_ts)),
        };
        let what = presence.word();
        match self.set_presence(channel, thread_ts, presence).await {
            Ok(()) => ctx.debug("bridge", &format!("session {what}")),
            Err(e) => ctx.debug("bridge", &format!("session {what} failed: {e}")),
        }
    }

    /// The actual post for a Bridge direct answer. Called from an already spawned context (a probe's answer arrives 60 seconds later).
    /// Failures are only logged — a command's answer lives outside the unanswered ledger.
    pub async fn post_now(&self, channel: &str, thread_ts: &str, text: String, key: &ThreadKey) {
        if let Err(e) = self
            .post_message_no_unfurl(channel, &text, Some(thread_ts))
            .await
        {
            LogCtx {
                session_id: None,
                thread_key: Some(key.clone()),
            }
            .error(
                "bridge",
                &format!("command post failed for {channel}:{thread_ts}: {e}"),
            );
        }
    }
}

/// Time allowed for a download: 60 seconds, used both for curl's `--max-time`
/// and for the overall deadline of prefetching on receive.
pub const DOWNLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// A `users.info` / `users.list` member, read from raw JSON. An app's bot user is `is_bot`;
/// Slackbot is not, but nobody needs to invite it.
fn user_brief_of(u: &serde_json::Value) -> crate::chat::UserBrief {
    let s = |v: &serde_json::Value| v.as_str().filter(|x| !x.is_empty()).map(str::to_string);
    crate::chat::UserBrief {
        id: s(&u["id"]).unwrap_or_default(),
        name: s(&u["profile"]["display_name"]).or_else(|| s(&u["real_name"])).or_else(|| s(&u["name"])).unwrap_or_default(),
        is_bot: u["is_bot"].as_bool() == Some(true),
        deleted: u["deleted"].as_bool() == Some(true),
        tz: s(&u["tz"]),
    }
}

#[async_trait::async_trait]
impl crate::chat::Chat for Api {
    async fn post_message(
        &self,
        channel: &str,
        text: &str,
        thread_ts: Option<&str>,
    ) -> Result<String, String> {
        Api::post_message(self, channel, text, thread_ts).await
    }
    async fn post_message_no_unfurl(
        &self,
        channel: &str,
        text: &str,
        thread_ts: Option<&str>,
    ) -> Result<String, String> {
        Api::post_message_no_unfurl(self, channel, text, thread_ts).await
    }
    async fn post_markdown(
        &self,
        channel: &str,
        text: &str,
        thread_ts: Option<&str>,
    ) -> Result<String, String> {
        Api::post_markdown(self, channel, text, thread_ts).await
    }
    async fn post_blocks(
        &self,
        channel: &str,
        text: &str,
        blocks: serde_json::Value,
        thread_ts: Option<&str>,
    ) -> Result<String, String> {
        Api::post_blocks(self, channel, text, blocks, thread_ts).await
    }
    async fn update_message(&self, channel: &str, ts: &str, text: &str) -> Result<(), String> {
        Api::update_message(self, channel, ts, text).await
    }
    async fn update_markdown(&self, channel: &str, ts: &str, text: &str) -> Result<(), String> {
        Api::update_markdown(self, channel, ts, text).await
    }
    async fn update_blocks(
        &self,
        channel: &str,
        ts: &str,
        text: &str,
        blocks: serde_json::Value,
    ) -> Result<(), String> {
        Api::update_blocks(self, channel, ts, text, blocks).await
    }
    async fn delete_message(&self, channel: &str, ts: &str) -> Result<(), String> {
        Api::delete_message(self, channel, ts).await
    }
    async fn add_reaction(&self, channel: &str, ts: &str, emoji: &str) -> Result<(), String> {
        Api::add_reaction(self, channel, ts, emoji).await
    }
    async fn remove_reaction(&self, channel: &str, ts: &str, emoji: &str) -> Result<(), String> {
        Api::remove_reaction(self, channel, ts, emoji).await
    }
    async fn flip_to_received(&self, channel: &str, message_ts: &str, ack: &str) {
        flip_to_received(self, channel, message_ts, ack).await
    }
    async fn post_perm_prompt(
        &self,
        channel: &str,
        thread_ts: &str,
        req_id: &str,
        tool_name: &str,
        tool_input: &serde_json::Value,
    ) -> Result<String, String> {
        Api::post_perm_prompt(self, channel, thread_ts, req_id, tool_name, tool_input).await
    }

    async fn post_dialog_prompt(
        &self,
        channel: &str,
        thread_ts: &str,
        req_id: &str,
        dialog: &crate::agent::Dialog,
    ) -> Result<String, String> {
        Api::post_dialog_prompt(self, channel, thread_ts, req_id, dialog).await
    }

    async fn post_questions(
        &self,
        channel: &str,
        thread_ts: &str,
        req_id: &str,
        questions: &[crate::agent::Question],
    ) -> Result<String, String> {
        Api::post_questions(self, channel, thread_ts, req_id, questions).await
    }
    async fn post_confirmation(
        &self,
        channel: &str,
        thread_ts: &str,
        req_id: &str,
        c: &crate::agent::confirmation::Confirmation,
    ) -> Result<String, String> {
        Api::post_confirmation(self, channel, thread_ts, req_id, c).await
    }
    async fn open_dm(&self, user_id: &str) -> Result<String, String> {
        Api::open_dm(self, user_id).await
    }
    async fn history(&self, channel: &str, limit: u16) -> Result<Vec<FetchedMsg>, String> {
        Api::history(self, channel, limit).await
    }
    async fn replies(
        &self,
        channel: &str,
        thread_ts: &str,
        limit: u16,
    ) -> Result<Vec<FetchedMsg>, String> {
        Api::replies(self, channel, thread_ts, limit).await
    }
    async fn newer_in_thread(&self, channel: &str, thread_ts: &str, after_ts: &str, limit: u16) -> Result<usize, String> {
        let limit = limit.to_string();
        let page = self
            .get_json(
                "conversations.replies",
                &[("channel", channel), ("ts", thread_ts), ("oldest", after_ts), ("inclusive", "false"), ("limit", &limit)],
            )
            .await?;
        let after: f64 = after_ts.parse().unwrap_or(0.0);
        // The thread's root comes back first whatever `oldest` says
        Ok(messages_of(&page)
            .filter(|m| str_of(m, "ts").and_then(|t| t.parse::<f64>().ok()).is_some_and(|t| t > after))
            .count())
    }
    async fn thread_posts(&self, channel: &str, thread_ts: &str) -> Result<Vec<FetchedMsg>, String> {
        Api::thread_posts(self, channel, thread_ts).await
    }
    async fn parent_thread_of(&self, channel: &str, ts: &str) -> Option<String> {
        Api::parent_thread_of(self, channel, ts).await
    }
    async fn message_at(&self, channel: &str, ts: &str) -> Option<MessageAt> {
        Api::message_at(self, channel, ts).await
    }
    async fn thread_root_gone(&self, channel: &str, thread_ts: &str) -> bool {
        Api::thread_root_gone(self, channel, thread_ts).await
    }
    /// As plain JSON: the library has no model for the newer blocks (`data_table`).
    async fn publish_home(&self, user: &str, view: serde_json::Value) -> Result<(), String> {
        let req = serde_json::json!({"user_id": user, "view": view});
        self.client
            .open_session(&self.token)
            .http_session_api
            .http_post::<_, serde_json::Value>("views.publish", &req, None)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    async fn get_permalink(&self, channel: &str, ts: &str) -> Result<String, String> {
        Api::get_permalink(self, channel, ts).await
    }
    async fn has_message(&self, channel: &str, ts: &str) -> Option<bool> {
        match self.get_json("chat.getPermalink", &[("channel", channel), ("message_ts", ts)]).await {
            Ok(_) => Some(true),
            Err(e) if e.contains("message_not_found") || e.contains("channel_not_found") => Some(false),
            Err(_) => None,
        }
    }
    async fn channel_display_name(&self, channel: &str) -> Option<String> {
        Api::channel_display_name(self, channel).await
    }
    async fn channel_info(&self, channel: &str) -> Result<(String, String, String), String> {
        let c = self.get_json("conversations.info", &[("channel", channel)]).await?;
        let c = c.get("channel").cloned().unwrap_or_default();
        let s = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_string();
        Ok((s(&c["name"]), s(&c["topic"]["value"]), s(&c["purpose"]["value"])))
    }
    async fn channel_state(&self, channel: &str) -> crate::chat::ChannelState {
        use crate::chat::ChannelState as S;
        match self.get_json("conversations.info", &[("channel", channel)]).await {
            Ok(c) if c["channel"]["is_archived"].as_bool() == Some(true) => S::Archived,
            Ok(c) => S::Open { private: c["channel"]["is_private"].as_bool() == Some(true) },
            // Only this answer means deleted: any other error says nothing about the channel
            Err(e) if e.contains("channel_not_found") => S::Gone,
            Err(_) => S::Unknown,
        }
    }
    async fn channel_has_member(&self, channel: &str, user: &str) -> Option<bool> {
        let mut cursor = String::new();
        loop {
            let mut q = vec![("channel", channel), ("limit", "1000")];
            if !cursor.is_empty() {
                q.push(("cursor", cursor.as_str()));
            }
            let page = self.get_json("conversations.members", &q).await.ok()?;
            if page["members"].as_array()?.iter().any(|m| m.as_str() == Some(user)) {
                return Some(true);
            }
            cursor = page["response_metadata"]["next_cursor"].as_str().unwrap_or_default().to_string();
            if cursor.is_empty() {
                return Some(false);
            }
        }
    }
    async fn set_channel_topic(&self, channel: &str, topic: &str) -> Result<(), String> {
        let req = SlackApiConversationsSetTopicRequest::new(channel.into(), topic.to_string());
        self.client.open_session(&self.token).conversations_set_topic(&req).await.map(|_| ()).map_err(|e| e.to_string())
    }
    async fn set_channel_purpose(&self, channel: &str, purpose: &str) -> Result<(), String> {
        let req = SlackApiConversationsSetPurposeRequest::new(channel.into(), purpose.to_string());
        self.client.open_session(&self.token).conversations_set_purpose(&req).await.map(|_| ()).map_err(|e| e.to_string())
    }
    async fn delete_change_notices(&self, channel: &str) -> Result<usize, String> {
        let page = self.get_json("conversations.history", &[("channel", channel), ("limit", "5")]).await?;
        let mut gone = 0;
        // A person's change is theirs to keep: Slack refuses the bot's delete of it, which is fine
        for m in messages_of(&page).filter(|m| matches!(str_of(m, "subtype"), Some("channel_topic" | "channel_purpose"))) {
            let Some(ts) = str_of(m, "ts") else { continue };
            if Api::delete_message(self, channel, ts).await.is_ok() {
                gone += 1;
            }
        }
        Ok(gone)
    }
    async fn create_channel(&self, name: &str) -> Result<String, String> {
        let req = SlackApiConversationsCreateRequest::new(name.to_string()).with_is_private(false);
        let res = self.client.open_session(&self.token).conversations_create(&req).await.map_err(|e| e.to_string())?;
        Ok(res.channel.id.to_string())
    }
    async fn join_channel(&self, channel: &str) -> Result<(), String> {
        let req = SlackApiConversationsJoinRequest::new(channel.into());
        self.client.open_session(&self.token).conversations_join(&req).await.map(|_| ()).map_err(|e| e.to_string())
    }
    async fn invite_to_channel(&self, channel: &str, user: &str) -> Result<(), String> {
        let req = SlackApiConversationsInviteRequest::new(channel.into(), vec![user.into()]);
        self.client.open_session(&self.token).conversations_invite(&req).await.map(|_| ()).map_err(|e| e.to_string())
    }
    async fn user_brief(&self, user: &str) -> Result<crate::chat::UserBrief, String> {
        let v = self.get_json("users.info", &[("user", user)]).await?;
        Ok(user_brief_of(&v["user"]))
    }
    async fn find_users(&self, name: &str) -> Result<Vec<crate::chat::UserBrief>, String> {
        /// Pages of 200; a workspace bigger than this is not what this tool is for.
        const MAX_PAGES: usize = 10;
        let want = name.trim().trim_start_matches('@').to_lowercase();
        let mut found = Vec::new();
        let mut cursor = String::new();
        for _ in 0..MAX_PAGES {
            let mut params = vec![("limit", "200")];
            if !cursor.is_empty() {
                params.push(("cursor", cursor.as_str()));
            }
            let page = self.get_json("users.list", &params).await?;
            for u in page["members"].as_array().into_iter().flatten() {
                let names = [&u["name"], &u["real_name"], &u["profile"]["display_name"], &u["profile"]["real_name"]];
                let hit = names.iter().any(|n| n.as_str().is_some_and(|n| n.to_lowercase() == want));
                let b = user_brief_of(u);
                if hit && !b.deleted {
                    found.push(b);
                }
            }
            cursor = page["response_metadata"]["next_cursor"].as_str().unwrap_or_default().to_string();
            if cursor.is_empty() {
                break;
            }
        }
        Ok(found)
    }
    async fn bot_channels(&self) -> Result<Vec<(String, String)>, String> {
        Api::bot_channels(self).await
    }
    async fn is_member(&self, channel: &str) -> Result<bool, String> {
        // A private channel the bot is not in does not exist as far as the bot can see
        match self.get_json("conversations.info", &[("channel", channel)]).await {
            Ok(c) => Ok(c["channel"]["is_member"].as_bool() == Some(true)),
            Err(e) if e.contains("channel_not_found") => Ok(false),
            Err(e) => Err(e),
        }
    }
    async fn channel_gone(&self, channel: &str) -> bool {
        self.get_json("conversations.info", &[("channel", channel)])
            .await
            .is_err_and(|e| e.contains("channel_not_found"))
    }
    async fn user_display_name(&self, user: &str) -> Option<String> {
        Api::user_display_name(self, user).await
    }
    async fn auth_test(&self) -> Result<(String, Option<String>), String> {
        Api::auth_test(self).await
    }
    async fn resolve_bot_id(&self, user_id: &str) -> Result<Option<String>, String> {
        Api::resolve_bot_id(self, user_id).await
    }
    async fn file_info(&self, file_id: &str) -> Result<(String, String, u64), String> {
        Api::file_info(self, file_id).await
    }
    async fn download_to(&self, url: &str, dest: &std::path::Path) -> Result<(), String> {
        Api::download_to(self, url, dest).await
    }
    async fn download_attachment(
        &self,
        file_id: &str,
        state_dir: &std::path::Path,
    ) -> Result<String, String> {
        download_attachment(self, file_id, state_dir).await
    }
    async fn upload_file(
        &self,
        channel: &str,
        thread_ts: Option<&str>,
        path: &std::path::Path,
    ) -> Result<String, String> {
        Api::upload_file(self, channel, thread_ts, path).await
    }
    async fn set_presence(
        &self,
        channel: &str,
        thread_ts: &str,
        presence: crate::chat::Presence,
    ) -> Result<(), String> {
        Api::set_presence(self, channel, thread_ts, presence).await
    }
    async fn rename_session(
        &self,
        channel: &str,
        thread_ts: &str,
        title: &str,
    ) -> Result<(), String> {
        Api::rename_session(self, channel, thread_ts, title).await
    }
}

// ── reading what Slack sends (Socket Mode events, button clicks) ────────────

/// A raw Slack event taken in by the gateway. Kept **in a form that can be forwarded to a machine as is**
/// (deciding which machine handles it is the job of `bridge::gateway`; this only carries it).
#[derive(Debug, Clone)]
pub enum FleetEvent {
    Event {
        name: String,
        event: serde_json::Value,
    },
    Action {
        action: serde_json::Value,
        body: serde_json::Value,
    },
    /// Somebody types in a menu that asks for its lines. `answer` takes them, each its text and its value.
    Suggest {
        body: serde_json::Value,
        answer: tokio::sync::mpsc::Sender<Vec<(String, String)>>,
    },
}

/// Events the gateway forwards to a machine. **Only those the Bridge knows how to handle** — kinds not listed here
/// get no name and are dropped (this match is the subscription table itself).
fn fleet_event_of(ev: &SlackEventCallbackBody) -> Option<FleetEvent> {
    let (name, value) = match ev {
        SlackEventCallbackBody::Message(e) => ("message", serde_json::to_value(e)),
        SlackEventCallbackBody::ReactionAdded(e) => ("reaction_added", serde_json::to_value(e)),
        SlackEventCallbackBody::ReactionRemoved(e) => ("reaction_removed", serde_json::to_value(e)),
        SlackEventCallbackBody::MemberJoinedChannel(e) => {
            ("member_joined_channel", serde_json::to_value(e))
        }
        SlackEventCallbackBody::AgentSessionStopped(e) => {
            ("agent_session_stopped", serde_json::to_value(e))
        }
        SlackEventCallbackBody::AgentSessionTitleChanged(e) => {
            ("agent_session_title_changed", serde_json::to_value(e))
        }
        SlackEventCallbackBody::AppHomeOpened(e) => ("app_home_opened", serde_json::to_value(e)),
        _ => return None,
    };
    Some(FleetEvent::Event {
        name: name.to_string(),
        event: value.ok()?,
    })
}

/// One pressed approval button. `action_id` is `perm:<action>:<reqId>`.
#[derive(Debug, Clone)]
pub struct PermClick {
    pub req_id: String,
    /// `allow` / `deny` / `allow-thread` / `allow-channel`
    pub action: String,
    /// Who pressed it (for audit and logs).
    pub by: String,
    /// What the message's inputs held when it was pressed (Slack's `state`) — the question
    /// form's radio buttons, checkboxes and text boxes. `Null` for a plain button.
    pub state: serde_json::Value,
    /// The button's own `value`. Empty when it has none.
    pub value: String,
    /// The message the button sits on. Empty for a press that didn't come from a message.
    pub message_ts: String,
}

/// The `action` of an answer the gateway hands over for a permission prompt (the Lead's, or the
/// Owner's press on the gateway's notice). No Slack button carries it.
pub const GW_ALLOW: &str = "gw-allow";
pub const GW_DENY: &str = "gw-deny";
/// The buttons on the gateway's notice to the Owner: `perm:<action>:<confirmation id>`.
pub const OWNER_ALLOW: &str = "owner-allow";
pub const OWNER_DENY: &str = "owner-deny";
/// The buttons on the gateway's notice of a choice screen, one per row: `owner-pick-<row>`.
pub const OWNER_PICK: &str = "owner-pick-";

/// The row an `owner-pick-<row>` press names.
pub fn owner_pick_row(action: &str) -> Option<usize> {
    action.strip_prefix(OWNER_PICK)?.parse().ok()
}

/// The `action` of the two answers to a [`FolderOffer`](crate::bridge::state::FolderOffer).
pub const FOLDER_YES: &str = "mkdir-yes";
pub const FOLDER_NO: &str = "mkdir-no";
/// The question and its two buttons. `value` is the encoded offer.
pub fn folder_offer_blocks(question: &str, value: &str) -> serde_json::Value {
    let button = |label: String, action: &str, style: Option<&str>| {
        let mut b = serde_json::json!({
            "type": "button",
            "action_id": format!("perm:{action}:folder"),
            "text": {"type": "plain_text", "text": label},
            "value": value,
        });
        if let Some(s) = style {
            b["style"] = s.into();
        }
        b
    };
    serde_json::json!([
        {"type": "markdown", "text": question},
        {"type": "actions", "elements": [
            button(crate::t!("Yes, create it", "はい、作ります"), FOLDER_YES, Some("primary")),
            button(crate::t!("No", "いいえ"), FOLDER_NO, None),
        ]},
    ])
}

/// The buttons on "which machine should handle this channel?".
pub const JOIN_PICK: &str = "join-pick";
pub const JOIN_LATER: &str = "join-later";
/// Slack allows 25 elements in one `actions` block; one of them is "later".
pub const JOIN_MAX_BUTTONS: usize = 24;

/// The question and one button per machine, then "later". `machines` is (label, value) — the value
/// is what the press hands back, so a machine's name never has to fit in an `action_id`.
/// **The ids are numbered**, which keeps them unique within the message whatever the names are.
/// Only the first [`JOIN_MAX_BUTTONS`] get a button; the caller names the rest in the question.
pub fn join_offer_blocks(question: &str, machines: &[(String, String)], later_value: &str) -> serde_json::Value {
    let mut buttons: Vec<serde_json::Value> = machines
        .iter()
        .take(JOIN_MAX_BUTTONS)
        .enumerate()
        .map(|(i, (label, value))| {
            serde_json::json!({
                "type": "button",
                "action_id": format!("perm:{JOIN_PICK}:{i}"),
                "text": {"type": "plain_text", "text": label},
                "value": value,
            })
        })
        .collect();
    buttons.push(serde_json::json!({
        "type": "button",
        "action_id": format!("perm:{JOIN_LATER}:0"),
        "text": {"type": "plain_text", "text": crate::t!("Later", "あとで")},
        "value": later_value,
    }));
    serde_json::json!([
        {"type": "markdown", "text": question},
        {"type": "actions", "elements": buttons},
    ])
}

/// Block Kit buttons. Only **the fact that it was pressed** is passed to the main loop; no decision is made here
/// (Slack resends if event handling does not return within 3 seconds).
/// Slack sends `hello` on every connection, carrying **the number of connections the app currently holds**
/// (`num_connections`). The Web API has no way to return that count, so this is the only clue.
///
/// **Even a healthy state has 2.** slack-morphism opens two by default
/// (`SlackClientSocketModeConfig::DEFAULT_CONNECTIONS_COUNT = 2`: redundancy so one keeps receiving while Slack
/// periodically asks the other to reconnect; they are in the same process, so nothing is lost).
/// The startup log on a real machine also showed hello twice, counting `1` → `2` (measured 2026-08-01).
///
/// **From the third on it is an accident.** It means another process is connected with the same app token,
/// and Slack does not duplicate events — it **splits them between the two**. This design relies on exactly
/// one instance ever being connected to Slack. **We cannot tell who is connected** — only the count — but
/// that is far better than silently losing half the events, so we report it.
///
/// > `SlackSocketModeHelloEvent` **cannot be referenced by name** from slack-morphism 2.24.0
/// > (`models` is private and the glob re-export is shadowed by a module of the same name). So we do not write the type
/// > and take it with a closure whose argument type is inferred.
/// The number of connections this process opens itself. Anything above it belongs to **someone else**.
const OWN_CONNECTIONS: u32 = 2;

/// **Pure function** — returns what to say if the count exceeds our own.
pub fn connection_warning(num_connections: u32) -> Option<String> {
    (num_connections > OWN_CONNECTIONS).then(|| {
        format!(
            "socket mode: this Slack app has {num_connections} live connections but this Bridge \
         opens {OWN_CONNECTIONS} — someone else is consuming events. Slack SPLITS them at \
         random between consumers (it does not copy), so half of them land nowhere. \
         Another Bridge, or a dev/production token mix-up."
        )
    })
}

/// The lines for a menu that asks for them while somebody types in it. They go back in the answer to the
/// event itself, for which Slack waits three seconds.
async fn suggested(ev: &SlackInteractionBlockSuggestionEvent, state: &SlackClientEventsUserState) -> SlackInteractionResponse {
    let fleet = state.read().await.get_user_state::<tokio::sync::mpsc::Sender<FleetEvent>>().cloned();
    let (answer, mut lines) = tokio::sync::mpsc::channel(1);
    if let Some(fleet) = fleet {
        let body = serde_json::to_value(ev).unwrap_or_default();
        if let Err(e) = fleet.send(FleetEvent::Suggest { body, answer }).await {
            LogCtx::default().error("slack", &format!("fleet queue closed: {e}"));
        }
    }
    let lines = tokio::time::timeout(std::time::Duration::from_millis(2_500), lines.recv()).await;
    if lines.is_err() {
        LogCtx::default().error("slack", "no lines in time for a menu that asked for them");
    }
    let options = lines.ok().flatten().unwrap_or_default().into_iter().map(|(text, value)| SlackBlockChoiceItem::new(text.into(), value)).collect();
    SlackBlockSuggestionResponse::Options(SlackBlockSuggestionOptions::new(options)).into()
}

async fn on_interaction_event(
    event: SlackInteractionEvent,
    _client: Arc<SlackHyperClient>,
    state: SlackClientEventsUserState,
) -> UserCallbackResult<SlackInteractionResponse> {
    // Record **the fact that it arrived**. With Interactivity disabled in the Slack app, not a single line
    // shows up here — this one line tells whether "pressing does nothing" is on the settings side or ours
    if let SlackInteractionEvent::BlockSuggestion(ev) = &event {
        return Ok(suggested(ev, &state).await);
    }
    let (start, came) = (std::time::Instant::now(), crate::clock::now_ms());
    let SlackInteractionEvent::BlockActions(ev) = event else {
        LogCtx::default().debug("slack", "interaction (not block_actions) — ignored");
        return Ok(SlackInteractionResponse::Empty);
    };
    let by = ev
        .user
        .as_ref()
        .map(|u| u.id.to_string())
        .unwrap_or_default();
    let actions: Vec<_> = ev.actions.clone().into_iter().flatten().collect();
    if actions.is_empty() {
        LogCtx::default().error("slack", &format!("a press by {by} came with no action in it"));
    }
    {
        let guard = state.read().await;
        if let Some(fleet) = guard.get_user_state::<tokio::sync::mpsc::Sender<FleetEvent>>() {
            let mut body = serde_json::to_value(SlackInteractionBlockActionsEvent {
                actions: Some(actions.clone()),
                ..ev.clone()
            })
            .unwrap_or(serde_json::Value::Null);
            if body.is_object() {
                timed(&mut body, came, start);
            }
            for a in &actions {
                let action = serde_json::to_value(a).unwrap_or(serde_json::Value::Null);
                if let Err(e) = fleet
                    .send(FleetEvent::Action {
                        action,
                        body: body.clone(),
                    })
                    .await
                {
                    LogCtx::default().error("slack", &format!("fleet queue closed: {e}"));
                }
            }
            return Ok(SlackInteractionResponse::Empty);
        }
    }
    LogCtx::default().debug(
        "slack",
        &format!(
            "interaction block_actions by={by} actions={}",
            actions.len()
        ),
    );
    let body = serde_json::to_value(&ev).unwrap_or(serde_json::Value::Null);
    for a in actions {
        let action = serde_json::to_value(&a).unwrap_or(serde_json::Value::Null);
        let Some(click) = perm_click_from_relay(&action, &body) else {
            continue;
        };
        let guard = state.read().await;
        match guard.get_user_state::<tokio::sync::mpsc::Sender<PermClick>>() {
            Some(tx) => {
                if let Err(e) = tx.send(click).await {
                    LogCtx::default().error("slack", &format!("perm click dropped: {e}"));
                }
            }
            None => LogCtx::default().error("slack", "no perm-click channel in listener state"),
        }
    }
    Ok(SlackInteractionResponse::Empty)
}

/// Note on a press when it came and how long it took until Slack could be answered.
fn timed(body: &mut serde_json::Value, came_ms: u64, start: std::time::Instant) {
    body["came_ms"] = came_ms.into();
    body["answered_us"] = (start.elapsed().as_micros() as u64).into();
}

/// Catch-all for when slack-morphism **could not read an event and dropped it**. The default handler
/// writes only to `tracing`, so nothing reaches our log — "Slack did not send it" and
/// "we could not read it" become indistinguishable (this dragged out the deletion investigation on 2026-07-31).
///
/// Unreadable cases really exist: slack-morphism keeps message kinds (`subtype`) as **a fixed list**,
/// and a kind not on it drops the whole `SlackMessageEvent`. The day Slack adds a new kind we would
/// silently miss events, so at least leave one line.
fn on_listener_error(
    err: Box<dyn std::error::Error + Send + Sync>,
    _client: Arc<SlackHyperClient>,
    state: SlackClientEventsUserState,
) -> HttpStatusCode {
    // The bot's Home holds blocks the library has no model for, so every press there lands here
    let body = err.downcast_ref::<slack_morphism::errors::SlackClientProtocolError>().and_then(|e| e.json_body.as_deref());
    let (start, came) = (std::time::Instant::now(), crate::clock::now_ms());
    let mut ours = body.map(home_events_of).unwrap_or_default();
    if !ours.is_empty() {
        // Slack is answered as soon as this returns
        for item in &mut ours {
            if let FleetEvent::Action { body, .. } = item {
                timed(body, came, start);
            }
        }
        tokio::spawn(async move {
            let fleet = state.read().await.get_user_state::<tokio::sync::mpsc::Sender<FleetEvent>>().cloned();
            for item in ours {
                if let Some(tx) = &fleet
                    && let Err(e) = tx.send(item).await
                {
                    LogCtx::default().error("slack", &format!("fleet queue closed: {e}"));
                }
            }
        });
        return HttpStatusCode::OK;
    }
    LogCtx::default().error("slack", &format!("listener dropped an event: {err}"));
    HttpStatusCode::BAD_REQUEST
}

/// What a raw Socket Mode frame says about the bot's Home: that it was opened, or the presses on it.
/// Empty for every other frame.
fn home_events_of(frame: &str) -> Vec<FleetEvent> {
    let Ok(frame) = serde_json::from_str::<serde_json::Value>(frame) else { return Vec::new() };
    let body = &frame["payload"];
    if body["event"]["type"] == "app_home_opened" {
        return vec![FleetEvent::Event { name: "app_home_opened".into(), event: body["event"].clone() }];
    }
    if body["type"] == "block_actions" && body["view"]["type"] == "home" {
        return body["actions"].as_array().into_iter().flatten().map(|a| FleetEvent::Action { action: a.clone(), body: body.clone() }).collect();
    }
    Vec::new()
}

/// The bot token, kept in the listener's state so a post the library could not read can be read again.
struct ReadBackToken(SlackApiToken);

/// A person's post whose content the library **lost**. Its content is a flattened `Option`, so one part of
/// the post it has no model for (a `rich_text_header`, which Slack makes when a `##` heading is quoted)
/// does not fail the event: it turns the whole content — text included — into `None`, and the post would
/// be dropped as unanswerable. Deletes, edits and system messages are not this.
fn lost_content(ev: &SlackMessageEvent) -> bool {
    ev.content.is_none()
        && ev.deleted_ts.is_none()
        && ev.origin.channel.is_some()
        && ev.sender.user.is_some()
        && ev.sender.bot_id.is_none()
        && ev
            .subtype
            .as_ref()
            .is_none_or(|s| matches!(s, SlackMessageEventType::ThreadBroadcast))
}

/// The content of one post read as plain JSON: its text and its files. **The blocks are left out** — they
/// are what the library could not read. Their words are kept: when Slack stored only its placeholder as
/// `text`, the text is read from them ([`rich_text::post_text`]).
fn content_from_raw(m: &serde_json::Value) -> Option<SlackMessageContent> {
    let text = rich_text::post_text(str_of(m, "text"), &m["blocks"]).or_else(|| str_of(m, "text").map(str::to_string));
    // A file the library cannot read is skipped, not the post
    let files: Vec<SlackFile> = m["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| serde_json::from_value(f.clone()).ok())
        .collect();
    if text.is_none() && files.is_empty() {
        return None;
    }
    let mut content = SlackMessageContent::new();
    content.text = text;
    content.files = (!files.is_empty()).then_some(files);
    Some(content)
}

/// Give a post whose content was lost ([`lost_content`]) its text back, read once more from Slack as
/// plain JSON. When that fails, say so as an error naming the post — a person's post is about to be
/// dropped, and this is the line that tells.
/// One post's text and files, read from Slack as plain JSON ([`content_from_raw`]).
async fn fetch_content(
    client: &SlackHyperClient,
    token: &SlackApiToken,
    channel: &str,
    ts: &str,
) -> Result<SlackMessageContent, String> {
    let params = [
        ("channel", Some(channel)),
        ("ts", Some(ts)),
        ("limit", Some("1")),
        ("inclusive", Some("true")),
    ];
    let page: serde_json::Value = client
        .open_session(token)
        .http_session_api
        .http_get("conversations.replies", &params, None)
        .await
        .map_err(|e| e.to_string())?;
    messages_of(&page)
        .find(|m| str_of(m, "ts") == Some(ts))
        .and_then(content_from_raw)
        .ok_or_else(|| "the post is not in the reply".to_string())
}

async fn read_back_lost_content(
    event: &mut SlackPushEventCallback,
    client: &SlackHyperClient,
    state: &SlackClientEventsUserState,
) {
    let SlackEventCallbackBody::Message(ev) = &mut event.event else {
        return;
    };
    if !lost_content(ev) {
        return;
    }
    let channel = ev.origin.channel.as_ref().map(|c| c.to_string()).unwrap_or_default();
    let ts = ev.origin.ts.to_string();
    let user = ev.sender.user.as_ref().map(|u| u.to_string()).unwrap_or_default();
    let token = state.read().await.get_user_state::<ReadBackToken>().map(|t| t.0.clone());
    // A brief failure on Slack's side should not make the person write it again: a few tries, a few seconds apart
    let mut read = Err("no bot token in listener state".to_string());
    if let Some(token) = token {
        for attempt in 0..READ_BACK_TRIES {
            if attempt > 0 {
                tokio::time::sleep(READ_BACK_GAP).await;
            }
            read = fetch_content(client, &token, &channel, &ts).await;
            if read.is_ok() {
                break;
            }
        }
    }
    match read {
        Ok(content) => {
            LogCtx::default().info(
                "slack",
                &format!("read {channel}:{ts} again as plain JSON — the library could not read its blocks"),
            );
            ev.content = Some(content);
        }
        Err(e) => {
            LogCtx::default().error(
                "slack",
                &format!(
                    "a post by {user} at {channel}:{ts} could not be read after {READ_BACK_TRIES} tries \
                     — the thread is told, the agent gets nothing: {e}"
                ),
            );
            ev.content = Some(unreadable_content());
        }
    }
}

/// Give a post whose `text` is only Slack's placeholder (or empty) the words of its blocks
/// ([`rich_text`]): the post itself, and for an edit the new and the previous version — both, so an
/// unfurl added to such a post still compares as unchanged. Logged, so the log tells a post read
/// this way from one whose text came as is.
fn words_from_blocks(event: &mut SlackEventCallbackBody) {
    let SlackEventCallbackBody::Message(ev) = event else {
        return;
    };
    let at = format!(
        "{}:{}",
        ev.origin.channel.as_ref().map(|c| c.to_string()).unwrap_or_default(),
        ev.origin.ts
    );
    let fill = |content: &mut Option<SlackMessageContent>, which: &str| {
        let Some(c) = content.as_mut() else { return };
        if !rich_text::text_is_missing(c.text.as_deref()) || c.blocks.is_none() {
            return;
        }
        let blocks = serde_json::to_value(&c.blocks).unwrap_or_default();
        match rich_text::post_text(c.text.as_deref(), &blocks) {
            Some(text) => {
                let read = if text == rich_text::NO_WORDS {
                    "its blocks hold no words — the agent is told it could not be read".to_string()
                } else {
                    format!("read {} chars from its blocks", text.chars().count())
                };
                LogCtx::default().info("slack", &format!("{which} {at}: text was {:?}; {read}", c.text.as_deref().unwrap_or("")));
                c.text = Some(text);
            }
            None => LogCtx::default().info(
                "slack",
                &format!("{which} {at}: text was {:?} and its blocks hold no words", c.text.as_deref().unwrap_or("")),
            ),
        }
    };
    fill(&mut ev.content, "post");
    if let Some(m) = ev.message.as_mut() {
        fill(&mut m.content, "edited post");
    }
    if let Some(p) = ev.previous_message.as_mut() {
        fill(&mut p.content, "previous version of");
    }
}

/// How often, and how far apart, a lost post is read back before its thread is told.
const READ_BACK_TRIES: u32 = 3;
const READ_BACK_GAP: std::time::Duration = std::time::Duration::from_secs(2);

/// The content a post that could not be read is handed on with: the marker the Bridge recognises.
fn unreadable_content() -> SlackMessageContent {
    let mut content = SlackMessageContent::new();
    content.text = Some(crate::chat::UNREADABLE_POST.to_string());
    content
}

async fn on_push_event(
    mut event: SlackPushEventCallback,
    client: Arc<SlackHyperClient>,
    state: SlackClientEventsUserState,
) -> UserCallbackResult<()> {
    // An event slack-morphism has no model for. Both paths below drop it, so **record that we did** —
    // otherwise "Slack did not send it" and "we could not read it" look the same in the log.
    if let SlackEventCallbackBody::Unknown(raw) = &event.event {
        LogCtx::default().info("slack", &format!("unhandled event: {}", unknown_event_line(raw)));
    }
    // Before either path below: both the gateway's routing and the local fold need the text
    read_back_lost_content(&mut event, &client, &state).await;
    // Before either path too: a post whose words are only in its blocks gets them as its text, so the
    // mention gate, the gateway's routing and the copy a machine is sent all read the same words
    words_from_blocks(&mut event.event);
    let guard = state.read().await;
    // A gateway (a Bridge with machines) does not fold before deciding who handles it
    if let Some(fleet) = guard.get_user_state::<tokio::sync::mpsc::Sender<FleetEvent>>() {
        if let Some(item) = fleet_event_of(&event.event)
            && let Err(e) = fleet.send(item).await
        {
            LogCtx::default().error("slack", &format!("fleet queue closed: {e}"));
        }
        return Ok(());
    }
    let Some(msg) = inbound_of(event.event) else {
        return Ok(());
    };
    let Some(tx) = guard.get_user_state::<tokio::sync::mpsc::Sender<InboundMsg>>() else {
        LogCtx::default().error("slack", "no inbound channel in listener state");
        return Ok(());
    };
    if let Err(e) = tx.send(msg).await {
        LogCtx::default().error("slack", &format!("inbound queue closed: {e}"));
    }
    Ok(())
}

/// One log line for an event we have no model for: its `type`, then the raw body cut to a readable length.
fn unknown_event_line(raw: &serde_json::Value) -> String {
    const MAX: usize = 800;
    let kind = raw.get("type").and_then(|t| t.as_str()).unwrap_or("?");
    let body = raw.to_string();
    let body = match body.char_indices().nth(MAX) {
        Some((cut, _)) => format!("{}…", &body[..cut]),
        None => body,
    };
    format!("{kind} {body}")
}

/// Slack message event → the Bridge's vocabulary. None for shapes we cannot reply to (no content and no attachment, no channel).
/// Slack push events into the Bridge's vocabulary. None for anything to drop.
fn message_of(ev: &SlackMessageEvent) -> Option<InboundMsg> {
    let content = ev.content.as_ref()?;
    // An image-only post arrives as `subtype:"file_share"` with no text. Even without text,
    // let it through if it has attachments
    let files: Vec<InboundFile> = content
        .files
        .iter()
        .flatten()
        .map(|f| InboundFile {
            id: f.id.to_string(),
            name: f.name.clone().unwrap_or_else(|| f.id.to_string()),
        })
        .collect();
    // Messages with a subtype are **system messages** ("X joined", "changed the topic").
    // Only `bot_message`, `thread_broadcast`, and those with attachments (file_share = an image-only
    // post) get through (the gate). Without this, even people joining and leaving the
    // channel would be delivered to the agent
    if let Some(sub) = &ev.subtype
        && !matches!(
            sub,
            SlackMessageEventType::BotMessage | SlackMessageEventType::ThreadBroadcast
        )
        && files.is_empty()
    {
        return None;
    }
    let text = content.text.clone();
    if text.is_none() && files.is_empty() {
        return None;
    }
    let text = text.unwrap_or_default();
    let channel = ev.origin.channel.as_ref()?.to_string();
    let kind = match ev.origin.channel_type.as_ref().map(|t| t.0.as_str()) {
        Some("im") => ChannelKind::Dm,
        _ => ChannelKind::Channel,
    };
    Some(InboundMsg {
        channel,
        channel_kind: kind,
        ts: ev.origin.ts.to_string(),
        thread_ts: ev.origin.thread_ts.as_ref().map(|t| t.to_string()),
        user: ev.sender.user.as_ref().map(|u| u.to_string()),
        // Check so we do not pick up our own replies and loop forever (proven in spike A)
        is_bot: ev.sender.bot_id.is_some() || ev.sender.user.is_none(),
        bot_id: ev.sender.bot_id.as_ref().map(|b| b.to_string()),
        text,
        files,
        file_paths: Vec::new(),
        file_errors: Vec::new(),
        reaction: None,
        deleted_ts: None,
        edited: None,
        session_title: None,
        from_agent: None,
    })
}

/// Turn a `message_deleted` into one inbound message. What the agent gets is
/// an instruction to cancel, quoting the deleted text inside it.
///
/// **Deletions of the bot's own posts are ignored** (the user merely deleted a progress message or a reply) — there is no
/// "request" to cancel, so passing it on would only confuse the agent.
fn deletion_of(ev: &SlackMessageEvent) -> Option<InboundMsg> {
    let deleted_ts = ev.deleted_ts.as_ref()?.to_string();
    let prev = ev.previous_message.as_ref();
    let sender = prev.map(|p| &p.sender);
    // What the bot wrote is not a "request". Only what people wrote gets through
    if sender.is_some_and(|s| s.bot_id.is_some() || s.user.is_none()) {
        return None;
    }
    let content = prev.and_then(|p| p.content.as_ref());
    let text = content.and_then(|c| c.text.as_deref()).unwrap_or_default();
    let had_files = content.is_some_and(|c| c.files.iter().flatten().next().is_some());
    // A delete event sometimes gives no root (`previous_message` without thread_ts).
    // For now use "the deleted ts itself" as the root; the Bridge maps it to the real root from the ledger
    let thread_ts = ev
        .origin
        .thread_ts
        .as_ref()
        .map(|t| t.to_string())
        .unwrap_or_else(|| deleted_ts.clone());
    Some(InboundMsg {
        channel: ev.origin.channel.as_ref()?.to_string(),
        channel_kind: match ev.origin.channel_type.as_ref().map(|t| t.0.as_str()) {
            Some("im") => ChannelKind::Dm,
            _ => ChannelKind::Channel,
        },
        ts: deleted_ts.clone(),
        thread_ts: Some(thread_ts),
        user: sender.and_then(|s| s.user.as_ref().map(|u| u.to_string())),
        bot_id: None,
        is_bot: false,
        text: deletion_notice(&deleted_ts, text, had_files),
        files: Vec::new(),
        file_paths: Vec::new(),
        file_errors: Vec::new(),
        reaction: None,
        deleted_ts: Some(deleted_ts),
        edited: None,
        session_title: None,
        from_agent: None,
    })
}

/// Turn a `message_changed` into one inbound message. `text` is **the new body
/// itself**; the instruction to the agent is built by the Bridge (the wording depends on "whether it is being processed now",
/// and only the Bridge, which holds the ledger, knows that).
///
/// Slack fires `message_changed` for things other than edits too — when a link preview is attached,
/// when the bot edits its own progress message. **Anything whose text did not change** and **bot posts** are dropped
fn edit_of(ev: &SlackMessageEvent) -> Option<InboundMsg> {
    let m = ev.message.as_ref()?;
    if m.sender.bot_id.is_some() || m.sender.user.is_none() {
        return None; // the bot's own edit (redrawing the progress message is this)
    }
    let new_text = m.content.as_ref()?.text.clone().unwrap_or_default();
    let old_text = ev
        .previous_message
        .as_ref()
        .and_then(|p| p.content.as_ref())
        .and_then(|c| c.text.clone())
        .unwrap_or_default();
    if new_text == old_text {
        return None; // meta change such as an unfurl — not an edit
    }
    let edited_ts = m.ts.to_string();
    let files: Vec<InboundFile> = m
        .content
        .iter()
        .flat_map(|c| c.files.iter().flatten())
        .map(|f| InboundFile {
            id: f.id.to_string(),
            name: f.name.clone().unwrap_or_else(|| f.id.to_string()),
        })
        .collect();
    Some(InboundMsg {
        channel: ev.origin.channel.as_ref()?.to_string(),
        channel_kind: match ev.origin.channel_type.as_ref().map(|t| t.0.as_str()) {
            Some("im") => ChannelKind::Dm,
            _ => ChannelKind::Channel,
        },
        ts: edited_ts.clone(),
        // Edit events sometimes give no root either (same as delete; the Bridge maps it from the ledger)
        thread_ts: ev.origin.thread_ts.as_ref().map(|t| t.to_string()),
        user: m.sender.user.as_ref().map(|u| u.to_string()),
        bot_id: None,
        is_bot: false,
        text: new_text,
        files,
        file_paths: Vec::new(),
        file_errors: Vec::new(),
        reaction: None,
        deleted_ts: None,
        edited: Some(Edited {
            // An id that changes with each revision. If missing, use the text length instead (the marker for redelivery)
            revision: m
                .edited
                .as_ref()
                .map(|e| e.ts.to_string())
                .unwrap_or_else(|| {
                    m.content
                        .as_ref()
                        .map_or(0, |c| c.text.as_ref().map_or(0, |t| t.len()))
                        .to_string()
                }),
            ts: edited_ts,
            previous_text: old_text,
        }),
        session_title: None,
        from_agent: None,
    })
}

/// Turn a reaction into one inbound message. **Only reactions on messages the bot
/// wrote** are handled (same check as `authored`)
/// Emoji on exchanges between people are not passed to the agent.
///
/// The thread root is the reacted-to message's `thread_ts`, or the message itself if absent. `ts` is
/// A person renamed the thread's session in Slack. **Nothing reaches the agent** — the Bridge
/// only notes whose name the thread carries now, and stops renaming it.
fn session_renamed_of(ev: &SlackAgentSessionTitleChangedEvent) -> Option<InboundMsg> {
    let thread_ts = ev.thread_ts.as_ref()?.to_string();
    Some(InboundMsg {
        channel: ev.channel.to_string(),
        channel_kind: ChannelKind::Channel,
        ts: thread_ts.clone(),
        thread_ts: Some(thread_ts),
        user: None,
        is_bot: false,
        bot_id: None,
        text: String::new(),
        files: Vec::new(),
        file_paths: Vec::new(),
        file_errors: Vec::new(),
        reaction: None,
        deleted_ts: None,
        edited: None,
        session_title: Some(ev.title.clone()),
        from_agent: None,
    })
}

/// Slack's own stop button on an agent session. **It is a `stop`, just not typed** — the Bridge
/// already knows what to do with that word, so this hands it the same message instead of growing a
/// second stop path. One debug line keeps the origin traceable.
fn session_stopped_of(ev: &SlackAgentSessionStoppedEvent) -> Option<InboundMsg> {
    let thread_ts = ev.thread_ts.as_ref()?.to_string();
    let channel = ev.channel.to_string();
    let ts = ev
        .event_ts
        .as_ref()
        .map(|t| t.to_string())
        .unwrap_or_else(|| thread_ts.clone());
    LogCtx {
        session_id: None,
        thread_key: Some(ThreadKey::new(&channel, &thread_ts)),
    }
    .debug("slack", "agent_session_stopped: Slack's stop button → stop");
    Some(InboundMsg {
        channel,
        // Sessions live in channels and DMs alike; the Bridge only needs the thread
        channel_kind: ChannelKind::Channel,
        ts,
        thread_ts: Some(thread_ts),
        user: ev.user.as_ref().map(|u| u.to_string()),
        is_bot: false,
        bot_id: None,
        text: "stop".to_string(),
        files: Vec::new(),
        file_paths: Vec::new(),
        file_errors: Vec::new(),
        reaction: None,
        deleted_ts: None,
        edited: None,
        session_title: None,
        from_agent: None,
    })
}

/// **the reacted-to message's ts** — that is where 👀 goes and what the dedup key is.
fn reaction_of(
    item: &SlackReactionsItem,
    reactor: &str,
    emoji: String,
    added: bool,
) -> Option<InboundMsg> {
    let SlackReactionsItem::Message(m) = item else {
        return None; // reactions on files are not handled
    };
    // **The author is unknown here.** A reaction's `item` has only the type, channel and ts,
    // and the sender field is always empty. Trying to decide "is this our post" here reads the empty field
    // as "our post" and becomes a check that **lets everything through** (measured 2026-08-02). The decision is on the Bridge side —
    // after looking up the original post once (`Api::message_at`).
    let channel = m.origin.channel.as_ref()?.to_string();
    let item_ts = m.origin.ts.to_string();
    let reaction = Reaction {
        emoji,
        item_ts: item_ts.clone(),
        added,
    };
    Some(InboundMsg {
        channel,
        channel_kind: match m.origin.channel_type.as_ref().map(|t| t.0.as_str()) {
            Some("im") => ChannelKind::Dm,
            _ => ChannelKind::Channel,
        },
        ts: item_ts,
        thread_ts: m.origin.thread_ts.as_ref().map(|t| t.to_string()),
        user: Some(reactor.to_string()),
        // The one who **added** the reaction is a person. That the reacted-to message is the bot's was checked above
        is_bot: false,
        bot_id: None,
        text: reaction
            .synthetic_text(reactor, m.content.text.as_deref().unwrap_or("(no text)")),
        files: Vec::new(),
        file_paths: Vec::new(),
        file_errors: Vec::new(),
        reaction: Some(reaction),
        deleted_ts: None,
        edited: None,
        session_title: None,
        from_agent: None,
    })
}

/// Fold one Slack event into the shape the Bridge handles. **Direct and relayed events both go through here** —
/// a second copy would one day make the gate's decisions differ by path.
fn inbound_of(event: SlackEventCallbackBody) -> Option<InboundMsg> {
    let msg = match event {
        SlackEventCallbackBody::AgentSessionStopped(ev) => match session_stopped_of(&ev) {
            Some(msg) => msg,
            None => return None,
        },
        SlackEventCallbackBody::AgentSessionTitleChanged(ev) => match session_renamed_of(&ev) {
            Some(msg) => msg,
            None => return None,
        },
        // A delete is a "cancel". It has no text, so from_event cannot pick it up; separate path
        SlackEventCallbackBody::Message(ev) if ev.deleted_ts.is_some() => {
            match deletion_of(&ev) {
                Some(msg) => msg,
                // Dropping silently makes "never arrived" and "dropped" indistinguishable. Deletes
                // travel a long path (Slack → ledger mapping → cancel delivery), so leave one line
                None => {
                    LogCtx::default().debug(
                        "slack",
                        &format!(
                            "message_deleted ignored ts={:?} sender={:?}",
                            ev.deleted_ts,
                            ev.previous_message
                                .as_ref()
                                .map(|p| (p.sender.user.clone(), p.sender.bot_id.clone()))
                        ),
                    );
                    return None;
                }
            }
        }
        // A rewrite. The new text is in `message`, not in the original event's
        // `content` (from_event cannot pick it up)
        SlackEventCallbackBody::Message(ev)
            if ev.subtype.as_ref() == Some(&SlackMessageEventType::MessageChanged) =>
        {
            match edit_of(&ev) {
                Some(msg) => msg,
                None => {
                    // Leave one line for the same reason as delete. But **the bot's own edits are not logged** —
                    // redrawing the progress message fires this every second, and logging it would bury the log
                    if !ev
                        .message
                        .as_ref()
                        .is_some_and(|m| m.sender.bot_id.is_some())
                    {
                        LogCtx::default().debug(
                            "slack",
                            &format!(
                                "message_changed ignored ts={:?} sender={:?}",
                                ev.message.as_ref().map(|m| m.ts.to_string()),
                                ev.message.as_ref().and_then(|m| m.sender.user.clone())
                            ),
                        );
                    }
                    return None;
                }
            }
        }
        SlackEventCallbackBody::Message(ev) => match message_of(&ev) {
            Some(msg) => msg,
            None => {
                LogCtx::default().debug(
                    "slack",
                    &format!(
                        "dropped unanswerable message subtype={:?} at {}:{} by {:?}",
                        ev.subtype,
                        ev.origin.channel.as_ref().map(|c| c.to_string()).unwrap_or_default(),
                        ev.origin.ts,
                        ev.sender.user.as_ref().map(|u| u.to_string())
                    ),
                );
                return None;
            }
        },
        // Reactions are taken too. Judging the stop emoji and composing text for the agent
        // happens on the Bridge side (it knows the progress message ts and the bot id)
        SlackEventCallbackBody::ReactionAdded(ev) => {
            match reaction_of(&ev.item, &ev.user.to_string(), ev.reaction.0, true) {
                Some(msg) => msg,
                None => return None,
            }
        }
        SlackEventCallbackBody::ReactionRemoved(ev) => {
            match reaction_of(&ev.item, &ev.user.to_string(), ev.reaction.0, false) {
                Some(msg) => msg,
                None => return None,
            }
        }
        _ => return None, // other events, including AppMention, are not used
    };
    Some(msg)
}

/// Turn raw JSON forwarded by the Relay into the **same** [`InboundMsg`] as a direct connection.
///
/// The Relay side serializes slack-morphism types with `to_value`, so this just converts back with
/// the same serde implementation. If that fails, leave one line and drop it — dropping silently makes "the Relay did not send it" and
/// "we could not read it" indistinguishable.
pub fn inbound_from_relay(name: &str, event: &serde_json::Value) -> Option<InboundMsg> {
    let body = match name {
        "message" => serde_json::from_value(event.clone()).map(SlackEventCallbackBody::Message),
        "reaction_added" => {
            serde_json::from_value(event.clone()).map(SlackEventCallbackBody::ReactionAdded)
        }
        "reaction_removed" => {
            serde_json::from_value(event.clone()).map(SlackEventCallbackBody::ReactionRemoved)
        }
        "member_joined_channel" => {
            serde_json::from_value(event.clone()).map(SlackEventCallbackBody::MemberJoinedChannel)
        }
        "agent_session_stopped" => {
            serde_json::from_value(event.clone()).map(SlackEventCallbackBody::AgentSessionStopped)
        }
        "agent_session_title_changed" => serde_json::from_value(event.clone())
            .map(SlackEventCallbackBody::AgentSessionTitleChanged),
        other => {
            LogCtx::default().debug(
                "slack",
                &format!("relay sent a \"{other}\" we do not handle"),
            );
            return None;
        }
    };
    match body {
        Ok(body) => inbound_of(body),
        Err(e) => {
            LogCtx::default().error(
                "slack",
                &format!("could not read a \"{name}\" the relay forwarded: {e}"),
            );
            None
        }
    }
}

/// The text of a tool's permission prompt: what the call is for (the agent's own words), and what
/// it acts on — the command, or the file, folder or URL — said for what it does to it. A person
/// judges by the place; the raw input used to be all there was, as JSON.
pub(crate) fn perm_prompt_body(tool: &str, input: &serde_json::Value) -> String {
    let field = |k: &str| input.get(k).and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty());
    let cut = |s: &str| {
        let one: String = s.chars().take(600).collect();
        if one.chars().count() < s.chars().count() { format!("{one}\u{2026}") } else { one }
    };
    let code = |s: &str| format!("`{}` ", cut(s).replace('`', "'"));
    let mut lines = vec![crate::t!(
        ":lock: **Permission requested** \u{2014} `{tool}`",
        ":lock: **許可の確認** \u{2014} `{tool}`"
    )];
    if let Some(d) = field("description") {
        let d = d.split_whitespace().collect::<Vec<_>>().join(" ");
        lines.push(crate::t!("\u{2022} What it is for: {d}", "\u{2022} 何のための作業か: {d}"));
    }
    let target = if let Some(c) = field("command") {
        // A command keeps its lines: a fence, which Slack folds when it is long
        let c = cut(c);
        Some(crate::t!("\u{2022} Runs:\n```{c}```", "\u{2022} 実行するコマンド:\n```{c}```"))
    } else if let Some(p) = field("file_path").or_else(|| field("notebook_path")) {
        let p = code(p);
        Some(match tool {
            "Read" => crate::t!("\u{2022} Reads the file: {p}", "\u{2022} 読むファイル: {p}"),
            _ => crate::t!("\u{2022} Writes to the file: {p}", "\u{2022} 書き込むファイル: {p}"),
        })
    } else if let Some(p) = field("path") {
        let p = code(p);
        Some(crate::t!("\u{2022} Looks in: {p}", "\u{2022} 探す場所: {p}"))
    } else if let Some(u) = field("url") {
        let u = code(u);
        Some(crate::t!("\u{2022} Opens: {u}", "\u{2022} 開く URL: {u}"))
    } else {
        None
    };
    if let Some(pat) = field("pattern") {
        let pat = code(pat);
        lines.push(crate::t!("\u{2022} Looks for: {pat}", "\u{2022} 探す物: {pat}"));
    }
    match target {
        Some(t) => lines.push(t),
        // A tool this does not know: its input as it came
        None if field("pattern").is_none() => {
            let raw = cut(&serde_json::to_string(input).unwrap_or_default());
            lines.push(format!("```{raw}```"));
        }
        None => {}
    }
    lines.join("\n")
}

/// The question and its rows, as the thread sees them. `chosen` marks the row that was taken.
///
/// **The rows stay after the answer.** Replacing the whole post with "\u{2705} <label>" left the
/// thread unable to say later what the question had been, or what else had been on offer.
/// Esc on this modal ends Claude Code rather than backing out of the modal.
fn esc_exits(d: &crate::agent::Dialog) -> bool {
    // The sign-in question's Esc is its "Not now" again (`esc to continue without …`): one button for it
    d.footer.to_ascii_lowercase().contains("esc to exit") || d.sign_in_ask().is_some()
}

/// What the account screens are asking, said in plain words: a lead, and a line under each row
/// saying what choosing it does.
struct AccountNote {
    lead: String,
    rows: Vec<String>,
}

/// The two screens Claude Code shows when a conversation started on one account is resumed on
/// another, said in plain words. Their own lines name neither what is being decided nor what
/// copying does to the conversation, and the thread reading them is not looking at a terminal.
/// `None` for any other screen.
fn account_screen_note(d: &crate::agent::Dialog) -> Option<AccountNote> {
    let row = |o: &str, pairs: &[(&str, String)]| {
        pairs
            .iter()
            .find(|(start, _)| o.starts_with(start))
            .map_or(String::new(), |(_, note)| note.clone())
    };
    if d.title.starts_with("This session belongs to another account") {
        let account = d
            .context
            .iter()
            .find_map(|c| c.strip_prefix("Logged in as"))
            .map(|a| a.trim().to_string())
            .filter(|a| !a.is_empty());
        let lead = match &account {
            Some(account) => crate::t!(
                ":warning: This thread's conversation was started on another account, and Claude Code is signed in as {account} now. It stopped before reading the messages here. Choose how to go on:",
                ":warning: このスレッドの会話は別のアカウントで始めた物で、今の Claude Code は {account} でサインインしています。そのため、ここのメッセージを読む前に止まっています。どうするかを選んでください:"
            ),
            None => crate::t!(
                ":warning: This thread's conversation was started on another account than the one Claude Code is signed in to now. It stopped before reading the messages here. Choose how to go on:",
                ":warning: このスレッドの会話は、今 Claude Code がサインインしているのとは別のアカウントで始めた物です。そのため、ここのメッセージを読む前に止まっています。どうするかを選んでください:"
            ),
        };
        let pairs = [
            ("Exit", crate::t!("Close Claude Code without continuing the conversation.", "会話を続けずに、Claude Code を閉じます。")),
            (
                "Change login",
                crate::t!("Sign in again as the account that started the conversation.", "会話を始めたアカウントでサインインし直します。"),
            ),
            (
                "Copy to",
                crate::t!(
                    "Copy the conversation to the account signed in now, and continue. One more confirmation follows.",
                    "会話を今のアカウントに写して続けます。この後に、もう一度確認が出ます。"
                ),
            ),
        ];
        let rows = d.options.iter().map(|o| row(o, &pairs)).collect();
        return Some(AccountNote { lead, rows });
    }
    let account = d.title.strip_prefix("Copy this session to ")?.trim_end_matches('?').trim();
    let lead = crate::t!(
        ":warning: The last check before copying this thread's conversation to {account}. Copying hands its history, including the files Claude read, to that account, and that organization's admins may be able to read it.",
        ":warning: このスレッドの会話を {account} に写す前の、最後の確認です。写すと、これまでの会話(Claude が読んだファイルを含む)がそのアカウントに渡り、その組織の管理者が読めることがあります。"
    );
    let pairs = [
        ("Continue", crate::t!("Copy it and continue. The waiting messages are then read.", "写して続けます。待っているメッセージが読まれます。")),
        ("Go Back", crate::t!("Back to the previous choice, without copying.", "写さずに、前の選択に戻ります。")),
    ];
    let rows = d.options.iter().map(|o| row(o, &pairs)).collect();
    Some(AccountNote { lead, rows })
}

fn dialog_body(d: &crate::agent::Dialog, open: bool) -> String {
    if let Some((name, url)) = d.sign_in() {
        return sign_in_body(name, url, open);
    }
    if let Some(name) = d.sign_in_ask() {
        return sign_in_ask_body(name, open);
    }
    if let Some(form) = d.form() {
        return confirm::screen_form_body(&form, open);
    }
    let account_note = account_screen_note(d);
    let rows: Vec<String> = d
        .options
        .iter()
        .enumerate()
        .map(|(i, o)| {
            let head = format!("**{}.** {o}", i + 1);
            let note = account_note.as_ref().and_then(|n| n.rows.get(i)).filter(|x| !x.is_empty());
            // The screen's own word for a row (or the caller's) wins over the account note
            match d.details.get(i).filter(|x| !x.is_empty()).or(note).filter(|x| !x.is_empty()) {
                // NBSP, because Slack eats an ordinary indent
                Some(detail) => format!("{head}\n{}{detail}", "\u{a0}".repeat(6)),
                None => head,
            }
        })
        .collect();
    let lead = match (open, d.asked) {
        // Settled: the post says so in its first line, so it needs no invitation
        (false, _) => String::new(),
        // The account screens say what is being decided in their own words, below
        (true, false) if account_note.is_some() => account_note.as_ref().map(|n| n.lead.clone()).unwrap_or_default(),
        // A question spends no line on an invitation -- the marker rides on the title below
        (true, true) => String::new(),
        (true, false) => crate::t!(
            ":keyboard: A confirmation on the screen is holding Claude \u{2014} answer it here and the queued messages go through.",
            ":keyboard: Claude が画面の確認待ちで止まっています。ここで答えると、溜まっているメッセージがそのまま渡ります。"
        ),
    };
    let mut body = String::new();
    if !lead.is_empty() {
        body.push_str(&lead);
        body.push('\n');
    }
    // **Not a code block.** Slack folds a long one behind "Show more", which hid half the rows
    // of the very question it was being asked (user, 2026-09-25). A question has to be readable
    // where it is posted.
    let marker = if d.asked && open { ":speech_balloon: " } else { "" };
    body.push_str(&format!("{marker}**{}**\n", d.title));
    // **Which call, and what for.** A title such as "Reads outside the working directories are
    // blocked" names no folder; the screen shows the command or path above it (2026-12-06: the
    // Owner could not judge one without it). Settled posts keep it too: they are the record
    // The account screens' lines are said in the note; listed again under "what it wants to
    // do" they read as a command it was about to run
    if !d.context.is_empty() && account_note.is_none() {
        let list: String = d.context.iter().map(|c| format!("\u{25e6} `{}` \n", c.replace('`', "'"))).collect();
        body.push_str(&crate::t!(
            "What it wants to do (as Claude Code's screen shows it):\n{list}",
            "しようとしていること(Claude Code の画面のまま):\n{list}"
        ));
    }
    body.push_str(&rows.join("\n"));
    // The hint is the screen's own; a question taken from the hook has none to show
    // Not on the account screens: their keys (`Esc to exit`) mean nothing to someone pressing buttons
    if !d.footer.is_empty() && open && account_note.is_none() {
        body.push_str(&format!("\n_{}_", d.footer));
    }
    body
}

/// The sign-in wait in words: what Claude is waiting for, the link, and what each button does.
/// **Not the screen's own lines** -- "Use the URL below to sign in (c to copy)" names a key
/// nobody in the thread can press. Settled, only what it was for stays.
fn sign_in_body(name: &str, url: &str, open: bool) -> String {
    if !open {
        return crate::t!("**Sign-in to {name}**", "**{name} へのサインイン**");
    }
    crate::t!(
        ":key: Claude is stopped, waiting for you to sign in to **{name}**.\n\
         1. Open this link in your browser and sign in: {url}\n\
         2. Then press \"I've signed in\". Claude goes on, and the messages waiting for it go through.\n\
         Not signing in? Press \"Don't sign in\": Claude goes on without it.",
        ":key: Claude が **{name}** へのサインインを待って止まっています。\n\
         1. このリンクをブラウザーで開いて、サインインしてください: {url}\n\
         2. 済んだら「サインインした」を押してください。Claude が続きを始め、待っているメッセージも渡ります。\n\
         サインインしない時は「サインインしない」を押してください。Claude はサインインせずに続けます。"
    )
}

/// The question Claude Code asks before a connector's sign-in, in words, with what each button does.
fn sign_in_ask_body(name: &str, open: bool) -> String {
    if !open {
        return crate::t!("**Sign in to {name}?**", "**{name} にサインインするか**");
    }
    crate::t!(
        ":key: Claude asks whether to sign in to **{name}**, and waits.\n\
         \u{2022} \"Sign in\": the sign-in link is posted here next.\n\
         \u{2022} \"Not now\": Claude goes on without {name}.",
        ":key: Claude が **{name}** にサインインするかを聞いて、止まっています。\n\
         \u{2022} 「サインインする」: 次に、サインインのリンクをここに出します。\n\
         \u{2022} 「今はしない」: Claude は {name} を使わずに続けます。"
    )
}

/// The question form: for each question its title, then radio buttons (one choice) or
/// checkboxes (several), and for a one-choice question a box for their own words; one Submit
/// and one Cancel at the foot.
///
/// **Only Submit and Cancel carry the `perm:` tag.** Ticking a box or picking a radio also
/// sends Slack an action; those ids are left untagged so the click reader passes them by, and
/// Submit reads them all at once from the state Slack sends with it.
///
/// The form is written as Block Kit JSON and read into the crate's types — the shape is Slack's
/// own documentation verbatim, and it was posted against the live API before being relied on.
pub fn question_blocks(
    req_id: &str,
    questions: &[crate::agent::Question],
) -> Result<Vec<SlackBlock>, String> {
    use serde_json::json;
    let plain = |t: &str| json!({"type": "plain_text", "text": button_label(t)});
    let many = questions.len() > 1;
    // One heading for the whole form, then each question under its own number. A marker on
    // the first question alone read as if only that one were being asked
    let mut blocks = vec![json!({"type": "markdown", "text": crate::t!(
        ":speech_balloon: **The agent is asking**",
        ":speech_balloon: **エージェントからの質問**"
    )})];
    for (i, q) in questions.iter().enumerate() {
        if i > 0 {
            // Without a rule the next question sat hard against the previous one's text box
            blocks.push(json!({"type": "divider"}));
        }
        let number = if many { format!("{}. ", i + 1) } else { String::new() };
        blocks.push(json!({"type": "markdown", "text": format!("**{number}{}**", q.title)}));
        let options: Vec<serde_json::Value> = q
            .options
            .iter()
            .enumerate()
            .map(|(k, label)| {
                let mut o = json!({"text": plain(label), "value": k.to_string()});
                if let Some(d) = q.details.get(k).filter(|d| !d.is_empty()) {
                    o["description"] = plain(d);
                }
                o
            })
            .collect();
        let kind = if q.multi { "checkboxes" } else { "radio_buttons" };
        blocks.push(json!({
            "type": "actions",
            "block_id": format!("q{i}"),
            "elements": [{"type": kind, "action_id": format!("qa{i}"), "options": options}],
        }));
        if !q.multi {
            // Quiet: a short label and the explanation as a placeholder inside the box. A bold
            // "Or in your own words (optional)" over every question outweighed the question
            blocks.push(json!({
                "type": "input",
                "block_id": format!("t{i}"),
                "optional": true,
                "label": plain("\u{270f}\u{fe0f}"),
                "element": {
                    "type": "plain_text_input",
                    "action_id": format!("ta{i}"),
                    "placeholder": plain(&crate::t!(
                        "Or write your own answer",
                        "選択肢に無いときは、ここに書く"
                    )),
                },
            }));
        }
    }
    blocks.push(json!({
        "type": "actions",
        "elements": [
            {"type": "button", "style": "primary", "action_id": format!("perm:dlg-submit:{req_id}"),
             "text": plain(&crate::t!("Submit", "送信"))},
            {"type": "button", "style": "danger", "action_id": format!("perm:dlg-cancel:{req_id}"),
             "text": plain(&crate::t!("Cancel (Esc)", "取り消す (Esc)"))},
        ],
    }));
    serde_json::from_value(serde_json::Value::Array(blocks)).map_err(|e| e.to_string())
}

/// The question form once answered: every question with what was given under it, and who.
/// With no answers (the typing failed) it is the questions alone, so the thread still shows
/// what was asked.
pub fn answered_questions(
    questions: &[crate::agent::Question],
    answers: &[crate::agent::Answer],
    by: &str,
) -> String {
    use crate::agent::Answer;
    let many = questions.len() > 1;
    let mut out = Vec::new();
    for (i, q) in questions.iter().enumerate() {
        let number = if many { format!("{}. ", i + 1) } else { String::new() };
        out.push(format!("**{number}{}**", q.title));
        let label = |k: &usize| q.options.get(*k).cloned().unwrap_or_default();
        match answers.get(i) {
            Some(Answer::Pick(k)) => out.push(format!("\u{2192} {}", label(k))),
            Some(Answer::Picks(ks)) => out.push(format!(
                "\u{2192} {}",
                ks.iter().map(label).collect::<Vec<_>>().join(" / ")
            )),
            Some(Answer::Text(t)) => out.push(format!("\u{2192} \u{201c}{t}\u{201d}")),
            None => {}
        }
    }
    if !answers.is_empty() {
        out.push(format!("\u{2705} {} \u{2014} <@{by}>", crate::t!("Answered", "回答済み")));
    }
    out.join("\n")
}

/// What the prompt becomes once someone has pressed a button: the same question and rows, the
/// one that was taken marked, and who took it. `chosen` is None when it was cancelled.
/// Who answered, as a thread shows it: a Slack user as a mention, anything else (the Lead's
/// label) as written.
pub fn who(by: &str) -> String {
    let is_user = by.len() > 2 && by.starts_with(['U', 'W']) && by.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if is_user { format!("<@{by}>") } else { by.to_string() }
}

pub fn answered_dialog(d: &crate::agent::Dialog, chosen: Option<usize>, by: &str) -> String {
    let ask = d.sign_in_ask().is_some();
    let what = match (chosen.and_then(|i| d.options.get(i)), d.sign_in().is_some()) {
        (Some(_), true) => format!("\u{2705} {}", crate::t!("Signed in", "サインインした")),
        (None, true) => format!("\u{1f6ab} {}", crate::t!("Not signed in", "サインインしない")),
        (Some(_), false) if ask && chosen == Some(0) => format!("\u{2705} {}", crate::t!("Sign in", "サインインする")),
        (_, false) if ask => format!("\u{1f6ab} {}", crate::t!("Not now", "今はしない")),
        (Some(label), false) if d.form().is_some() => {
            let refused = crate::agent::confirmation::Choice { value: serde_json::Value::Null, title: label.to_string() }.denies();
            format!("{} {}", if refused { "\u{1f6ab}" } else { "\u{2705}" }, row_button_label(d, chosen.unwrap_or(0), ""))
        }
        (Some(label), false) => format!("\u{2705} {label}"),
        (None, false) => format!("\u{1f6ab} {}", crate::t!("Cancelled", "取り消し")),
    };
    // **Under the question, not over it.** The answer read as a headline with the question
    // buried beneath it; what was asked comes first and the verdict closes it
    format!("{}\n{what} \u{2014} {}", dialog_body(d, false), who(by))
}

/// What the prompt becomes when the answer could not be given: why, and the question again, so
/// the thread still shows what was being asked.
pub fn unanswered_dialog(d: &crate::agent::Dialog, why: &str) -> String {
    format!("{}\n\u{26a0}\u{fe0f} {why}", dialog_body(d, false))
}

/// Buttons in one actions block, leaving room for Cancel under Slack's 25.
const DIALOG_BUTTON_CAP: usize = 20;

/// How many buttons Slack shows in one actions block before folding the rest away.
const BUTTONS_PER_BLOCK: usize = 5;

/// The label of row `i`'s button. **The sign-in screens' rows in the thread's language**: the
/// wait's one row is a key said in words, the question's two are said as what they do.
fn row_button_label(dialog: &crate::agent::Dialog, i: usize, row: &str) -> String {
    if dialog.sign_in().is_some() {
        crate::t!("I've signed in", "サインインした")
    } else if dialog.sign_in_ask().is_some() {
        if i == 0 { crate::t!("Sign in", "サインインする") } else { crate::t!("Not now", "今はしない") }
    } else if let Some(c) = dialog.form().as_ref().and_then(|f| f.sole_choice()).and_then(|c| c.get(i)) {
        button_label(&c.label())
    } else {
        button_label(row)
    }
}

/// A row as a button label. Slack takes 75 characters and rejects an empty one.
fn button_label(option: &str) -> String {
    if option.chars().count() <= 75 {
        return option.to_string();
    }
    option.chars().take(74).collect::<String>() + "\u{2026}"
}

/// Turn a button press forwarded by the Relay into a [`PermClick`]. No decision here — only the fact it was pressed.
pub fn perm_click_from_relay(
    action: &serde_json::Value,
    body: &serde_json::Value,
) -> Option<PermClick> {
    let id = action.get("action_id")?.as_str()?;
    // `perm:<action>:<reqId>` — reqId itself contains no `:`, so splitting into 3 is enough
    let mut parts = id.splitn(3, ':');
    if parts.next() != Some("perm") {
        return None;
    }
    let (action_name, req_id) = (parts.next()?, parts.next()?);
    // Only the gateway hands these over, never a button
    if action_name.starts_with("gw-") {
        return None;
    }
    Some(PermClick {
        req_id: req_id.to_string(),
        action: action_name.to_string(),
        by: body
            .get("user")
            .and_then(|u| u.get("id"))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        state: body.get("state").cloned().unwrap_or(serde_json::Value::Null),
        value: action
            .get("value")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        message_ts: body
            .get("container")
            .and_then(|c| c.get("message_ts"))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
    })
}

/// How long before we treat it as silent. The Bun version defaulted to 5s,
/// but **the Rust version uses 3s** (user decision 2026-07-31 — thinking took too long to come back after a tool ran).
pub const SILENCE_MS: u64 = 3_000;

// ── In-progress status (shimmer) — where the Bridge shows "thinking" ────────────

// ─── Reply limits: attachments, the inbox, long bodies ──────────────────────────

/// Per-file limit (the same number as "max 50MB each" in the reply tool schema).
pub const MAX_ATTACHMENT_BYTES: u64 = 50 * 1024 * 1024;

/// How long attachments placed in the inbox are kept (7 days).
/// The sweep piggybacks on downloads — no dedicated timer in the Bridge.
pub const INBOX_TTL_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// Body limit per post. Replies over this are sent in pieces.
/// Slack rejects bodies that are too long, so without splitting **the whole reply is lost**.
///
/// **11,500, measured against Slack on 2026-09-22.** A `markdown` block takes 11,900 characters and is
/// refused at 12,100 with `msg_too_long`, and the count is **characters, not bytes** — 11,900 Japanese
/// characters go through as a 70 KB request. The old value was 3,900, from the days of `section` blocks
/// (3,000 each); keeping it there cut tables and fenced code blocks that would now fit in one post.
/// The 500 left over is room for whatever Slack counts that we cannot see.
pub const MAX_CHUNK_LIMIT: usize = 11_500;

/// Split a reply into lengths that fit in Slack.
///
/// `newline` looks for a break at paragraph → line → word. But it **never breaks before half the limit** —
/// cutting hard at the limit beats chopping at a break that is too early. `length` cuts hard at the limit.
///
/// It counts **characters** (Rust's `len()` is bytes, which would split Japanese text mid-character).
pub fn chunk(text: &str, limit: usize, newline_mode: bool) -> Vec<String> {
    let limit = limit.max(1);
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= limit {
        return vec![text.to_string()];
    }
    let rfind = |from: usize, pat: &[char]| -> Option<usize> {
        chars[..from.min(chars.len())]
            .windows(pat.len())
            .rposition(|w| w == pat)
    };
    let mut out = Vec::new();
    let mut start = 0usize;
    while chars.len() - start > limit {
        let window_end = start + limit;
        let rel = |abs: Option<usize>| abs.map(|i| i - start);
        let mut cut = limit;
        if newline_mode {
            let para = rel(rfind(window_end, &['\n', '\n']).filter(|&i| i > start));
            let line = rel(rfind(window_end, &['\n']).filter(|&i| i > start));
            let space = rel(rfind(window_end, &[' ']).filter(|&i| i > start));
            cut = match (para, line, space) {
                (Some(p), _, _) if p > limit / 2 => p,
                (_, Some(l), _) if l > limit / 2 => l,
                (_, _, Some(s)) if s > 0 => s,
                _ => limit,
            };
        }
        out.push(chars[start..start + cut].iter().collect());
        start += cut;
        // The newline right after the break is not carried into the next piece
        while chars.get(start) == Some(&'\n') {
            start += 1;
        }
    }
    if start < chars.len() {
        out.push(chars[start..].iter().collect());
    }
    out
}

/// file_id → local path downloaded into the inbox. Shared by the MCP `download_attachment` tool and
/// the prefetch download on receive (keeping the storage conventions and the limit check in one place).
pub async fn download_attachment(
    slack: &dyn Chat,
    file_id: &str,
    state_dir: &std::path::Path,
) -> Result<String, String> {
    let (url, name, size) = slack.file_info(file_id).await?;
    if size > MAX_ATTACHMENT_BYTES {
        // Wording copied from the original
        return Err(format!(
            "file too large: {:.1}MB, max 50MB",
            size as f64 / 1024.0 / 1024.0
        ));
    }
    let dest = state_dir
        .join("inbox")
        .join(Api::attachment_file_name(file_id, &name));
    if let Some(p) = dest.parent() {
        std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }
    slack.download_to(&url, &dest).await?;
    // The sweep piggybacks **after the write succeeds**. So there is no dedicated timer,
    // and so a sweep failure never affects this download (the file just written has mtime = now,
    // so it is not a target)
    Api::sweep_inbox(&state_dir.join("inbox"), crate::clock::now_ms());
    Ok(dest.to_string_lossy().to_string())
}

/// Switch to the delivered look: remove the ack and ⟳, add 🤖.
/// All best-effort — reactions are an observation signal, not the ledger, so
/// no_reaction / already_reacted never counts as a failed delivery.
pub async fn flip_to_received(slack: &dyn Chat, channel: &str, message_ts: &str, ack: &str) {
    let ctx = LogCtx {
        session_id: None,
        thread_key: Some(ThreadKey::new(channel, message_ts)),
    };
    for name in [ack, "arrows_counterclockwise"] {
        if let Err(e) = slack.remove_reaction(channel, message_ts, name).await {
            let m = format!("received-reaction remove '{name}' failed: {e}");
            ctx.debug("bridge", &m);
        }
    }
    if let Err(e) = slack.add_reaction(channel, message_ts, "robot_face").await {
        ctx.debug("bridge", &format!("received-reaction add failed: {e}"));
    }
}

// ─── Slack id shapes and mentions ──────────────────────────────────────────────
// Both users and bots render as `<@…>`. A bot is identified by its `B…` id.

/// A Slack id. The kind is known **from its shape alone** (no lookup).
pub struct SlackId;

impl SlackId {
    fn shaped(id: &str, first: &[char]) -> bool {
        let mut cs = id.chars();
        cs.next().is_some_and(|c| first.contains(&c))
            && id.len() > 1
            && cs.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    }

    pub fn is_user(id: &str) -> bool {
        Self::shaped(id, &['U'])
    }

    pub fn is_bot(id: &str) -> bool {
        Self::shaped(id, &['B'])
    }

    pub fn is_channel(id: &str) -> bool {
        Self::shaped(id, &['C', 'G'])
    }

    /// A DM channel (`D…`) — a room with only the bot and the other party.
    pub fn is_dm(id: &str) -> bool {
        Self::shaped(id, &['D'])
    }

    pub fn from_user_mention(token: &str) -> Option<String> {
        Self::parse_mention(token, '@', Self::is_user)
    }

    pub fn from_channel_mention(token: &str) -> Option<String> {
        Self::parse_mention(token, '#', Self::is_channel)
    }

    /// The id inside a mention token — `<@U…>` / `<@U…|label>` for a user, `<#C…>` / `<#C…|label>` for
    /// a channel — or a bare id written on its own. None if it is not such a reference.
    fn parse_mention(token: &str, sigil: char, shape: fn(&str) -> bool) -> Option<String> {
        let t = token.trim();
        let inner = t
            .strip_prefix('<')
            .and_then(|s| s.strip_prefix(sigil))
            .and_then(|s| s.strip_suffix('>'));
        let id = match inner {
            // A broken token whose label contains `>` is not treated as a mention (equivalent to `[^>]*`)
            Some(i) => match i.split_once('|') {
                Some((id, label)) if !label.contains('>') => id,
                Some(_) => t,
                None => i,
            },
            None => t,
        };
        shape(id).then(|| id.to_string())
    }

    /// A message timestamp (`1795667446.465899`) as an agent may have written it: as is, as the
    /// `p…` part of a link with the dot gone (`p1795667446465899`), or as a whole message link.
    /// Err when it is none of those: Slack answers such a ts as "not found", and that once read as
    /// "the thread was deleted".
    ///
    /// `thread`: the ts names a thread (`thread_ts`). A link to a reply then names the thread it is in
    /// (its `thread_ts=`); otherwise (`message_ts`) it names that reply itself.
    pub fn message_ts(given: &str, thread: bool) -> Result<String, String> {
        let t = given.trim();
        let dotted = |s: &str| {
            let (secs, frac) = s.split_once('.')?;
            let digits = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
            (digits(secs) && digits(frac)).then(|| s.to_string())
        };
        // `p` + ten digits of seconds and six of the rest, run together as a link writes them.
        // Exactly sixteen: a shorter run (seconds alone) is not a ts with its dot dropped
        let from_link_id = |s: &str| {
            let d = s.strip_prefix('p').unwrap_or(s);
            (d.len() == 16 && d.bytes().all(|b| b.is_ascii_digit())).then(|| format!("{}.{}", &d[..10], &d[10..]))
        };
        let found = if t.starts_with("http") {
            let query = t.split_once('?').map(|(_, q)| q).unwrap_or("");
            let in_thread = query.split('&').find_map(|kv| kv.strip_prefix("thread_ts=")).and_then(dotted);
            let path = t.split('?').next().unwrap_or(t);
            let this = path.rsplit('/').next().and_then(from_link_id);
            match thread {
                true => in_thread.or(this),
                false => this,
            }
        } else {
            dotted(t).or_else(|| from_link_id(t))
        };
        found.ok_or_else(|| {
            format!("{given:?} is not a Slack message timestamp: write it as seconds, a dot and six digits, like 1795667446.465899")
        })
    }
}


// ── reading back what was posted during a restart ──────────────────────────────────────────

/// Set by Slack's first `hello`: from then on Slack hands new posts to this process.
static SAID_HELLO: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// How far back a conversation's history is read for threads that may have new replies.
const CATCH_UP_THREADS_BACK_S: f64 = 7.0 * 24.0 * 3600.0;
/// The kinds of conversation read back: the ones the app holds `*:read` and `*:history` for.
const CATCH_UP_TYPES: &str = "public_channel,private_channel,im";
/// Conversations read at the same time. With 8 the 24 conversations took 2.9s (three rounds of
/// about a second each, 2026-12-07); Slack takes this many at once.
const CATCH_UP_AT_ONCE: usize = 32;

/// How far before the old process stopped taking posts the read-back starts (ms).
const CATCH_UP_MARGIN_MS: u64 = 10_000;

/// How many times a conversation Slack refused for its rate limit is read again.
const CATCH_UP_RETRIES: usize = 4;

/// How long Slack asks to wait, when an error is its rate limit (`Retry after: `Some(10s)``); a
/// little more than it asks, and 10s when it does not say.
fn retry_after(err: &str) -> Option<std::time::Duration> {
    if !err.contains("ratelimited") && !err.contains("rate limit") {
        return None;
    }
    let secs = err
        .split("Some(")
        .nth(1)
        .and_then(|r| r.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|n| n.parse::<u64>().ok())
        .unwrap_or(10);
    Some(std::time::Duration::from_millis(secs * 1000 + 500))
}

/// Whether a post read back already carries a reaction of ours: the process before took it (its 👀,
/// or the 🤖 that replaces it), so it is not handed on a second time.
fn taken_already(post: &serde_json::Value, bot: &str) -> bool {
    post["reactions"].as_array().into_iter().flatten().any(|r| {
        r["users"].as_array().into_iter().flatten().any(|u| u.as_str() == Some(bot))
    })
}

/// Hands on the posts sent while no process of ours was connected to Slack: from `since_ms` (when
/// the previous process stopped taking posts) until this one is connected. **Slack does send them
/// again itself, but only about a minute later** (2026-12-07: a post sent 1 second into the gap came
/// 60 seconds later). They go down the same path as a post Slack sends: the gateway's routing, or
/// the local intake. A post that comes both ways is taken once: the gateway's [`RecentPosts`] and
/// the Bridge's dedup drop the second.
///
/// [`RecentPosts`]: crate::bridge::gateway::RecentPosts
pub async fn catch_up(
    bot_token: String,
    since_ms: u64,
    tx: tokio::sync::mpsc::Sender<InboundMsg>,
    fleet: Option<tokio::sync::mpsc::Sender<FleetEvent>>,
) {
    let ctx = LogCtx::default();
    let started = std::time::Instant::now();
    // Read only once Slack hands posts to this process, so no post falls between the two
    for _ in 0..200 {
        if SAID_HELLO.load(std::sync::atomic::Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let api = match Api::new(&bot_token) {
        Ok(api) => std::sync::Arc::new(api),
        Err(e) => return ctx.error("slack", &format!("catch-up: no client: {e}")),
    };
    // **From a little before the stop**: Slack hands a post over a moment after it is sent, and a
    // post sent just before the old process stopped taking posts can reach nobody (2026-12-07: three
    // posts reached the gateway two seconds late, after the old process had stopped reading). The
    // posts the old process did take in that margin carry our reaction, and are skipped below
    let since = since_ms.saturating_sub(CATCH_UP_MARGIN_MS) as f64 / 1000.0;
    let bot = match api.auth_test().await {
        Ok((id, _)) => id,
        Err(e) => return ctx.error("slack", &format!("catch-up: could not tell which reactions are ours: {e}")),
    };
    let channels = match api.conversations_to_catch_up().await {
        Ok(c) => c,
        Err(e) => return ctx.error("slack", &format!("catch-up: could not list the conversations: {e}")),
    };
    let mut reads = tokio::task::JoinSet::new();
    let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(CATCH_UP_AT_ONCE));
    for channel in channels.clone() {
        let (api, gate) = (api.clone(), gate.clone());
        reads.spawn(async move {
            let _turn = gate.acquire_owned().await;
            let mut posts = api.posts_since_in(&channel, since).await;
            // **Slack's rate limit is waited out, not taken as "nothing there"**: a busy restart reads
            // many threads at once, and a refused read lost every post it held (2026-12-07: 26 posts,
            // `ratelimited`, retry after 10s)
            for _ in 0..CATCH_UP_RETRIES {
                let Err(e) = &posts else { break };
                let Some(wait) = retry_after(e) else { break };
                LogCtx::default().info("slack", &format!("catch-up: {channel} is rate limited — reading it again in {}s", wait.as_secs()));
                tokio::time::sleep(wait).await;
                posts = api.posts_since_in(&channel, since).await;
            }
            (channel, posts)
        });
    }
    let (mut found, mut failed, mut taken) = (0usize, 0usize, 0usize);
    while let Some(done) = reads.join_next().await {
        let Ok((channel, posts)) = done else { continue };
        let posts = match posts {
            Ok(p) => p,
            Err(e) => {
                failed += 1;
                ctx.debug("slack", &format!("catch-up: could not read {channel}: {e}"));
                continue;
            }
        };
        for raw in posts {
            let ts = raw["ts"].as_str().unwrap_or_default().to_string();
            if taken_already(&raw, &bot) {
                taken += 1;
                continue;
            }
            let Ok(ev) = serde_json::from_value::<SlackMessageEvent>(raw) else {
                ctx.debug("slack", &format!("catch-up: could not read the post {channel}:{ts}"));
                continue;
            };
            let mut body = SlackEventCallbackBody::Message(ev);
            words_from_blocks(&mut body);
            found += 1;
            ctx.info("slack", &format!("catch-up: handing on {channel}:{ts}, posted while restarting"));
            match &fleet {
                Some(fleet) => {
                    if let Some(item) = fleet_event_of(&body) {
                        let _ = fleet.send(item).await;
                    }
                }
                None => {
                    if let Some(msg) = inbound_of(body) {
                        let _ = tx.send(msg).await;
                    }
                }
            }
        }
    }
    ctx.info(
        "slack",
        &format!(
            "catch-up: read {} conversation(s) for posts since the restart: {found} handed on, {taken} taken already by the previous process, {failed} could not be read, {}ms",
            channels.len(),
            started.elapsed().as_millis()
        ),
    );
}

impl Api {
    /// Every conversation the bot is in, DMs included: anywhere a post can be meant for it.
    async fn conversations_to_catch_up(&self) -> Result<Vec<String>, String> {
        let mut out = Vec::new();
        let mut cursor = String::new();
        for _ in 0..5 {
            let mut params = vec![
                // Not `mpim`: the app has no `mpim:read`, and asking for it fails the whole call
                // (2026-12-07, `missing_scope`)
                ("types", CATCH_UP_TYPES),
                ("exclude_archived", "true"),
                ("limit", "200"),
            ];
            if !cursor.is_empty() {
                params.push(("cursor", cursor.as_str()));
            }
            let page = self.get_json("users.conversations", &params).await?;
            out.extend(page["channels"].as_array().into_iter().flatten().filter_map(|c| c["id"].as_str().map(str::to_string)));
            cursor = page["response_metadata"]["next_cursor"].as_str().unwrap_or_default().to_string();
            if cursor.is_empty() {
                break;
            }
        }
        Ok(out)
    }

    /// The posts one conversation got after `since` (Slack's seconds), oldest first, each carrying
    /// its channel like a Slack event: new top-level posts, and the newer replies of the threads
    /// whose latest reply came after `since`.
    async fn posts_since_in(&self, channel: &str, since: f64) -> Result<Vec<serde_json::Value>, String> {
        let oldest = format!("{:.6}", (since - CATCH_UP_THREADS_BACK_S).max(0.0));
        let page = self
            .get_json("conversations.history", &[("channel", channel), ("oldest", &oldest), ("limit", "200")])
            .await?;
        let since_s = format!("{since:.6}");
        let mut out = Vec::new();
        let mut roots = Vec::new();
        for m in messages_of(&page) {
            if ts_of(m, "ts") > since {
                out.push(m.clone());
            }
            if ts_of(m, "latest_reply") > since
                && let Some(root) = str_of(m, "ts")
            {
                roots.push(root.to_string());
            }
        }
        // **The threads are read all at once.** One after another, a conversation with eight busy
        // threads took 2.7s of a restart (2026-12-07), and every post read back waited for it
        let reads = roots.iter().map(|root| {
            let since_s = since_s.clone();
            async move {
                let replies = self
                    .get_json(
                        "conversations.replies",
                        &[("channel", channel), ("ts", root), ("oldest", &since_s), ("limit", "200")],
                    )
                    .await?;
                Ok::<_, String>(messages_of(&replies).filter(|r| str_of(r, "ts") != Some(root.as_str())).cloned().collect::<Vec<_>>())
            }
        });
        for replies in futures_util::future::join_all(reads).await {
            out.extend(replies?);
        }
        Ok(posts_after(out, channel, since))
    }
}

/// A Slack ts field as seconds (0 when missing).
fn ts_of(m: &serde_json::Value, key: &str) -> f64 {
    str_of(m, key).and_then(|t| t.parse().ok()).unwrap_or(0.0)
}

/// The posts after `since` that are new posts (not joins, edits or other notices), oldest first,
/// each once and carrying `channel` like an event.
fn posts_after(mut posts: Vec<serde_json::Value>, channel: &str, since: f64) -> Vec<serde_json::Value> {
    posts.retain(|m| {
        ts_of(m, "ts") > since
            && matches!(str_of(m, "subtype"), None | Some("file_share") | Some("thread_broadcast") | Some("bot_message"))
    });
    posts.sort_by(|a, b| ts_of(a, "ts").total_cmp(&ts_of(b, "ts")));
    posts.dedup_by(|a, b| a["ts"] == b["ts"]);
    for m in &mut posts {
        m["channel"] = serde_json::Value::String(channel.to_string());
    }
    posts
}

#[cfg(test)]
mod tests {
    /// What reaches us raw when the Home holds a block the library cannot read.
    #[test]
    fn the_homes_events_are_read_from_a_raw_frame() {
        let names = |v: serde_json::Value| -> Vec<String> {
            super::home_events_of(&v.to_string())
                .into_iter()
                .map(|e| match e {
                    crate::chat::slack::FleetEvent::Event { name, event } => format!("{name} {} {}", event["user"], event["tab"]),
                    crate::chat::slack::FleetEvent::Action { action, body } => format!("{} {} {}", action["action_id"], action["value"], body["user"]["id"]),
                    _ => "other".into(),
                })
                .collect()
        };
        let table = serde_json::json!({"type": "data_table"});
        let opened = serde_json::json!({"envelope_id": "1", "type": "events_api", "payload": {"type": "event_callback",
            "event": {"type": "app_home_opened", "user": "U1", "tab": "home", "view": {"type": "home", "blocks": [table]}}}});
        assert_eq!(names(opened), ["app_home_opened \"U1\" \"home\""]);
        let press = |kind: &str| serde_json::json!({"envelope_id": "2", "type": "interactive", "payload": {"type": "block_actions",
            "user": {"id": "U1"}, "view": {"type": kind, "blocks": [table]}, "actions": [{"action_id": "home:pick", "value": "d2026-12-21"}]}});
        assert_eq!(names(press("home")), ["\"home:pick\" \"d2026-12-21\" \"U1\""]);
        assert!(names(press("modal")).is_empty(), "not ours to read");
        assert!(super::home_events_of("not json").is_empty());
    }


    /// A read Slack refused for its rate limit is read again after the wait it asks for; any
    /// other error is not.
    #[test]
    fn a_rate_limited_read_is_read_again_after_the_wait_slack_asks_for() {
        let e = "Slack API rate limit error: ratelimited\nBody: '{\"ok\":false,\"error\":\"ratelimited\"}'. Retry after: `Some(10s)`";
        assert_eq!(super::retry_after(e), Some(std::time::Duration::from_millis(10_500)));
        assert_eq!(super::retry_after("ratelimited"), Some(std::time::Duration::from_millis(10_500)));
        assert_eq!(super::retry_after("Slack API error: channel_not_found"), None);
    }

    /// A post the process before took carries our reaction, and is not read back a second time;
    /// one with only other people's reactions, or none, is.
    #[test]
    fn a_post_with_our_reaction_was_taken_already() {
        let ours = serde_json::json!({"ts": "1.1", "reactions": [{"name": "eyes", "users": ["UBOT"], "count": 1}]});
        let theirs = serde_json::json!({"ts": "1.2", "reactions": [{"name": "eyes", "users": ["U1"], "count": 1}]});
        let none = serde_json::json!({"ts": "1.3"});
        assert!(super::taken_already(&ours, "UBOT"));
        assert!(!super::taken_already(&theirs, "UBOT"));
        assert!(!super::taken_already(&none, "UBOT"));
    }

    /// What a restart reads back: only new posts after the moment the old process stopped taking
    /// them, oldest first, each once, carrying the channel like an event.
    #[test]
    fn read_back_posts_are_the_new_posts_after_the_stop() {
        let posts = vec![
            serde_json::json!({"type": "message", "user": "U1", "text": "b", "ts": "102.000002"}),
            serde_json::json!({"type": "message", "user": "U1", "text": "before", "ts": "99.000000"}),
            serde_json::json!({"type": "message", "subtype": "channel_join", "user": "U2", "ts": "101.5"}),
            serde_json::json!({"type": "message", "user": "U1", "text": "a", "ts": "101.000001", "thread_ts": "50.0"}),
            serde_json::json!({"type": "message", "user": "U1", "text": "a", "ts": "101.000001", "thread_ts": "50.0"}),
            serde_json::json!({"type": "message", "subtype": "bot_message", "bot_id": "B1", "text": "bot", "ts": "103.0"}),
        ];
        let got = posts_after(posts, "C9", 100.0);
        let ts: Vec<&str> = got.iter().map(|m| m["ts"].as_str().unwrap()).collect();
        assert_eq!(ts, vec!["101.000001", "102.000002", "103.0"]);
        assert!(got.iter().all(|m| m["channel"] == "C9"));
    }

    /// A post read back from history goes down the same path as one Slack sends: it becomes the
    /// same event for the gateway and the same message for the Bridge.
    #[test]
    fn a_post_read_back_from_history_reads_like_a_sent_one() {
        let raw = serde_json::json!({
            "type": "message", "user": "U_OWNER", "text": "<@U_BOT> are you there", "ts": "101.000001",
            "thread_ts": "50.000000", "channel": "C9", "client_msg_id": "x", "team": "T1",
            "blocks": [], "reply_count": 0
        });
        let ev: SlackMessageEvent = serde_json::from_value(raw).unwrap();
        let body = SlackEventCallbackBody::Message(ev);
        let Some(FleetEvent::Event { name, event }) = fleet_event_of(&body) else { panic!("no fleet event") };
        let msg = inbound_from_relay(&name, &event).expect("an inbound message");
        assert_eq!((msg.channel.as_str(), msg.ts.as_str()), ("C9", "101.000001"));
        assert_eq!(msg.thread_ts.as_deref(), Some("50.000000"));
        assert_eq!(msg.user.as_deref(), Some("U_OWNER"));
        assert!(msg.text.contains("are you there"));
    }

    use super::NameCache;

    /// A post of blocks reads as what it shows, buttons included, not as its notification line.
    #[test]
    fn a_post_of_blocks_is_read_from_its_blocks() {
        let m = serde_json::json!({
            "ts": "1.2", "text": "許可の確認: Bash", "bot_id": "B1",
            "blocks": [
                {"type": "markdown", "text": ":lock: **許可の確認** — `Bash`\n• 実行するコマンド:\n```ls```"},
                {"type": "actions", "elements": [
                    {"type": "button", "text": {"type": "plain_text", "text": "今回だけ許可"}},
                    {"type": "button", "text": {"type": "plain_text", "text": "拒否"}}
                ]}
            ]
        });
        assert_eq!(
            super::fetched_msg(&m).text,
            ":lock: **許可の確認** — `Bash`\n• 実行するコマンド:\n```ls```\n[今回だけ許可] [拒否]"
        );
        // A person's post (rich text blocks) keeps its text
        let p = serde_json::json!({"ts": "1.3", "text": "hello", "blocks": [{"type": "rich_text", "elements": []}]});
        assert_eq!(super::fetched_msg(&p).text, "hello");
        // Slack keeps the markdown block as rich text: it reads back as the same lines
        let stored = serde_json::json!({
            "ts": "1.4", "text": "許可の確認: Bash", "bot_id": "B1",
            "blocks": [
                {"type": "rich_text", "elements": [
                    {"type": "rich_text_section", "elements": [
                        {"type": "emoji", "name": "lock"}, {"type": "text", "text": " "},
                        {"type": "text", "text": "許可の確認", "style": {"bold": true}},
                        {"type": "text", "text": " — "}, {"type": "text", "text": "Bash", "style": {"code": true}}
                    ]},
                    {"type": "rich_text_list", "style": "bullet", "elements": [
                        {"type": "rich_text_section", "elements": [{"type": "text", "text": "実行するコマンド:"}]}
                    ]},
                    {"type": "rich_text_preformatted", "elements": [{"type": "text", "text": "ls"}]}
                ]},
                {"type": "actions", "elements": [{"type": "button", "text": {"type": "plain_text", "text": "拒否"}}]}
            ]
        });
        assert_eq!(
            super::fetched_msg(&stored).text,
            ":lock: **許可の確認** — `Bash`\n• 実行するコマンド:\n```ls```\n[拒否]"
        );
    }

    /// A permission prompt says what the call acts on and what for, in the thread's language
    /// (it used to be the raw input as JSON, in English).
    #[test]
    fn a_permission_prompt_names_the_place_and_the_purpose() {
        use crate::i18n::{with, Lang};
        let read = serde_json::json!({"file_path": "/mnt/dev/app/reports/after/01.png", "description": "Check the screenshot"});
        let ja = with(Lang::Ja, || super::perm_prompt_body("Read", &read));
        assert_eq!(
            ja,
            ":lock: **許可の確認** \u{2014} `Read`\n\u{2022} 何のための作業か: Check the screenshot\n\u{2022} 読むファイル: `/mnt/dev/app/reports/after/01.png` "
        );
        let en = with(Lang::En, || super::perm_prompt_body("Read", &read));
        assert!(en.contains("\u{2022} Reads the file: `/mnt/dev/app/reports/after/01.png` "), "{en}");
        let write = serde_json::json!({"file_path": "/etc/hosts", "content": "x"});
        assert!(with(Lang::Ja, || super::perm_prompt_body("Write", &write)).contains("書き込むファイル: `/etc/hosts` "));
        let bash = serde_json::json!({"command": "rm -r build", "description": "Clean up"});
        let b = with(Lang::En, || super::perm_prompt_body("Bash", &bash));
        assert!(b.contains("\u{2022} What it is for: Clean up\n\u{2022} Runs:\n```rm -r build```"), "{b}");
        let grep = serde_json::json!({"pattern": "TODO", "path": "/mnt/dev/other"});
        let g = with(Lang::Ja, || super::perm_prompt_body("Grep", &grep));
        assert!(g.contains("探す物: `TODO` ") && g.contains("探す場所: `/mnt/dev/other` "), "{g}");
        // A tool this does not know: its input as it came
        let odd = serde_json::json!({"x": 1});
        assert!(with(Lang::En, || super::perm_prompt_body("Odd", &odd)).ends_with("```{\"x\":1}```"));
    }

    /// A confirmation found on the screen carries what the screen shows above its title.
    #[test]
    fn a_screen_confirmation_post_shows_the_command_it_is_about() {
        use crate::i18n::{with, Lang};
        let d = crate::agent::Dialog {
            title: "Reads outside the working directories are blocked".into(),
            footer: "Esc to cancel".into(),
            options: vec!["Yes".into(), "No".into()],
            details: vec![String::new(), String::new()],
            selected: 0,
            asked: false,
            context: vec!["Read file".into(), "Read(/mnt/dev/app/reports/after/01.png)".into()],
        };
        let ja = with(Lang::Ja, || super::dialog_body(&d, true));
        assert!(
            ja.contains("**Reads outside the working directories are blocked**\nしようとしていること(Claude Code の画面のまま):\n\u{25e6} `Read file` \n\u{25e6} `Read(/mnt/dev/app/reports/after/01.png)` \n**1.** Yes"),
            "{ja}"
        );
        let en = with(Lang::En, || super::dialog_body(&d, false));
        assert!(en.contains("What it wants to do (as Claude Code's screen shows it):"), "{en}");
    }

    /// The sign-in wait says what Claude waits for, the link whole, and what each button does —
    /// not the screen's own lines, which name a key nobody in the thread can press.
    #[test]
    fn the_sign_in_wait_is_said_in_words_with_its_link() {
        use crate::agent::screen::{tests::SIGN_IN_SCREEN, Pane};
        use crate::i18n::{with, Lang};
        let d = Pane::new(SIGN_IN_SCREEN).dialog().unwrap();
        let url = d.sign_in().unwrap().1.to_string();
        for lang in [Lang::Ja, Lang::En] {
            let open = with(lang, || super::dialog_body(&d, true));
            println!("--- {lang:?} open\n{open}");
            assert!(open.contains(&url) && open.contains("claude.ai Plaud"), "{open}");
            assert!(!open.contains("c to copy") && !open.contains("Signed in (Enter)"), "{open}");
            let done = with(lang, || super::answered_dialog(&d, Some(0), "U1"));
            let skipped = with(lang, || super::answered_dialog(&d, None, "U1"));
            println!("--- {lang:?} answered\n{done}\n--- {lang:?} skipped\n{skipped}");
            assert!(!done.contains(&url), "{done}");
        }
        let ja = with(Lang::Ja, || super::dialog_body(&d, true));
        assert!(ja.contains("「サインインした」") && ja.contains("「サインインしない」"), "{ja}");
    }

    /// The question before a connector's sign-in, in a Japanese thread and an English one: the
    /// post and its buttons, from the real screen (2026-12-20).
    #[test]
    fn the_sign_in_question_is_said_in_the_threads_language() {
        use crate::agent::screen::{tests::SIGN_IN_ASK_REAL, Pane};
        use crate::i18n::{with, Lang};
        let d = Pane::new(SIGN_IN_ASK_REAL).dialog().unwrap();
        assert_eq!(d.sign_in_ask(), Some("claude.ai Plaud"));
        assert!(esc_exits(&d), "a third button doing what Not now does");
        for lang in [Lang::Ja, Lang::En] {
            let body = with(lang, || super::dialog_body(&d, true));
            let buttons: Vec<String> =
                with(lang, || d.options.iter().enumerate().map(|(i, o)| super::row_button_label(&d, i, o)).collect());
            println!("--- {lang:?}\n{body}\n[{}]", buttons.join("] ["));
            let done = with(lang, || super::answered_dialog(&d, Some(0), "U1"));
            let not = with(lang, || super::answered_dialog(&d, Some(1), "U1"));
            println!("--- {lang:?} answered\n{done}\n--- {lang:?} not now\n{not}");
            assert!(!body.contains("Yes, sign in") && !body.contains("enter to confirm"), "{body}");
        }
        let ja = with(Lang::Ja, || super::dialog_body(&d, true));
        assert!(ja.contains("「サインインする」") && ja.contains("「今はしない」"), "{ja}");
    }

    /// The two account screens of a resumed conversation, read off copies of the real screens,
    /// say what is being decided and leave out the conversation above them.
    #[test]
    fn the_account_screens_say_what_is_being_decided() {
        use crate::agent::screen::{tests::{COPY_SESSION_SCREEN, OTHER_ACCOUNT_SCREEN}, Pane};
        use crate::i18n::{with, Lang};
        let first = Pane::new(OTHER_ACCOUNT_SCREEN).dialog().unwrap();
        let ja = with(Lang::Ja, || super::dialog_body(&first, true));
        eprintln!("--- ja 1 ---\n{ja}");
        assert!(ja.starts_with(":warning: このスレッドの会話は別のアカウントで始めた物で、今の Claude Code は alice@example.com (Example Inc) でサインイン"), "{ja}");
        assert!(ja.contains("**3.** Copy to alice@example.com (Example Inc) and continue\n\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}会話を今のアカウントに写して続けます。"), "{ja}");
        assert!(!ja.contains("Esc to exit"), "{ja}");
        assert!(!ja.contains("しようとしていること") && !ja.contains("Nothing changed"), "{ja}");
        assert!(ja.contains("**3.** Copy to alice@example.com (Example Inc) and continue"), "{ja}");
        assert!(super::esc_exits(&first));
        let en = with(Lang::En, || super::dialog_body(&first, true));
        eprintln!("--- en 1 ---\n{en}");
        assert!(en.starts_with(":warning: This thread's conversation was started on another account, and Claude Code is signed in as alice@example.com (Example Inc) now."), "{en}");

        let second = Pane::new(COPY_SESSION_SCREEN).dialog().unwrap();
        let ja = with(Lang::Ja, || super::dialog_body(&second, true));
        eprintln!("--- ja 2 ---\n{ja}");
        assert!(ja.starts_with(":warning: このスレッドの会話を alice@example.com (Example Inc) に写す前の、最後の確認です。"), "{ja}");
        assert!(!ja.contains("しようとしていること") && !ja.contains("Crunched"), "{ja}");
        assert!(!super::esc_exits(&second));
        let en = with(Lang::En, || super::dialog_body(&second, true));
        eprintln!("--- en 2 ---\n{en}");
    }

    #[test]
    fn a_known_name_is_not_asked_again() {
        let c = NameCache::default();
        assert_eq!(c.get("C1"), Err(None));
        assert_eq!(c.put("C1", Ok(Some("#agentops".into()))), Some("#agentops".into()));
        assert_eq!(c.get("C1"), Ok(Some("#agentops".into())));
    }

    #[test]
    fn a_refused_lookup_keeps_the_last_name() {
        let c = NameCache::default();
        c.put("C1", Ok(Some("#agentops".into())));
        // Slack rate-limits the next lookup: the name stays, not the id.
        assert_eq!(c.put("C1", Err(())), Some("#agentops".into()));
        assert_eq!(c.get("C1"), Ok(Some("#agentops".into())));
    }

    #[test]
    fn an_unnamed_id_waits_before_asking_again() {
        let c = NameCache::default();
        assert_eq!(c.put("C9", Err(())), None);
        assert_eq!(c.get("C9"), Ok(None));
    }


    #[test]
    fn a_message_ts_is_taken_in_the_shapes_an_agent_writes_it() {
        use super::SlackId;
        let ts = |s: &str| SlackId::message_ts(s, true);
        assert_eq!(ts("1795667446.465899").unwrap(), "1795667446.465899");
        assert_eq!(ts(" 1795667446.465899 ").unwrap(), "1795667446.465899");
        // The dot lost, as a link writes it: this once came back as "the thread root was deleted"
        assert_eq!(ts("1795667446465899").unwrap(), "1795667446.465899");
        assert_eq!(ts("p1795667446465899").unwrap(), "1795667446.465899");
        assert_eq!(ts("https://x.slack.com/archives/C0CG6UJ578U/p1795667446465899").unwrap(), "1795667446.465899");
        // A reply's link: as a thread, the thread it is in; as a message, the reply itself
        let reply = "https://x.slack.com/archives/C0CG/p1795667157981069?thread_ts=1795667076.418239&cid=C0CG";
        assert_eq!(ts(reply).unwrap(), "1795667076.418239");
        assert_eq!(SlackId::message_ts(reply, false).unwrap(), "1795667157.981069");
        // Seconds alone are not a ts with its dot dropped
        for bad in ["", "abc", "1795667446.", ".465899", "12345", "1795667446", "17956674464658990", "1795667446.46x899", "p"] {
            let e = ts(bad).unwrap_err();
            assert!(e.contains("not a Slack message timestamp"), "{bad:?}: {e}");
        }
    }

    /// A page with a block kind the library's types do not know (`rich_text_header`, made from a
    /// Markdown `##`) still reads: once it failed the whole thread, and with it the Owner's links.
    #[test]
    fn a_page_with_unknown_block_kinds_still_reads() {
        let page = serde_json::json!({
            "ok": true,
            "messages": [
                {"type": "message", "user": "U_OWNER", "text": "ship it", "ts": "1.1", "thread_ts": "1.0",
                 "blocks": [{"type": "rich_text", "elements": [{"type": "rich_text_header", "elements": []}]}]},
                {"type": "message", "bot_id": "B1", "text": "## Plan", "ts": "1.2", "thread_ts": "1.0",
                 "blocks": [{"type": "some_future_block"}]},
            ]
        });
        let msgs: Vec<_> = super::messages_of(&page).map(super::fetched_msg).collect();
        assert_eq!(msgs.len(), 2);
        assert_eq!((msgs[0].user.as_str(), msgs[0].text.as_str(), msgs[0].ts.as_str()), ("U_OWNER", "ship it", "1.1"));
        assert_eq!(msgs[0].thread_ts.as_deref(), Some("1.0"));
        assert_eq!(msgs[1].user, "bot");

        let at = super::message_at_of(&page, "1.1").unwrap();
        assert_eq!((at.user.as_deref(), at.is_bot, at.thread_ts.as_str()), (Some("U_OWNER"), false, "1.0"));
        // Another ts first → not taken as that message
        assert!(super::message_at_of(&page, "9.9").is_none());
        // A root with no thread_ts is its own thread
        let root = serde_json::json!({"messages": [{"bot_id": "B1", "ts": "2.0"}]});
        let at = super::message_at_of(&root, "2.0").unwrap();
        assert!(at.is_bot && at.thread_ts == "2.0" && at.user.is_none());
    }

    fn q(title: &str, multi: bool) -> crate::agent::Question {
        crate::agent::Question {
            title: title.into(),
            header: "H".into(),
            options: vec!["Alpha".into(), "Bravo".into()],
            details: vec!["first".into(), String::new()],
            multi,
        }
    }

    /// The form is written as JSON and read into the crate's types; a shape the crate cannot
    /// read would only show at run time, as a question that never reaches the thread.
    /// `post_blocks` reads the JSON into Slack's types, so a shape they refuse never reaches Slack.
    #[test]
    fn the_folder_offer_is_blocks_slack_accepts() {
        let blocks = folder_offer_blocks("Create it?", "{\"path\":\"/a\"}");
        let parsed: Vec<SlackBlock> = serde_json::from_value(blocks.clone()).expect("valid blocks");
        assert_eq!(parsed.len(), 2);
        let again = serde_json::to_string(&parsed).unwrap();
        assert!(again.contains("perm:mkdir-yes:folder") && again.contains("perm:mkdir-no:folder"), "{again}");
        assert!(again.contains("\\\"path\\\""), "the offer rides in the button: {again}");
    }

    #[test]
    fn the_join_offer_is_blocks_slack_accepts_with_unique_ids() {
        let machines = vec![("gw (gateway)".to_string(), "v-gw".to_string()), ("a:b".to_string(), "v-ab".to_string())];
        let blocks = join_offer_blocks("Which?", &machines, "v-later");
        let parsed: Vec<SlackBlock> = serde_json::from_value(blocks.clone()).expect("valid blocks");
        assert_eq!(parsed.len(), 2);
        let els = blocks[1]["elements"].as_array().unwrap();
        let ids: Vec<&str> = els.iter().map(|e| e["action_id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["perm:join-pick:0", "perm:join-pick:1", "perm:join-later:0"]);
        assert_eq!(els[1]["value"], "v-ab");
        assert_eq!(els[2]["value"], "v-later");
    }

    #[test]
    fn the_join_offer_caps_at_slacks_limit() {
        let many: Vec<_> = (0..30).map(|i| (format!("m{i}"), format!("m{i}"))).collect();
        let blocks = join_offer_blocks("Q", &many, "later");
        assert_eq!(blocks[1]["elements"].as_array().unwrap().len(), JOIN_MAX_BUTTONS + 1);
        let _: Vec<SlackBlock> = serde_json::from_value(blocks).expect("valid blocks");
    }

    #[test]
    fn the_question_form_reads_into_blocks_for_every_shape() {
        let qs = [q("One?", false), q("Several?", true)];
        let blocks = question_blocks("r1", &qs).expect("the form reads into blocks");
        let json = serde_json::to_string(&blocks).unwrap();
        assert!(json.contains("radio_buttons") && json.contains("checkboxes"), "{json}");
        assert!(json.contains("plain_text_input"), "a one-choice question takes words: {json}");
        assert!(json.contains("perm:dlg-submit:r1") && json.contains("perm:dlg-cancel:r1"));
        // Only Submit and Cancel are tagged for the click reader; ticking a box is not a click
        assert_eq!(json.matches("perm:").count(), 2, "{json}");
    }

    /// **The question survives the answer.** The post used to be replaced by "\u{2705} <label>",
    /// so a thread read a week later showed a tick with nothing to attach it to: neither what
    /// had been asked nor what else had been on offer (user, 2026-09-25).
    #[test]
    fn an_answered_question_still_shows_what_was_asked() {
        let d = crate::agent::Dialog {
            title: "Which one next?".into(),
            footer: String::new(),
            options: vec!["Watch the screen".into(), "Update the laptop".into()],
            details: vec!["now and then".into(), String::new()],
            selected: 0,
            asked: true,
            context: Vec::new(),
        };
        let out = answered_dialog(&d, Some(1), "U_OWNER");
        // **The question first, the answer under it.** The verdict on top read as a headline
        // with what was asked buried beneath it
        assert!(out.starts_with("**Which one next?**"), "{out}");
        assert!(
            out.trim_end().ends_with("\u{2705} Update the laptop \u{2014} <@U_OWNER>"),
            "{out}"
        );
        assert!(out.contains("**1.** Watch the screen"), "the other rows went missing: {out}");
        assert!(out.contains("now and then"), "the descriptions went missing: {out}");
        assert!(!out.contains("```"), "the rows went back into a code block: {out}");
        assert!(!out.contains("\u{25b6}"), "the row marker is back: {out}");
        // Nothing left inviting an answer that has already been given
        assert!(!out.contains("asking"), "{out}");

        let off = answered_dialog(&d, None, "U_OWNER");
        assert!(off.trim_end().ends_with("<@U_OWNER>"), "{off}");
        assert!(off.contains("\u{1f6ab}"), "{off}");
        assert!(off.contains("Which one next?"), "{off}");
    }

    /// An event we have no model for is logged by its `type`, and a long body is cut.
    #[test]
    fn an_unknown_event_is_named_by_its_type() {
        let raw = serde_json::json!({ "type": "agent_session_deleted", "channel": "C1" });
        assert!(super::unknown_event_line(&raw).starts_with("agent_session_deleted {"));
        let long = serde_json::json!({ "type": "x", "blob": "あ".repeat(2000) });
        let line = super::unknown_event_line(&long);
        assert!(line.ends_with('…'));
        assert!(line.chars().count() < 900);
    }

    /// Slack's native stop button on a session. Measured shape: `channel`, `thread_ts`, `user`, `event_ts`.
    #[test]
    fn slacks_stop_button_arrives_as_a_stop() {
        let ev = serde_json::json!({
            "channel": "C1", "thread_ts": "1.1", "user": "U_OWNER", "event_ts": "2.2"
        });
        let msg = inbound_from_relay("agent_session_stopped", &ev).expect("a stop");
        assert_eq!(msg.text, "stop", "the word the Bridge already acts on");
        assert_eq!(msg.thread_ts.as_deref(), Some("1.1"));
        assert_eq!(msg.ts, "2.2");
        assert_eq!(msg.user.as_deref(), Some("U_OWNER"));
        assert!(msg.reaction.is_none(), "nobody reacted — do not claim they did");

        // A session channel carries no thread. There is no turn to stop, so nothing is invented
        let channel_session = serde_json::json!({"channel": "C1", "event_ts": "2.2"});
        assert!(inbound_from_relay("agent_session_stopped", &channel_session).is_none());
    }

    /// A person renaming the thread in Slack's sidebar. It is not a message: nothing goes to the
    /// agent, the Bridge only learns whose name the thread carries.
    #[test]
    fn a_rename_by_hand_arrives_as_a_title_and_no_text() {
        let ev = serde_json::json!({
            "channel": "C1", "thread_ts": "1.1", "title": "the cache rewrite", "previous_title": "fix the tests"
        });
        let msg = inbound_from_relay("agent_session_title_changed", &ev).expect("a rename");
        assert_eq!(msg.session_title.as_deref(), Some("the cache rewrite"));
        assert_eq!(msg.thread_ts.as_deref(), Some("1.1"));
        assert!(msg.text.is_empty(), "nothing for the agent to read");
        assert!(inbound_from_relay("agent_session_title_changed", &serde_json::json!({"channel":"C1","title":"x"})).is_none());
    }

    /// Slack checks a session title like a channel name — measured against the live API.
    #[test]
    fn a_session_title_drops_what_slack_rejects() {
        let t = |s: &str| session_title(s);
        assert_eq!(t("Slack thread titles: can we?").as_deref(), Some("Slack thread titles can we?"));
        assert_eq!(t("@alice #general a/b").as_deref(), Some("alice general a b"));
        assert_eq!(
            t("<@U0B6P89FM4N> new session 2").as_deref(),
            Some("new session 2"),
            "a mention is markup, not a word"
        );
        assert_eq!(
            t("ask <#C1|team> and <!here> about x < y").as_deref(),
            Some("ask and about x y"),
            "the markup goes, and a bare < is a refused mark like any other"
        );
        // Measured 2026-10-03: one refused mark refuses the whole title, so each becomes a space
        assert_eq!(t("付箋を task card に、考え中の表示を理由で持つ").as_deref(), Some("付箋を task card に 考え中の表示を理由で持つ"));
        assert_eq!(t("「名前付け」・調査 → 原因…").as_deref(), Some("名前付け 調査 原因"));
        assert_eq!(t("a+b*c~d%e$f;g[h]{i}`j^k\\l–m—n²").as_deref(), Some("a b c d e f g h i j k l m n"));
        assert_eq!(t("Ａ１ ｶﾀｶﾅ ー 한국어 café 😀").as_deref(), Some("Ａ１ ｶﾀｶﾅ ー 한국어 café 😀"));
        assert_eq!(t("a&b 'c' \"d\" e=f g|h (i) j_k-l. m, n! o?").as_deref(), Some("a&b 'c' \"d\" e=f g|h (i) j_k-l. m, n! o?"));
        assert_eq!(t("a　b").as_deref(), Some("a b"), "a full-width space is refused");
        // A link keeps its label; a bare one goes
        assert_eq!(
            t("see <https://example.com/a?b=c|the doc> and <https://example.com/x>").as_deref(),
            Some("see the doc and")
        );
        assert_eq!(t("  ### "), None, "nothing usable is left");
        assert_eq!(t("").as_deref(), None);
        assert_eq!(t(&"あ".repeat(300)).unwrap().chars().count(), 200);
    }
    /// **Up to two of our own is normal** (slack-morphism's default; confirmed in the startup log on a real machine).
    /// From the third on, another process is consuming the same app = an accident.
    #[test]
    fn a_third_socket_connection_is_someone_else() {
        for ok in [1, 2] {
            assert!(connection_warning(ok).is_none(), "{ok}");
        }
        for n in [3, 5] {
            let w = connection_warning(n).unwrap_or_default();
            assert!(w.contains(&format!("{n} live connections")), "{w}");
            assert!(w.contains("SPLIT"), "{w}");
        }
    }

    use super::*;

    /// Only attachments past the TTL are deleted. One right at the TTL boundary is kept.
    #[test]
    fn the_inbox_sweep_removes_only_files_past_the_ttl() {
        let dir = std::env::temp_dir().join(format!("scinbox-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str| {
            let p = dir.join(name);
            std::fs::write(&p, b"x").unwrap();
            p
        };
        let (fresh, old, edge) = (write("fresh"), write("old"), write("edge"));
        // mtime is "now", so advance the sweep's now to create age
        let now = crate::clock::now_ms();
        Api::sweep_inbox(&dir, now); // nothing deleted yet
        assert!(fresh.exists() && old.exists());

        Api::sweep_inbox(&dir, now + INBOX_TTL_MS + 1_000);
        assert!(!old.exists(), "TTL を過ぎたものは消す");
        assert!(!fresh.exists(), "同じ時刻に書いたものは同じ扱い");
        assert!(!edge.exists());

        // Does not fail even on an unreadable directory
        Api::sweep_inbox(std::path::Path::new("/nonexistent-inbox-3f9"), now);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The stored name is always one component directly under the inbox — name is external input from Slack.
    #[test]
    fn attachment_name_never_escapes_the_inbox() {
        assert_eq!(Api::attachment_file_name("F1", "shot.png"), "F1-shot.png");
        assert_eq!(
            Api::attachment_file_name("F1", "../../etc/passwd"),
            "F1-passwd"
        );
        assert_eq!(Api::attachment_file_name("F1", "a/b.txt"), "F1-b.txt");
        assert_eq!(
            Api::attachment_file_name("F1", "..\\..\\win.txt"),
            "F1-....win.txt"
        );
        assert_eq!(
            Api::attachment_file_name("F1", ".."),
            "F1",
            "残らなければ id だけ"
        );
        assert_eq!(Api::attachment_file_name("F1", ""), "F1");
        assert_eq!(Api::attachment_file_name("F1", "   "), "F1");
        assert_eq!(
            Api::attachment_file_name("F1", "スクショ 1.png"),
            "F1-スクショ 1.png"
        );
        // file_id is external input too (an MCP tool argument) — treated the same
        assert_eq!(Api::attachment_file_name("../../F1", "a.png"), "F1-a.png");
        assert_eq!(Api::attachment_file_name("/", "a.png"), "attachment-a.png");
        // No input escapes the inbox directory — and none turns into "." / ".."
        let inbox = std::path::Path::new("/s/inbox");
        for (id, name) in [
            ("F1", "../../etc/passwd"),
            ("..", ".."),
            ("", "a/../../b"),
            (" .. ", " .. "),
            ("\"..\"", "\"..\""),
            (".", "."),
        ] {
            let s = Api::attachment_file_name(id, name);
            assert!(!matches!(s.as_str(), "." | ".."), "{id:?}/{name:?} → {s:?}");
            let p = inbox.join(&s);
            assert_eq!(p.parent(), Some(inbox), "{p:?} escaped the inbox");
        }
        // Drop `"`, which breaks the envelope attribute (file_paths="…")
        assert_eq!(Api::attachment_file_name("F1", "a\"b.png"), "F1-ab.png");
    }

    use crate::chat::fake::FakeChat;

    /// An attachment that is too large is refused **before** the download starts (FakeChat's download_to
    /// returns Err with different wording — if the check did not return first, the wording comparison would fail).
    #[tokio::test]
    async fn oversized_attachment_is_refused_before_downloading() {
        let mut api = FakeChat::default();
        api.file_size = MAX_ATTACHMENT_BYTES + 1;
        let err = download_attachment(&api, "F1", std::path::Path::new("/nonexistent"))
            .await
            .unwrap_err();
        assert_eq!(err, "file too large: 50.0MB, max 50MB", "文言は現行の原文");
    }

    #[tokio::test]
    async fn flip_removes_ack_and_adds_robot() {
        let api = FakeChat::default();
        flip_to_received(&api, "C1", "171.002", "eyes").await;
        assert_eq!(
            api.calls(),
            vec![
                "unreact C1 171.002 eyes",
                "unreact C1 171.002 arrows_counterclockwise",
                "react C1 171.002 robot_face",
            ]
        );
    }

    #[tokio::test]
    async fn flip_swallows_slack_errors() {
        let api = FakeChat::failing();
        flip_to_received(&api, "C1", "171.002", "eyes").await; // fine as long as it runs to completion without panicking
        assert_eq!(api.calls().len(), 3, "失敗しても3手とも試みる");
    }

    #[test]
    fn fetch_formatting_is_oldest_first() {
        let msgs = vec![
            FetchedMsg {
                ts: "2.0".into(),
                user: "U2".into(),
                text: "second".into(),
                thread_ts: None,
            },
            FetchedMsg {
                ts: "1.0".into(),
                user: "U1".into(),
                text: "first".into(),
                thread_ts: None,
            },
        ];
        assert_eq!(
            FetchedMsg::render_all(&msgs),
            "[1.0] U1: first\n[2.0] U2: second"
        );
    }

    /// Long replies are sent in pieces. Two split modes (the default cuts hard at the limit).
    #[test]
    fn a_long_reply_is_split_into_slack_sized_posts() {
        assert_eq!(chunk("short", 10, false), vec!["short"]);
        // Exactly at the limit is not split
        assert_eq!(chunk("0123456789", 10, false), vec!["0123456789"]);
        assert_eq!(chunk("0123456789a", 10, false), vec!["0123456789", "a"]);
        // Japanese is split by **characters** too (splitting by bytes would break it mid-character)
        let ja = "あ".repeat(25);
        let parts = chunk(&ja, 10, false);
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0].chars().count(), 10);
        assert_eq!(parts.concat(), ja);
        // newline: look for a break before the limit, and do not carry the break's newline over
        let text = format!("{}\n\n{}", "a".repeat(60), "b".repeat(60));
        let parts = chunk(&text, 100, true);
        assert_eq!(parts[0], "a".repeat(60));
        assert_eq!(parts[1], "b".repeat(60));
        // When the break is too early (before half the limit), cut hard at the limit
        let text = format!("{}\n{}", "a".repeat(10), "b".repeat(200));
        let parts = chunk(&text, 100, true);
        assert_eq!(parts[0].chars().count(), 100);
    }

    /// A real file_share event (image only = no text) gets through with its attachment instead of being dropped.
    #[test]
    fn normalize_keeps_a_text_less_file_share() {
        let ev: SlackMessageEvent = serde_json::from_str(
            r#"{"type":"message","subtype":"file_share","ts":"171.002","channel":"D1",
                "channel_type":"im","user":"U1",
                "files":[{"id":"F1","name":"shot.png"},{"id":"F2"}]}"#,
        )
        .expect("file_share event must deserialize");
        let m = message_of(&ev)
            .expect("a message with files is answerable even without text");
        assert_eq!(m.text, "");
        assert_eq!(
            m.files
                .iter()
                .map(|f| (f.id.as_str(), f.name.as_str()))
                .collect::<Vec<_>>(),
            [("F1", "shot.png"), ("F2", "F2")],
            "name が無ければ id を表示名に使う(劣化ノート用)"
        );
        // With neither attachment nor text, it is dropped as before
        let empty: SlackMessageEvent = serde_json::from_str(
            r#"{"type":"message","ts":"171.003","channel":"D1","channel_type":"im","user":"U1"}"#,
        )
        .unwrap();
        assert!(message_of(&empty).is_none());
    }

    /// A person's reply quoting a `##` heading: Slack stores the heading as a `rich_text_header`, which the
    /// library has no model for. The event still parses, but with **no content at all** — so it must be read
    /// back, and the read-back JSON must give the text.
    #[test]
    fn a_post_with_a_heading_block_is_read_back_from_plain_json() {
        let blocks = r#"[{"type":"rich_text","block_id":"b1","elements":[
            {"type":"rich_text_header","level":2,"elements":[{"type":"text","text":"3. Remove the old hosts"}]},
            {"type":"rich_text_section","elements":[{"type":"text","text":"Not done.","style":{"bold":true}}]},
            {"type":"rich_text_list","style":"bullet","indent":0,"border":0,"elements":[
              {"type":"rich_text_section","elements":[{"type":"link","url":"https://example.com/1","text":"one"}]}]},
            {"type":"rich_text_section","elements":[{"type":"text","text":"\nIs there a thread for each?"}]}]}]"#;
        let text = "### 3. Remove the old hosts\n*Not done.*\n• <https://example.com/1|one>\nIs there a thread for each?";
        let raw = serde_json::json!({
            "type":"message","ts":"171.010","thread_ts":"171.001","channel":"C1",
            "channel_type":"channel","user":"U1","text":text,
            "blocks": serde_json::from_str::<serde_json::Value>(blocks).unwrap(),
        });
        let lost: SlackMessageEvent = serde_json::from_value(raw.clone()).unwrap();
        assert!(lost.content.is_none(), "the library loses the whole content over one heading");
        assert!(lost_content(&lost));
        assert!(message_of(&lost).is_none(), "without a read-back it is dropped");

        let mut fixed = lost;
        fixed.content = content_from_raw(&raw);
        let m = message_of(&fixed).expect("read back, the post is answerable");
        assert_eq!(m.text, text);
        assert_eq!(m.user.as_deref(), Some("U1"));
        assert_eq!(m.thread_ts.as_deref(), Some("171.001"));
    }

    /// A real post, end to end against Slack: the event as Slack sent it (a file holding one message
    /// event) loses its content in the library, is read back over the Web API, and folds into a
    /// message for the Bridge. Run by hand: `READBACK_EVENT=<file> SLACK_BOT_TOKEN=… cargo test
    /// -- --ignored read_back_a_real_post`. Reads only; posts nothing.
    #[tokio::test]
    #[ignore]
    async fn read_back_a_real_post() {
        let path = std::env::var("READBACK_EVENT").expect("READBACK_EVENT");
        let token = std::env::var("SLACK_BOT_TOKEN").expect("SLACK_BOT_TOKEN");
        let mut ev: SlackMessageEvent =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert!(lost_content(&ev), "the library should lose this post's content");
        assert!(inbound_of(SlackEventCallbackBody::Message(ev.clone())).is_none());
        let client = SlackClient::new(SlackClientHyperConnector::new().unwrap());
        let channel = ev.origin.channel.as_ref().unwrap().to_string();
        let ts = ev.origin.ts.to_string();
        let content = fetch_content(&client, &SlackApiToken::new(token.into()), &channel, &ts)
            .await
            .expect("read back");
        ev.content = Some(content);
        let m = inbound_of(SlackEventCallbackBody::Message(ev)).expect("now answerable");
        assert!(!m.is_bot);
        assert!(!m.text.trim().is_empty());
        println!("folded: ts={} thread={:?} user={:?} text_chars={}", m.ts, m.thread_ts, m.user, m.text.chars().count());
        println!("last line: {}", m.text.lines().last().unwrap_or_default());
    }

    /// A post that could not be read even after the tries goes on with the marker, and survives the
    /// gateway handing it to a machine as JSON.
    #[test]
    fn an_unreadable_post_keeps_its_marker_through_the_relay() {
        let mut lost = ev(r#"{"type":"message","ts":"1.7","thread_ts":"1.0","channel":"C1","user":"U1","text":"x",
            "blocks":[{"type":"rich_text","elements":[{"type":"rich_text_header","level":2,"elements":[]}]}]}"#);
        assert!(lost_content(&lost));
        lost.content = Some(unreadable_content());
        let relayed: SlackMessageEvent = serde_json::from_value(serde_json::to_value(&lost).unwrap()).unwrap();
        let m = message_of(&relayed).expect("handed on, marked");
        assert!(m.is_unreadable());
        assert_eq!(m.thread_ts.as_deref(), Some("1.0"));
    }

    /// Only a person's post whose content went missing is read back — not deletes, system messages or the bot.
    #[test]
    fn only_lost_human_posts_are_read_back() {
        let sys = ev(r#"{"type":"message","subtype":"channel_join","ts":"1.1","channel":"C1","user":"U1"}"#);
        assert!(!lost_content(&sys));
        let bot = ev(r#"{"type":"message","ts":"1.2","channel":"C1","user":"U1","bot_id":"B1"}"#);
        assert!(!lost_content(&bot));
        let fine = ev(r#"{"type":"message","ts":"1.3","channel":"C1","user":"U1","text":"hi"}"#);
        assert!(!lost_content(&fine));
        let deleted = ev(r#"{"type":"message","subtype":"message_deleted","ts":"1.4","channel":"C1","deleted_ts":"1.0"}"#);
        assert!(!lost_content(&deleted));
        // Files survive the read-back even when one of them cannot be read
        let raw = serde_json::json!({"ts":"1.5","files":[{"id":"F1","name":"a.png"},{"bogus":1}]});
        let c = content_from_raw(&raw).expect("a post with a file has content");
        assert_eq!(c.files.map(|f| f.len()), Some(1));
        assert!(content_from_raw(&serde_json::json!({"ts":"1.6"})).is_none());
    }

    fn ev(json: &str) -> SlackMessageEvent {
        serde_json::from_str(json).expect("event json")
    }

    /// A post pasted as rich text: Slack's placeholder as `text`, the words (the mention too) only in
    /// the blocks, link cards attached. The shape of the Owner's post that went unread.
    fn blocks_only_post(extra: serde_json::Value) -> serde_json::Value {
        let mut v = serde_json::json!({
            "type": "message", "channel": "C1", "channel_type": "channel", "user": "U_OWNER",
            "ts": "1796603411.324889", "client_msg_id": "X", "team": "T1",
            "text": rich_text::PLACEHOLDER,
            "attachments": [{"id": 1, "from_url": "https://example.com/a", "title": "A", "fallback": "A"}],
            "blocks": [{"type": "rich_text", "block_id": "b1", "elements": [
                {"type": "rich_text_section", "elements": [
                    {"type": "user", "user_id": "U_BOT"},
                    {"type": "text", "text": " translate this\n"},
                    {"type": "text", "text": "Gel stops bleeding. ["},
                    {"type": "link", "url": "https://example.com/a", "text": "1", "style": {"underline": true}},
                    {"type": "text", "text": "]\n"},
                    {"type": "text", "text": "Uses", "style": {"bold": true, "italic": false}},
                    {"type": "text", "text": "\n"}
                ]},
                {"type": "rich_text_list", "style": "bullet", "indent": 0, "border": 0, "elements": [
                    {"type": "rich_text_section", "elements": [{"type": "text", "text": "Endoscopy", "style": {"bold": true}}]},
                    {"type": "rich_text_section", "elements": []}
                ]}
            ]}]
        });
        if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
            o.extend(e.clone());
        }
        v
    }

    const BLOCKS_ONLY_WORDS: &str =
        "<@U_BOT> translate this\nGel stops bleeding. [<https://example.com/a|1>]\n*Uses*\n• *Endoscopy*\n•";

    #[test]
    fn a_post_with_only_blocks_arrives_with_their_words_and_its_mention() {
        let mut body = SlackEventCallbackBody::Message(serde_json::from_value(blocks_only_post(serde_json::json!({}))).unwrap());
        words_from_blocks(&mut body);
        let msg = inbound_of(body.clone()).expect("delivered");
        assert_eq!(msg.text, BLOCKS_ONLY_WORDS);
        assert!(crate::bridge::command::Message::new(&msg.text, Some("U_BOT")).mentions_bot());
        // The gateway forwards the event as JSON and the machine reads it back: the words go along
        let SlackEventCallbackBody::Message(e) = &body else { unreachable!() };
        let relayed = inbound_from_relay("message", &serde_json::to_value(e).unwrap()).unwrap();
        assert_eq!(relayed.text, BLOCKS_ONLY_WORDS);
        // and the gateway's own reading (routing, `brings_in_the_bot`) sees the same text
        assert_eq!(serde_json::to_value(e).unwrap()["text"], BLOCKS_ONLY_WORDS);
    }

    #[test]
    fn a_post_with_its_own_text_is_left_as_it_came() {
        let mut body = SlackEventCallbackBody::Message(
            serde_json::from_value(blocks_only_post(serde_json::json!({"text": "<@U_BOT> as typed"}))).unwrap(),
        );
        words_from_blocks(&mut body);
        assert_eq!(inbound_of(body).unwrap().text, "<@U_BOT> as typed");
    }

    #[test]
    fn a_post_with_no_words_anywhere_tells_the_agent_it_could_not_be_read() {
        let mut body = SlackEventCallbackBody::Message(
            serde_json::from_value(blocks_only_post(serde_json::json!({"blocks": [
                {"type": "actions", "block_id": "a", "elements": [{"type": "button", "action_id": "x", "text": {"type": "plain_text", "text": "Go"}}]}
            ]})))
            .unwrap(),
        );
        words_from_blocks(&mut body);
        assert_eq!(inbound_of(body).unwrap().text, rich_text::NO_WORDS);
    }

    #[test]
    fn an_unfurl_on_a_blocks_only_post_is_still_no_edit() {
        let post = blocks_only_post(serde_json::json!({}));
        let mut card_added = post.clone();
        card_added["attachments"] = serde_json::json!([]);
        let mut body = SlackEventCallbackBody::Message(
            serde_json::from_value(serde_json::json!({
                "type": "message", "subtype": "message_changed", "channel": "C1", "ts": "1796603420.000100",
                "message": post, "previous_message": card_added
            }))
            .unwrap(),
        );
        words_from_blocks(&mut body);
        assert!(inbound_of(body).is_none(), "same words before and after: not an edit");
    }

    #[test]
    fn fetch_messages_reads_a_blocks_only_post_from_its_blocks() {
        let post = blocks_only_post(serde_json::json!({}));
        assert_eq!(super::fetched_msg(&post).text, BLOCKS_ONLY_WORDS);
        // A post read back because the library could not read it gets the same words
        assert_eq!(content_from_raw(&post).unwrap().text.as_deref(), Some(BLOCKS_ONLY_WORDS));
    }

    #[test]
    fn normalizes_channel_message() {
        let m = message_of(&ev(
            r#"{"ts":"1.1","channel":"C1","channel_type":"channel","user":"U1","text":"hi"}"#,
        ))
        .expect("should normalize");
        assert_eq!(m.channel, "C1");
        assert_eq!(m.channel_kind, ChannelKind::Channel);
        assert_eq!(m.ts, "1.1");
        assert_eq!(m.thread_ts, None);
        assert_eq!(m.user.as_deref(), Some("U1"));
        assert!(!m.is_bot);
        assert_eq!(m.text, "hi");
    }

    #[test]
    fn normalizes_dm_with_thread() {
        let m = message_of(&ev(
            r#"{"ts":"2.2","thread_ts":"2.0","channel":"D1","channel_type":"im","user":"U1","text":"yo"}"#,
        ))
        .expect("should normalize");
        assert_eq!(m.channel_kind, ChannelKind::Dm);
        assert_eq!(m.thread_ts.as_deref(), Some("2.0"));
    }

    #[test]
    fn marks_bot_and_system_senders() {
        // with bot_id
        let m = message_of(&ev(
            r#"{"ts":"3.3","channel":"C1","user":"U1","bot_id":"B1","text":"echo"}"#,
        ))
        .expect("should normalize");
        assert!(m.is_bot, "bot_id present must mark is_bot");
        // unknown sender (system)
        let m = message_of(&ev(r#"{"ts":"3.4","channel":"C1","text":"joined"}"#))
            .expect("normalize");
        assert!(m.is_bot, "missing user must mark is_bot");
    }

    #[test]
    fn skips_messages_we_cannot_answer() {
        assert!(
            message_of(&ev(r#"{"ts":"4.4","channel":"C1","user":"U1"}"#)).is_none(),
            "no text"
        );
        assert!(
            message_of(&ev(r#"{"ts":"4.5","user":"U1","text":"x"}"#)).is_none(),
            "no channel"
        );
    }
}
