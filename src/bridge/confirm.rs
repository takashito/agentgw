//! An MCP server's confirmation, asked in the thread and answered from there.
//!
//! Claude Code hands it over through its `Elicitation` hook and waits for the answer; nothing is on
//! its screen meanwhile. **What a person chose is what goes back, and nothing is chosen for them.**
//! A confirmation nobody took this way (agentgw restarted while it waited, or the agent was started
//! before there was such a hook) is drawn on the screen, and goes through the screen's dialogs
//! (`offer_dialog`).

use super::{Bridge, LogCtx, ThreadKey, slack};
use crate::agent::HookEvent;
use crate::agent::confirmation::{Confirmation, Given};
use crate::bridge::turn::HumanNotice;
use crate::chat::slack::confirm::{self, Ended};
use serde_json::json;

/// How long a confirmation waits for a person before it is cancelled: a little under the hook's own
/// time, so that it ends as an answer and not as a screen nobody asked for.
const WAIT_MS: u64 = (WAIT_HOURS * 3600 - 600) * 1000;
const WAIT_HOURS: u64 = 24;

/// How much of what a tool call was given is kept, for one value and in all.
const VALUE_MAX: usize = 200;
const GIVEN_MAX: usize = 900;

/// A confirmation waiting for a person.
pub(crate) struct ConfirmPending {
    respond: tokio::sync::oneshot::Sender<serde_json::Value>,
    pub channel: String,
    pub thread_ts: String,
    pub prompt_ts: String,
    asked: Confirmation,
    deadline_ms: u64,
}

/// A call of an MCP server's tool that is running.
pub(crate) struct McpCall {
    id: String,
    name: String,
    given: String,
}

/// What a call was given, one `name: value` a line, secrets masked.
fn given_lines(input: &serde_json::Value) -> String {
    let cut = |s: &str, n: usize| if s.chars().count() > n { s.chars().take(n).collect::<String>() + "\u{2026}" } else { s.to_string() };
    let lines: Vec<String> = input
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, v)| !v.is_null())
        .map(|(k, v)| {
            let v = v.as_str().map_or_else(|| v.to_string(), str::to_string);
            let v = v.split_whitespace().collect::<Vec<_>>().join(" ");
            cut(&crate::bridge::activity::redact(&format!("{k}: {v}")), VALUE_MAX)
        })
        .collect();
    cut(&lines.join("\n"), GIVEN_MAX)
}

impl HumanNotice {
    /// An MCP server's confirmation, for the thread that asked for the work.
    pub fn confirmation(c: &Confirmation) -> Self {
        let server = c.server.replace('`', "'");
        Self {
            what: crate::t!(
                "its Claude is stopped at a confirmation from \u{201c}{server}\u{201d}",
                "Claude が使っている「{server}」から確認が来て、Claude が止まっています"
            ),
            todo: crate::t!("To let it go on, open it and answer there.", "進めるには、開いて、そこで答えてください。"),
            always: false,
        }
    }
}

impl Bridge {
    /// Follows the calls of MCP tools, so that a confirmation can say which one it is about: the
    /// hook that carries it does not.
    pub(super) fn note_mcp_call(&mut self, key: &ThreadKey, id: &str, name: &str, input: &serde_json::Value, running: bool) {
        if !name.starts_with("mcp__") {
            return;
        }
        let calls = self.mcp_calls.entry(key.clone()).or_default();
        calls.retain(|c| c.id != id);
        if running {
            calls.push(McpCall { id: id.to_string(), name: name.to_string(), given: given_lines(input) });
        } else if calls.is_empty() {
            self.mcp_calls.remove(key);
        }
    }

    /// The call a confirmation of `server` came up in. `None` when several of its tools are running:
    /// naming the wrong one would have a person allow something else.
    fn call_asking(&self, key: &ThreadKey, server: &str) -> Option<(String, String)> {
        let plain: String = server.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
        let prefix = format!("mcp__{plain}__");
        let mut of = self.mcp_calls.get(key)?.iter().filter_map(|c| Some((c.name.strip_prefix(&prefix)?, &c.given)));
        let (tool, given) = of.next()?;
        of.next().is_none().then(|| (tool.to_string(), given.clone()))
    }

    /// The `Elicitation` hook: ask in the thread, and keep the hook waiting for the answer.
    pub(super) async fn on_confirm(&mut self, ev: &mut HookEvent, key: Option<&ThreadKey>, ctx: &LogCtx) {
        let Some(respond) = ev.respond.take() else { return };
        let mut c = Confirmation::from_hook(&ev.payload);
        let Some((channel, Some(thread_ts))) = key.map(|k| k.split()) else {
            ctx.info("bridge", "confirm: no thread for this session; standing aside");
            let _ = respond.send(json!({}));
            return;
        };
        let key = ThreadKey::new(&channel, &thread_ts);
        // A scheduled run with no Slack thread: nobody can answer
        if crate::chat::is_quiet(&channel) {
            let _ = respond.send(Confirmation::output("decline", None));
            ctx.info("bridge", "confirm in a quiet scheduled run — declined, the run is stopped");
            self.end_quiet_run(&key, Some(crate::chat::SCHEDULED_PERMISSION), ctx).await;
            return;
        }
        // Posted under a root that is gone it would land in the channel itself
        if !channel.starts_with('D') && self.deps.slack.thread_root_gone(&channel, &thread_ts).await {
            ctx.info("bridge", "confirm: the thread is gone — cancelled");
            let _ = respond.send(Confirmation::output("cancel", None));
            return;
        }
        c.call = self.call_asking(&key, &c.server);
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let req_id = format!("c{:x}-{n}", self.deps.clock.now_ms());
        let prompt_ts = match self.deps.slack.post_confirmation(&channel, &thread_ts, &req_id, &c).await {
            Ok(ts) => ts,
            Err(e) => {
                // Left to Claude Code's screen, which the screen's watch offers here in its own way
                ctx.error("bridge", &format!("confirm: could not post the form: {e}"));
                let _ = respond.send(json!({}));
                return;
            }
        };
        ctx.info(
            "bridge",
            &format!("confirm reqId={req_id} server={} fields={} -> posted, awaiting an answer", c.server, c.fields.len()),
        );
        self.remember_confirm(&thread_ts, &prompt_ts);
        self.confirm_to_gateway(&req_id, &channel, &thread_ts, &prompt_ts, &c);
        self.confirm_pending.insert(
            req_id,
            ConfirmPending {
                respond,
                channel,
                thread_ts,
                prompt_ts,
                asked: c,
                deadline_ms: self.deps.clock.now_ms() + WAIT_MS,
            },
        );
        self.suspend_stall_for_perm(&key);
    }

    /// In an asked thread, whoever asked hears of it: one list to pick from goes up as a choice the
    /// Owner makes with buttons, anything else as a link to the form.
    fn confirm_to_gateway(&mut self, req_id: &str, channel: &str, thread_ts: &str, prompt_ts: &str, c: &Confirmation) {
        if !self.is_asked(thread_ts) {
            return;
        }
        let Some(choices) = c.sole_choice() else {
            self.needs_human(channel, thread_ts, prompt_ts, false, HumanNotice::confirmation(c));
            return;
        };
        let mut screen = vec![crate::bridge::turn::notice_snippet(&c.message), c.fields[0].title.clone()];
        if let Some((tool, given)) = &c.call {
            screen.push(tool.clone());
            screen.extend(given.lines().map(str::to_string));
        }
        let input = json!({
            "rows": choices.iter().map(|c| c.title.clone()).collect::<Vec<_>>(),
            "screen": screen,
            "waits_hours": WAIT_HOURS,
        });
        let shown = crate::bridge::turn::notice_snippet(&format!("{}\u{201c}{}\u{201d}{}", crate::agent::FORM_TITLE, c.server, crate::agent::FORM_TITLE_END));
        self.send_perm_ask(req_id, channel, thread_ts, prompt_ts, "", &input, HumanNotice::confirmation(c), true, "", shown);
    }

    /// A button under the form. `false` = the click is not about a confirmation.
    pub(super) async fn on_confirm_click(&mut self, click: &slack::PermClick) -> bool {
        let Some(p) = self.confirm_pending.get(&click.req_id) else { return false };
        let ctx = LogCtx { session_id: None, thread_key: Some(ThreadKey::new(&p.channel, &p.thread_ts)) };
        let (channel, thread_ts) = (p.channel.clone(), p.thread_ts.clone());
        // One press on an answer is that answer; otherwise it is what the form holds
        let pressed = click.action.strip_prefix(confirm::PICK).and_then(|i| i.parse::<usize>().ok());
        let given = match pressed {
            Some(i) => vec![Given::Picks(vec![i])],
            None => confirm::given(&p.asked, &click.state),
        };
        let action = if pressed.is_some() { confirm::SUBMIT } else { click.action.as_str() };
        let (output, end, outcome) = match action {
            confirm::SUBMIT if !p.asked.unreadable => match p.asked.answer(&given) {
                Ok(content) => {
                    let picked = match (p.asked.sole_choice(), given.first()) {
                        (Some(c), Some(Given::Picks(i))) => i.first().and_then(|i| c.get(*i)).map(|c| format!("picked:{}", c.title)),
                        _ => None,
                    };
                    let content = p.asked.url.is_none().then_some(content);
                    (Confirmation::output("accept", content), Ended::Accepted(&given, &click.by), picked.unwrap_or_else(|| "allow".into()))
                }
                Err((i, why)) => {
                    let title = confirm::heading(&p.asked, i);
                    let text = crate::t!(
                        "\u{26a0}\u{fe0f} Not sent yet. \u{201c}{title}\u{201d}: {why}. Fill it in and press Submit again.",
                        "\u{26a0}\u{fe0f} まだ送っていません。「{title}」: {why}。直してから、もう一度「送信」を押してください。"
                    );
                    if let Err(e) = self.deps.slack.post_markdown(&channel, &text, Some(&thread_ts)).await {
                        ctx.debug("bridge", &format!("confirm: the notice failed: {e}"));
                    }
                    return true;
                }
            },
            confirm::DECLINE => (Confirmation::output("decline", None), Ended::Declined(&click.by), "deny".to_string()),
            confirm::CANCEL => (Confirmation::output("cancel", None), Ended::Cancelled(&click.by), "deny".to_string()),
            _ => return true,
        };
        // What was chosen is the person's; the log keeps only that they answered
        ctx.info("bridge", &format!("confirm reqId={} -> {action} (by {})", click.req_id, click.by));
        let _ = self.finish_confirm(&click.req_id, output, end, &ctx).await;
        self.close_lead_conf(&thread_ts, &click.by, &outcome);
        true
    }

    /// The Owner's pick on the gateway's notice. `None` = no confirmation with this id waits here.
    pub(super) async fn pick_confirm(&mut self, conf_id: &str, pick: &str, by: &str) -> Option<Result<String, String>> {
        let p = self.confirm_pending.get(conf_id)?;
        let at = p.asked.sole_choice().and_then(|c| c.iter().position(|c| c.title.trim() == pick.trim()));
        let given = [at.map_or(Given::Nothing, |i| Given::Picks(vec![i]))];
        let Ok(content) = p.asked.answer(&given) else {
            return Some(Err("that choice is not on the confirmation".into()));
        };
        let thread_ts = p.thread_ts.clone();
        let ctx = LogCtx { session_id: None, thread_key: Some(ThreadKey::new(&p.channel, &thread_ts)) };
        let sent = self.finish_confirm(conf_id, Confirmation::output("accept", Some(content)), Ended::Accepted(&given, by), &ctx).await;
        self.drop_lead_conf(&thread_ts);
        Some(sent.map(|()| format!("answered \u{201c}{pick}\u{201d}")))
    }

    /// Hands the answer to Claude Code and rewrites the post with how it ended. Errs when Claude Code
    /// was no longer waiting for it — and the post says that instead.
    async fn finish_confirm(&mut self, req_id: &str, output: serde_json::Value, end: Ended<'_>, ctx: &LogCtx) -> Result<(), String> {
        let Some(p) = self.confirm_pending.remove(req_id) else { return Ok(()) };
        let sent = p.respond.send(output).map_err(|_| "Claude Code was no longer waiting for it; it has moved on".to_string());
        let end = if sent.is_ok() { end } else { Ended::Over(no_longer_waits()) };
        self.close_confirm_post(&p.channel, &p.thread_ts, &p.prompt_ts, &p.asked, &end, ctx).await;
        self.resume_stall_after_perm(&ThreadKey::new(&p.channel, &p.thread_ts), sent.is_ok());
        sent
    }

    async fn close_confirm_post(&mut self, channel: &str, thread_ts: &str, prompt_ts: &str, asked: &Confirmation, end: &Ended<'_>, ctx: &LogCtx) {
        self.forget_confirm(thread_ts, prompt_ts);
        let text = confirm::confirmation_done(asked, end);
        if let Err(e) = self.deps.slack.update_markdown(channel, prompt_ts, &text).await {
            ctx.debug("bridge", &format!("confirm: the post could not be rewritten: {e}"));
        }
    }

    /// Closes the confirmations nobody waits for any more (the work was stopped, or the tool gave
    /// up), and cancels the ones left unanswered for a day.
    pub(super) async fn sweep_confirms(&mut self) {
        let now = self.deps.clock.now_ms();
        let over: Vec<(String, bool)> =
            self.confirm_pending.iter().filter(|(_, p)| p.respond.is_closed() || now >= p.deadline_ms).map(|(id, p)| (id.clone(), p.respond.is_closed())).collect();
        for (id, gone) in over {
            let hours = WAIT_HOURS;
            let why = |gone: bool| {
                if gone {
                    no_longer_waits()
                } else {
                    crate::t!(
                        "Nobody answered this for {hours} hours, so it was cancelled. Nothing was allowed. If it is still needed, ask Claude again.",
                        "{hours}時間だれも答えなかったので、取り消しました。何も許可していません。まだ必要なら、もう一度 Claude に頼んでください。"
                    )
                }
            };
            self.end_confirm(&id, if gone { "moved_on" } else { "deny" }, || why(gone)).await;
        }
    }

    /// The agent of this thread was stopped: its confirmations are over.
    pub(super) async fn stop_confirms(&mut self, thread_ts: &str) {
        let ids: Vec<String> = self.confirm_pending.iter().filter(|(_, p)| p.thread_ts == thread_ts).map(|(id, _)| id.clone()).collect();
        for id in ids {
            self.end_confirm(&id, "stopped", || {
                crate::t!("This Claude was stopped, so this can no longer be answered.", "この Claude は止まったので、この確認にはもう答えられません。")
            })
            .await;
        }
    }

    async fn end_confirm(&mut self, req_id: &str, outcome: &str, why: impl FnOnce() -> String) {
        let Some(p) = self.confirm_pending.get(req_id) else { return };
        let (channel, thread_ts) = (p.channel.clone(), p.thread_ts.clone());
        let ctx = LogCtx { session_id: None, thread_key: Some(ThreadKey::new(&channel, &thread_ts)) };
        ctx.info("bridge", &format!("confirm reqId={req_id} over: {outcome}"));
        let close = async {
            let _ = self.finish_confirm(req_id, Confirmation::output("cancel", None), Ended::Over(why()), &ctx).await;
        };
        crate::bridge::thread_lang::scoped(&channel, &thread_ts, close).await;
        if self.lead_confs.get(&thread_ts).is_some_and(|c| c.id == req_id) {
            self.close_lead_conf(&thread_ts, "", outcome);
        }
    }

    /// Writes down a posted form, so that the next start can say it no longer works.
    fn remember_confirm(&mut self, thread_ts: &str, prompt_ts: &str) {
        if let Some(e) = self.threads.entries.get_mut(thread_ts) {
            e.confirm_prompts.push(prompt_ts.to_string());
            self.save_confirms();
        }
    }

    pub(super) fn forget_confirm(&mut self, thread_ts: &str, prompt_ts: &str) {
        if let Some(e) = self.threads.entries.get_mut(thread_ts)
            && e.confirm_prompts.iter().any(|t| t == prompt_ts)
        {
            e.confirm_prompts.retain(|t| t != prompt_ts);
            self.save_confirms();
        }
    }

    fn save_confirms(&self) {
        if let Err(e) = self.threads.save() {
            LogCtx::default().error("bridge", &format!("threads.json save failed: {e}"));
        }
    }
}

fn no_longer_waits() -> String {
    crate::t!(
        "Claude no longer waits for this answer: it was stopped, or went on without it. Nothing was sent.",
        "Claude はもうこの答えを待っていません(止められたか、先に進みました)。答えは送っていません。"
    )
}
