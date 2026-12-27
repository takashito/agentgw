//! Commands aimed at the thread's agent: stop / exit / resume / context / usage / compact /
//! model / effort / mode, and signing in and out (login / logout).
//!
//! The one place allowed to implement methods on agent types (`ContextReport`,
//! `CompactProgress`, `UsageRow`): how they look in Slack is this file's concern.

use super::CmdFx;
use crate::agent::SpawnOutcome;
use crate::agent::Window;
use crate::agent::Agent;
use crate::agent::{
    CompactOutcome, CompactProgress, ContextCategory, ContextReport, LoginOutcome, ProbeErr,
    SessionId, UsageRow,
};
use crate::bridge::turn::Reason;
use crate::chat::InboundMsg;
use crate::log::LogCtx;
use crate::chat::ThreadKey;
use crate::clock::WallClock;
use crate::bridge::turn::UsageProjection;
use crate::bridge::{Bridge, Host};
use tokio::sync::mpsc;

/// Sign-in polling (per the constants). The URL normally appears within 1–3 seconds.
const LOGIN_POLL: std::time::Duration = std::time::Duration::from_secs(1);

const URL_POLL_MAX: u32 = 20;

/// Seconds to wait for the verdict on a pasted code. 30 was too short to tell a slow exchange from a
/// stuck one: two sign-ins on a Windows machine ran out with neither a success nor an error on screen.
const CODE_POLL_MAX: u32 = 90;
/// Longest wait for `claude auth logout`.
const LOGOUT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The sign-in screen's last lines for the failure reply, with the pasted code (and its `#state`)
/// masked: the code is single-use, but it has no business sitting in a channel.
/// A named account signed in (T2). For `default` there is nothing more to do, so the second
/// sentence is left out.
/// The sign-in link posted in the thread (T1). `name` = the account, when `login` named one or
/// signs in `default`'s own folder.
pub(in crate::bridge) fn login_url_text(machine: &str, name: Option<&str>, url: &str) -> String {
    match name {
        Some(name) => crate::t!(
            "🔐 Signing in to the account `{name}` on {machine}. Open this link in your browser and sign in to Claude, then paste the code it shows as your *next message* in this thread (here, not in Claude Code, whatever the page says):\n{url}",
            "🔐 {machine} のアカウント `{name}` にサインインします。このリンクをブラウザで開いて Claude にサインインし、表示されたコードを、このスレッドの *次のメッセージ* として貼ってください(ページに「Claude Code に貼る」とあっても、貼るのはここです):\n{url}"
        ),
        None => crate::t!(
            "🔐 Open this link in your browser and sign in to Claude, then paste the code it shows as your *next message* in this thread (here, not in Claude Code, whatever the page says):\n{url}",
            "🔐 このリンクをブラウザで開いて Claude にサインインし、表示されたコードを、このスレッドの *次のメッセージ* として貼ってください(ページに「Claude Code に貼る」とあっても、貼るのはここです):\n{url}"
        ),
    }
}

pub(in crate::bridge) fn signed_in_text(machine: &str, name: &str, email: &str) -> String {
    let (who, who_ja) = if email.is_empty() { (String::new(), String::new()) } else { (format!(" as {email}"), format!(" {email} で")) };
    if name == crate::accounts::DEFAULT {
        crate::t!(
            "Signed in to the account `{name}` on {machine}{who}. New conversations in channels that haven't chosen another account use it.",
            "{machine} のアカウント `{name}` に{who_ja}サインインしました。ほかのアカウントを選んでいないチャンネルの新しい会話は、これで動きます。"
        )
    } else {
        crate::t!(
            "Signed in to the account `{name}` on {machine}{who}. To use it in a channel, send `account {name}` there.",
            "{machine} のアカウント `{name}` に{who_ja}サインインしました。チャンネルで使うには、そのチャンネルで `account {name}` と送ってください。"
        )
    }
}

fn login_screen_report(screen: &str, code: &str) -> String {
    let mut text = screen.to_string();
    for secret in [code, code.split('#').next().unwrap_or("")] {
        if secret.len() >= 8 {
            text = text.replace(secret, "***");
        }
    }
    // What came after the code was pasted is the reason; the shell around it says nothing
    let lines: Vec<&str> = text.lines().collect();
    let after = lines.iter().rposition(|l| l.contains("Paste code")).map_or(0, |i| i + 1);
    let shell = |l: &str| l.trim_end().ends_with('$') || l.contains("$ claude ");
    let reason: Vec<&str> = lines[after..].iter().copied().filter(|l| !l.trim().is_empty() && !shell(l)).collect();
    let text = if reason.is_empty() { text } else { reason.join("\n") };
    text.replace("```", "'''")
}

/// The reply when no sign-in link could be shown: why (the session would not start, or no link
/// appeared — with what the screen said instead), and what to do next, including the way round
/// agentgw when the retry fails the same way (a Claude Code whose sign-in screen it cannot read).
/// `command` signs in by hand on that machine, whole (its path and the account's folder included).
fn login_not_started_reply(start_error: Option<&str>, screen: &str, machine: &str, had_owner: bool, account: Option<&str>, command: &str) -> String {
    let why = match start_error {
        Some(e) => crate::t!(
            "Couldn't start the sign-in: the sign-in session on *{machine}* would not open ({e}).",
            "サインインを始められませんでした: *{machine}* でサインインの画面を開けませんでした({e})。"
        ),
        None => crate::t!(
            "Couldn't start the sign-in: no sign-in link appeared on *{machine}* within {URL_POLL_MAX} seconds.",
            "サインインを始められませんでした: *{machine}* で {URL_POLL_MAX} 秒たってもサインインのリンクが出ませんでした。"
        ),
    };
    let again = sign_in_again(had_owner, account);
    let login = login_words(account);
    let (shell, shell_ja) = if cfg!(windows) { (" in PowerShell", "の PowerShell ") } else { ("", "") };
    let next = match had_owner {
        true => crate::t!(
            "{again}\nIf it fails the same way, sign in on *{machine}* itself: run this there{shell}, then send `{login}` here.\n```\n{command}\n```",
            "{again}\n同じように失敗するときは、 *{machine}* {shell_ja}で次を実行してサインインし、そのあとここに `{login}` と送ってください。\n```\n{command}\n```"
        ),
        // The first time, the usual reason is that Claude Code isn't there at all
        false => crate::t!(
            "Check that Claude Code is installed on *{machine}*: `claude --version` there prints a version. If it doesn't, install Claude Code (https://claude.com/claude-code) and run the agentgw installer again. {again}",
            "*{machine}* に Claude Code が入っているかを確かめてください(そこで `claude --version` を実行すると版が出ます)。出なければ、Claude Code(https://claude.com/claude-code)を入れてから、agentgw のインストールをもう一度実行してください。{again}"
        ),
    };
    if start_error.is_some() || screen.is_empty() {
        format!("{why}\n{next}")
    } else {
        format!(
            "{why}\n{}\n```\n{screen}\n```\n{next}",
            crate::t!("The sign-in screen said:", "サインインの画面の表示:")
        )
    }
}

/// The sign-in code in a message, if there is one: `code#state`, one long word. Outside the thread
/// that asked for it, only a message that is nothing else counts. In that thread the code may have
/// words around it, or have lost its second half (the sign-in then says it is wrong).
fn pasted_code(text: &str, in_its_thread: bool) -> Option<&str> {
    let is_code = |w: &str| w.len() >= 20 && w.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.~#".contains(&b));
    let mut words = text.split_whitespace();
    if in_its_thread {
        return words.find(|w| is_code(w));
    }
    let only = words.next().filter(|w| is_code(w) && w.contains('#'))?;
    words.next().is_none().then_some(only)
}

/// Signs the account in `folder` out. `Err` is why it did not work. A command that failed although
/// nothing is signed in any more did its job.
pub(in crate::bridge) async fn sign_out(agent: &dyn crate::agent::Agent, folder: Option<String>) -> Result<(), String> {
    let why = match tokio::time::timeout(LOGOUT_TIMEOUT, agent.logout_as(folder.clone())).await {
        Ok(Ok(())) => return Ok(()),
        Ok(Err(ProbeErr::Failed(status))) => format!("claude auth logout: exit {status}"),
        Ok(Err(ProbeErr::Errored(e))) => format!("claude auth logout: {e}"),
        Err(_) => format!("claude auth logout: no answer in {}s", LOGOUT_TIMEOUT.as_secs()),
    };
    match agent.auth_status(folder).await {
        Some(a) if !a.logged_in => Ok(()),
        _ => Err(why),
    }
}

/// The reply when `logout` did not work: nothing changed, why, and what to do next. `command` signs
/// out by hand on that machine.
pub(in crate::bridge) fn not_signed_out_text(machine: &str, account: Option<&str>, why: &str, command: &str) -> String {
    // Named, because a bare `logout` is about the channel's account, which may be another one
    let logout = format!("logout {}", account.unwrap_or(crate::accounts::DEFAULT));
    let (what, what_ja) = match account {
        Some(name) => (format!("`{name}`"), format!("`{name}` を")),
        None => ("Claude Code".to_string(), "Claude Code から".to_string()),
    };
    let (shell, shell_ja) = if cfg!(windows) { (" in PowerShell", "の PowerShell ") } else { ("", "") };
    crate::t!(
        "Couldn't sign {what} out on *{machine}* ({why}). Its conversations keep running.\nSend `{logout}` to try again. If it fails the same way, run this on *{machine}* itself{shell}, then send `{logout}` here.\n```\n{command}\n```",
        "*{machine}* の {what_ja}サインアウトできませんでした({why})。会話は止めていません。\n`{logout}` と送ってやり直してください。同じように失敗するときは、 *{machine}* {shell_ja}で次を実行し、そのあとここに `{logout}` と送ってください。\n```\n{command}\n```"
    )
}

/// Said in the thread of a sign-in that a new `login` elsewhere in the channel took the place of.
pub(in crate::bridge) fn login_replaced_text(account: Option<&str>) -> String {
    let who = account.unwrap_or(crate::accounts::DEFAULT);
    let login = login_words(account);
    crate::t!(
        "This sign-in to `{who}` was stopped, because a new `login` was started in another thread of this channel. If a link was shown here, it no longer works. To sign in to `{who}`, send `{login}` again.",
        "同じチャンネルの別のスレッドで新しい `login` を始めたので、この `{who}` のサインインは終わりにしました。ここにリンクが出ていても、もう使えません。 `{who}` にサインインするには、もう一度 `{login}` と送ってください。"
    )
}

/// Said in the thread of a sign-in to `account` that another channel finished first.
pub(in crate::bridge) fn signed_in_elsewhere_text(account: Option<&str>) -> String {
    let who = account.unwrap_or(crate::accounts::DEFAULT);
    crate::t!(
        "`{who}` is signed in now, from another channel, so this sign-in was stopped. You don't need its link any more.",
        "`{who}` は、別のチャンネルでサインインが済みました。このサインインは終わりにしたので、リンクを開く必要はありません。"
    )
}

/// What to send to sign in to `account`. The name is there because a bare `login` means the
/// channel's account, which may be another one.
fn login_words(account: Option<&str>) -> String {
    account.map_or_else(|| "login".to_string(), |name| format!("login {name}"))
}

/// How to start the sign-in over. Before there is an Owner, `login` only asks for the setup code, so the
/// code itself is what to send.
fn sign_in_again(had_owner: bool, account: Option<&str>) -> String {
    let login = login_words(account);
    match had_owner {
        true => crate::t!("Send `{login}` to try again.", "`{login}` と送ってやり直してください。"),
        false => crate::t!("Send the setup code again to get a new link.", "セットアップコードをもう一度送ると、新しいリンクが出ます。"),
    }
}

/// The first words to a new Owner: that it worked, and what to do with the bot now.
/// `bot` = how to address it in a channel.
fn owner_welcome(bot: &str) -> String {
    crate::t!(
        "✅ Signed in. You are now the owner of this bot.\n\n\
         *Try it now:* send me a new direct message, for example `What is in the home folder?` Claude answers in its thread.\n\n\
         *Next:*\n\
         • Work on a project: create a Slack channel for it, add me to it, and write {bot} `route ~/path/to/project` there. New threads in that channel then work in that folder. In a channel, start each new request with {bot}.\n\
         • See every command: send `help`",
        "✅ サインインしました。あなたがこのボットの Owner です。\n\n\
         *まず試す:* DM で新しいメッセージを送ってください。例: `ホームフォルダには何がある?` Claude がそのスレッドで答えます。\n\n\
         *次にすること:*\n\
         • プロジェクトで使う: Slack にそのプロジェクトのチャンネルを作り、このボットを追加して、そこに {bot} `route ~/プロジェクトのフォルダ` と書きます。以後、そのチャンネルの新しいスレッドは、そのフォルダで動きます。チャンネルで新しく頼む時は、最初に {bot} と付けてください。\n\
         • コマンドの一覧を見る: `help` と送る"
    )
}

/// The one line returned to a thread with no session (shared by all commands).
fn no_session() -> String {
    crate::t!(
        "This thread has no agent running. Send a message to start one.",
        "このスレッドには、動いているエージェントがありません。メッセージを送ると始まります。"
    )
}

impl Bridge {
    pub(in crate::bridge) fn user_stop(&mut self, msg: &InboundMsg, key: &ThreadKey, root_ts: &str, ctx: &LogCtx) {
        let sid = self.threads.get(root_ts).and_then(|e| e.agent_id.clone());
        let pending = self.ledger.pending(key);
        let name = sid
            .as_deref()
            .map(|s| SessionId::from(s).window_name())
            .unwrap_or_default();
        let window_id = sid
            .as_deref()
            .and_then(|s| self.workers.warm(s))
            .and_then(|h| h.window_id.clone());
        // Short-circuit in order — a stop with nothing unanswered doesn't go poke tmux
        // **A turn still under way counts too**, with nothing unanswered: an agent that already replied
        // and then stuck in a tool is what the Owner is told to `stop` (`owner_thread_waits`)
        let in_turn = self.activity.lock().is_ok_and(|b| b.busy(key));
        let running = sid.is_some()
            && (!pending.is_empty() || in_turn)
            && self.deps.agent.pid_of(window_id.as_deref(), &name).is_some();
        let alive = sid.is_some() && self.deps.agent.pid_of(window_id.as_deref(), &name).is_some();
        let target = Window::of(window_id.as_deref().unwrap_or(&name));
        // **Nothing unanswered, but a message that never got in is stuck on the screen**: the
        // thread was told to write `stop` for it (`warn_unreceived`), so this is the key for it
        if !running && alive {
            if self.deps.agent.input_left(&target) {
                let emptied = self.deps.agent.clear_input(&target);
                ctx.info("bridge", &format!("user stop: unsent text in {target}'s input box — emptied={emptied}"));
                self.post(
                    &msg.channel,
                    root_ts,
                    if emptied {
                        crate::t!(
                            "Emptied Claude's input box. Send your message again.",
                            "Claude の入力欄を空にしました。メッセージをもう一度送ってください。"
                        )
                    } else {
                        crate::t!(
                            "Couldn't empty Claude's input box. Someone has to clear it on the machine's screen.",
                            "Claude の入力欄を空にできませんでした。マシンの画面で消す必要があります。"
                        )
                    },
                    key,
                );
                return;
            }
            if self.deps.agent.covered(&target) {
                match self.deps.agent.interrupt(&target) {
                    Ok(()) => ctx.info("bridge", &format!("user stop: a screen covered {target} — sent ESC")),
                    Err(e) => ctx.error("bridge", &format!("user stop: ESC to {target} failed: {e}")),
                }
                self.post(
                    &msg.channel,
                    root_ts,
                    crate::t!(
                        "Pressed Esc on Claude's screen to close what covered it. Send your message again.",
                        "Claude の画面で Esc を押して、上に出ていた画面を閉じました。メッセージをもう一度送ってください。"
                    ),
                    key,
                );
                return;
            }
        }
        let Some(sid) = sid.as_deref().filter(|_| running) else {
            ctx.info(
                "bridge",
                &format!(
                    "user stop: key={key} nothing running (session={} pending={}) — no ESC",
                    sid.as_deref().unwrap_or("none"),
                    pending.len()
                ),
            );
            ctx.info(
                "bridge",
                &format!(
                    "slack-events: user stop → nothing running for {}:{root_ts}",
                    msg.channel
                ),
            );
            self.post(
                &msg.channel,
                root_ts,
                crate::t!("Nothing is running right now.", "いま止めるものはありません。"),
                key,
            );
            return;
        };
        // An agent in another channel waiting on this turn hears that a person stopped it
        self.tell_asker(key, "stopped", String::new());
        // Drop the ledger **first** — otherwise the turn cut by ESC ends still holding an unanswered message,
        // and the stop hook fires an "awaiting reply" re-prompt
        self.ledger.disposed(key, &pending);
        match self.deps.agent.interrupt(&target) {
            Ok(()) => ctx.info(
                "bridge",
                &format!(
                    "user stop: sent ESC to worker window {target} (session {sid}) key={key}, \
                     disposed pending=[{}]",
                    pending.join(",")
                ),
            ),
            Err(e) => ctx.error("bridge", &format!("user stop: ESC to {target} failed: {e}")),
        }
        // **Escape leaves the input box as it is** (measured 2026-12-20): a message that never went
        // in would sit there, and the next one would be typed in behind it
        if self.deps.agent.input_left(&target) {
            let emptied = self.deps.agent.clear_input(&target);
            ctx.info("bridge", &format!("user stop: unsent text left in {target}'s input box — emptied={emptied}"));
        }
        self.sticky.on_interrupted(key);
        ctx.info(
            "bridge",
            &format!(
                "slack-events: user stop → interrupted running turn for {}:{root_ts}",
                msg.channel
            ),
        );
    }

    /// `exit` / `bye` / `done`. What ends is
    /// **the agent, not the thread** — the threads.json entry stays, so the next message
    /// continues the same session with `--resume`. A running turn is waited for, not cut (unlike stop):
    /// so the farewell lands **below** the agent's last reply. Only `done` marks the thread finished.
    pub(in crate::bridge) async fn user_exit(&mut self, msg: &InboundMsg, key: &ThreadKey, root_ts: &str, done: bool, more: Option<String>, ctx: &LogCtx) {
        // `more`: the issue stays open, or could not be checked (`done_check`)
        let line = std::iter::once(exit_line(done)).chain(more).collect::<Vec<_>>().join("\n");
        let how = if done { "done" } else { "exit" };
        self.end_agent(&msg.channel, key, root_ts, ctx, Some(how), Some(line), done).await;
    }

    /// Whether this thread has an agent process alive right now.
    pub(in crate::bridge) fn agent_running(&self, root_ts: &str) -> bool {
        let Some(sid) = self.threads.get(root_ts).and_then(|e| e.agent_id.clone()) else {
            return false;
        };
        let name = SessionId::from(sid.as_str()).window_name();
        let window_id = self.workers.warm(&sid).and_then(|h| h.window_id.clone());
        self.deps.agent.pid_of(window_id.as_deref(), &name).is_some()
    }

    /// The agent ends its own session (`end_session`), after the turn it is in. Like `exit`, the
    /// thread stays and the next message resumes it; `done` marks the thread finished.
    pub(in crate::bridge) async fn agent_exit(&mut self, channel: &str, key: &ThreadKey, root_ts: &str, done: bool, ctx: &LogCtx) {
        // The same words as `done` / `exit`: what happened to the thread, not who did it — in the thread's
        // language (a tool call names no thread, so the loop could not set it)
        let line = crate::i18n::with(crate::bridge::thread_lang::current(channel, root_ts), || exit_line(done));
        self.end_agent(channel, key, root_ts, ctx, Some("end_session"), Some(line), done).await;
    }

    /// What `exit` does, also used when the agent that asked this thread ends it (`end_ask`). Then
    /// `tell` is None: the gateway has ended the exchange already, and the asker is the one who
    /// ended it, so nothing goes back. Otherwise it names what ended it (`exit` / `done` /
    /// `end_session`), which the gateway quotes when it lists the requests closed with the thread. `line` is what the thread is told (None: said already);
    /// `done` puts ✅ on the thread's first post.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::bridge) async fn end_agent(
        &mut self,
        channel: &str,
        key: &ThreadKey,
        root_ts: &str,
        ctx: &LogCtx,
        tell: Option<&str>,
        line: Option<String>,
        done: bool,
    ) {
        // However it ends, an earlier `done` is settled
        self.set_done_check(root_ts, None, ctx);
        // The Owner's To-dos from this thread are done when the thread is (`done`). A plain `exit` only
        // stops the agent — the next message resumes it, e.g. to load a new tool list after a deploy
        if done {
            self.owner_todo_thread_ended(channel, root_ts);
        }
        let farewell = Some(crate::bridge::worker::Farewell {
            channel: channel.to_string(),
            thread_ts: root_ts.to_string(),
            line,
            done,
            // The gateway posts it with the threads that closed with this one, as one post
            via_gateway: tell.is_some() && self.ask_gateway.is_some(),
        });
        // An exchange between agents through this thread ends here, whichever end it is
        if let Some(how) = tell {
            self.tell_asker(key, "exited", if how == "end_session" { how.to_string() } else { String::new() });
            if let Some(up) = &self.ask_gateway {
                let _ = up.send(crate::bridge::gateway::link::LinkFrame::AskEnded {
                    channel: channel.to_string(),
                    thread_ts: root_ts.to_string(),
                    how: how.to_string(),
                    done,
                });
            }
        } else {
            // Nothing is owed any more: the request was answered, or the asker gave up on it
            let waiting = self.ledger.from_agent_ids(key);
            self.ledger.disposed(key, &waiting);
            if self.threads.get(root_ts).is_some_and(|e| !e.ask_owed.is_empty()) {
                self.set_owed(root_ts, Vec::new());
            }
        }
        let sid = self.threads.get(root_ts).and_then(|e| e.agent_id.clone());
        let name = sid
            .as_deref()
            .map(|s| SessionId::from(s).window_name())
            .unwrap_or_default();
        let window_id = sid
            .as_deref()
            .and_then(|s| self.workers.warm(s))
            .and_then(|h| h.window_id.clone());
        // Short-circuit — an exit on a thread with no session doesn't go poke tmux
        let live = sid.is_some() && self.deps.agent.pid_of(window_id.as_deref(), &name).is_some();
        // An exit with no agent still says goodbye.
        // There is nothing to wait for, so clean up on the spot instead of scheduling it
        let Some(sid) = sid.filter(|_| live) else {
            self.terminate(key, None, farewell).await;
            return;
        };
        self.push_drain(key, sid, farewell, None, ctx); // exit posts a farewell, so no shimmer is needed
    }

    /// `resume`. Posts the one line that continues the session in a local terminal,
    /// and **really hands the line over** — if the agent is alive it ends after the same drain as exit
    /// (no farewell; the report already says it is ending).
    pub(super) fn user_resume(&mut self, msg: &InboundMsg, key: &ThreadKey, root_ts: &str, ctx: &LogCtx) {
        let entry = self.threads.get(root_ts).cloned().unwrap_or_default();
        // **Never issue** a session ID — an id handed to a thread that never ran just fails in the terminal
        let Some(sid) = entry.agent_id.filter(|s| !s.is_empty()) else {
            ctx.info(
                "bridge",
                &format!("resume: no bound session for thread tts={root_ts} — nothing to resume"),
            );
            let none = ResumeInfo {
                session_id: None,
                cwd: None,
                transcript_missing: false,
                worker_running: false,
            };
            self.post(&msg.channel, root_ts, none.render(self.deps.agent.as_ref()), key);
            return;
        };
        // Where the history lives: the path the hook brought wins (an agent that entered a worktree moves
        // to another project along with its transcript — the recorded repo_path can't be trusted.)
        let remembered = self
            .workers
            .warm(&sid)
            .and_then(|h| h.transcript_path.clone());
        let history_cwd = self.deps.agent.session_cwd(remembered.as_deref(), &sid);
        let history_exists = self
            .deps.agent
            .session_history_exists(remembered.as_deref(), &sid);
        let name = SessionId::from(sid.clone()).window_name();
        let window_id = self.workers.window_of(&sid);
        let worker_running = self.deps.agent.pid_of(window_id.as_deref(), &name).is_some();
        let info = ResumeInfo {
            // The cwd matters as much as the id — claude stores history per cwd,
            // so --resume from a different place won't find it
            cwd: Some(history_cwd.or(entry.repo_path).unwrap_or_else(Host::home)),
            transcript_missing: !history_exists,
            worker_running,
            // The conversation to continue: the copy, when it went on under another account
            session_id: Some(self.resume_id(root_ts, &sid)),
        };
        // First 8 characters by char, as in the other six places (a byte index panics on a non-ASCII id —
        // and this is inside the select loop). The transcript is a yes/no, not a location
        let short: String = sid.chars().take(8).collect();
        ctx.info(
            "bridge",
            &format!(
                "resume: session={short} cwd={} transcript={} worker={}",
                info.cwd.as_deref().unwrap_or(""),
                if history_exists { "found" } else { "MISSING" },
                if worker_running { "RUNNING" } else { "ABSENT" }
            ),
        );
        self.post(&msg.channel, root_ts, info.render(self.deps.agent.as_ref()), key);
        if worker_running {
            ctx.info(
                "bridge",
                &format!(
                    "slack-events: resume command → terminating live worker for {key} \
                     (session handed to the Owner's terminal)"
                ),
            );
            // **Hand the shimmer to the drain.** The resume itself only peeks at tmux once,
            // so holding the guard here would just fire set and clear back to back and never render.
            // The actual waiting happens in the drain, which waits up to 30 seconds for the reply to go out
            let thinking = self.presence_hold(key, Reason::Command("resume"));
            self.push_drain(key, sid, None, Some(thinking), ctx);
        }
    }

    /// `context` / `ctx`. Duplicates this thread's own
    /// session with `--fork-session` and asks `/context` — the running agent is not
    /// touched, so it answers even mid-turn. The probe takes 10–20 seconds, so it is fire-and-forget.
    pub(super) fn user_context(&self, msg: &InboundMsg, key: &ThreadKey, root_ts: &str, ctx: &LogCtx) {
        let entry = self.threads.get(root_ts);
        // A thread with no session has nothing to ask
        let Some(sid) = entry.and_then(|e| e.agent_id.clone()) else {
            ctx.info(
                "bridge",
                &format!("context: no bound session for thread tts={root_ts} — nothing to probe"),
            );
            self.post(&msg.channel, root_ts, no_session(), key);
            return;
        };
        let cwd = entry
            .and_then(|e| e.repo_path.clone())
            .unwrap_or_else(Host::home);
        let short: String = sid.chars().take(8).collect();
        ctx.info(
            "bridge",
            &format!("context: probing /context tts={root_ts} session={short} cwd={cwd}"),
        );
        let argv = self.deps.agent.context_argv(&self.resume_id(root_ts, &sid));
        let (api, channel, root, key) = (
            self.deps.slack.clone(),
            msg.channel.clone(),
            root_ts.to_string(),
            key.clone(),
        );
        let thinking = self.presence_hold(&key, Reason::Command("context"));
        let agent = self.deps.agent.clone();
        crate::i18n::spawn(async move {
            let _thinking = thinking; // Drop = clear (goes away even if the probe fails)
            let ctx = LogCtx {
                session_id: Some(sid),
                thread_key: Some(key.clone()),
            };
            let out = match agent.probe(argv, cwd).await {
                Ok(raw) => {
                    ctx.info(
                        "bridge",
                        &format!(
                            "context: probe ok tts={root} session={short} bytes={}",
                            raw.len()
                        ),
                    );
                    match agent.context_report(&raw) {
                        Some(r) => r.render(),
                        None => {
                            ctx.error(
                                "bridge",
                                &format!(
                                    "slack-events: context command — could not parse /context \
                                     output for {channel}:{root}"
                                ),
                            );
                            crate::t!("Couldn't read the context usage.", "コンテキストの使用量を読み取れませんでした。")
                        }
                    }
                }
                // The failure reason is an internal English string — keep it in the log, not the thread
                Err(ProbeErr::Failed(e)) => {
                    ctx.error(
                        "bridge",
                        &format!("context: probe failed tts={root} session={short}: {e}"),
                    );
                    ctx.error(
                        "bridge",
                        &format!(
                            "slack-events: context command probe failed for {channel}:{root}: {e}"
                        ),
                    );
                    crate::t!("Couldn't get the context usage. Try again.", "コンテキストの使用量を取得できませんでした。もう一度試してください。")
                }
                Err(ProbeErr::Errored(e)) => {
                    ctx.error(
                        "bridge",
                        &format!("slack-events: context command errored for {channel}:{root}: {e}"),
                    );
                    crate::t!("Something went wrong while getting the context usage.", "コンテキストの使用量を取得する途中でエラーが起きました。")
                }
            };
            api.post_now(&channel, &root, out, &key).await;
        });
    }

    /// `usage` / `usg`. It is about the whole account,
    /// so no thread or session is needed — just run `claude -p /usage` at Home.
    pub(super) fn user_usage(&self, msg: &InboundMsg, key: &ThreadKey, root_ts: &str, ctx: &LogCtx) {
        let cwd = Host::home();
        ctx.info("bridge", &format!("usage: probing /usage cwd={cwd}"));
        let argv = self.deps.agent.usage_argv();
        let (api, channel, root, key) = (
            self.deps.slack.clone(),
            msg.channel.clone(),
            root_ts.to_string(),
            key.clone(),
        );
        let thinking = self.presence_hold(&key, Reason::Command("usage"));
        let agent = self.deps.agent.clone();
        // The account this channel's conversations run on, named once there is more than one (T15)
        let account = self.message_account(&msg.channel, root_ts);
        let dir = self.account_dir(&account).ok().flatten();
        let named = account != crate::accounts::DEFAULT
            || crate::accounts::names(self.deps.dir.path(), &self.access.owner).iter().any(|n| n != crate::accounts::DEFAULT);
        crate::i18n::spawn(async move {
            let _thinking = thinking; // Drop = clear
            let ctx = LogCtx {
                session_id: None,
                thread_key: Some(key.clone()),
            };
            let mut laid_out = None;
            let out = match agent.probe_as(argv, cwd, dir).await {
                Ok(raw) => {
                    ctx.info("bridge", &format!("usage: probe ok bytes={}", raw.len()));
                    match agent.usage_rows(&raw) {
                        // 300 = the "Current session" window (5h). The "Current week" row's window
                        // is swapped in inside format_usage_report_with_projection
                        Some(rows) => {
                            let (text, blocks) = UsageReport {
                                rows: &rows,
                                projection: Some((crate::clock::WallClock::now_here(), 300)),
                            }
                            .blocks(named.then_some(account.as_str()));
                            laid_out = Some(blocks);
                            text
                        }
                        None => {
                            ctx.error(
                                "bridge",
                                &format!(
                                    "slack-events: usage command — could not parse /usage \
                                     output for {channel}:{root}"
                                ),
                            );
                            crate::t!("Couldn't read your usage.", "利用量を読み取れませんでした。")
                        }
                    }
                }
                Err(ProbeErr::Failed(e)) => {
                    ctx.error("bridge", &format!("usage: probe failed: {e}"));
                    ctx.error(
                        "bridge",
                        &format!(
                            "slack-events: usage command probe failed for {channel}:{root}: {e}"
                        ),
                    );
                    crate::t!("Couldn't get your usage. Try again.", "利用量を取得できませんでした。もう一度試してください。")
                }
                Err(ProbeErr::Errored(e)) => {
                    ctx.error(
                        "bridge",
                        &format!("slack-events: usage command errored for {channel}:{root}: {e}"),
                    );
                    crate::t!("Something went wrong while getting your usage.", "利用量を取得する途中でエラーが起きました。")
                }
            };
            if let Some(blocks) = laid_out {
                if let Err(e) = api.post_blocks(&channel, &out, blocks, Some(&root)).await {
                    ctx.error("bridge", &format!("command post failed for {channel}:{root}: {e}"));
                }
                return;
            }
            let out = if named { format!("`{account}`: {out}") } else { out };
            api.post_now(&channel, &root, out, &key).await;
        });
    }

    /// Shared entry for commands that drive the TUI (compact / model / effort).
    /// Resolves the session and window, and refuses while a turn is running — you can't type into a busy TUI.
    /// Poke tmux only on `Ok((target, session_id))`. `Err` is the line to return as-is.
    pub(super) fn tui_guard(
        &self,
        label: &str,
        no_session_tail: &str,
        busy_tail: &str,
        key: &ThreadKey,
        root_ts: &str,
        ctx: &LogCtx,
    ) -> Result<(Window, String), String> {
        let Some(sid) = self.threads.get(root_ts).and_then(|e| e.agent_id.clone()) else {
            ctx.info(
                "bridge",
                &format!("{label}: no bound session for thread tts={root_ts} — {no_session_tail}"),
            );
            return Err(no_session());
        };
        let name = SessionId::from(sid.clone()).window_name();
        let window_id = self.workers.window_of(&sid);
        // **The record isn't the agent.** A thread keeps its session id after its agent is gone, and typing
        // into a window that isn't there answered with a raw tmux error ("can't find window")
        if self.deps.agent.pid_of(window_id.as_deref(), &name).is_none() {
            ctx.info(
                "bridge",
                &format!("{label}: session {sid} is not running — {no_session_tail}"),
            );
            return Err(no_session());
        }
        // Check unanswered messages first — if empty, don't go poke tmux (the same short-circuit as user_stop)
        let pending = self.ledger.pending(key);
        if !pending.is_empty() {
            ctx.info(
                "bridge",
                &format!(
                    "{label}: turn in-flight for key={key} (pending={}) — {busy_tail}",
                    pending.len()
                ),
            );
            return Err(crate::t!(
                "The agent is busy. Send `stop` first, then `{label}`.",
                "エージェントが作業中です。 `stop` で止めてから `{label}` を送ってください。"
            ));
        }
        Ok((Window::of(window_id.as_deref().unwrap_or(&name)), sid))
    }

    /// `compact`. Types `/compact` into the TUI of the **live session**
    /// and streams the progress spinner into one Slack progress message
    /// (unlike context/usage this is not a throwaway probe — it compresses the running conversation itself).
    /// It can take up to 6 minutes, so it runs outside the select loop (spawned).
    pub(super) fn user_compact(&self, msg: &InboundMsg, key: &ThreadKey, root_ts: &str, ctx: &LogCtx) {
        let (target, sid) = match self.tui_guard(
            "compact",
            "nothing to compact",
            "refusing (busy)",
            key,
            root_ts,
            ctx,
        ) {
            Ok(v) => v,
            Err(text) => {
                self.post(&msg.channel, root_ts, text, key);
                return;
            }
        };
        let (api, channel, root, key) = (
            self.deps.slack.clone(),
            msg.channel.clone(),
            root_ts.to_string(),
            key.clone(),
        );
        // compact gets **no** dedicated thinking status (a user decision).
        // An earlier version set "thinking" here and re-set it each tick with the seconds.
        // The progress checklist (the sticky that run_compact posts and keeps editing) already shows
        // the same thing, so a shimmer on top was judged redundant (**not a porting omission**).
        crate::i18n::spawn(Self::run_compact(api, self.deps.agent.clone(), channel, root, key, target, sid));
    }

    /// `model`. With a name, types
    /// `/model <name>` into the TUI. Bare `model` only reads the transcript — the agent is not touched.
    pub(super) fn user_model(
        &self,
        msg: &InboundMsg,
        name: Option<String>,
        key: &ThreadKey,
        root_ts: &str,
        ctx: &LogCtx,
    ) {
        let Some(name) = name else {
            self.model_show(msg, key, root_ts, ctx);
            return;
        };
        let (target, sid) = match self.tui_guard(
            "model",
            "nothing to switch",
            "refusing (busy)",
            key,
            root_ts,
            ctx,
        ) {
            Ok(v) => v,
            Err(text) => {
                self.post(&msg.channel, root_ts, text, key);
                return;
            }
        };
        let (api, channel, root, key) = (
            self.deps.slack.clone(),
            msg.channel.clone(),
            root_ts.to_string(),
            key.clone(),
        );
        let thinking = self.presence_hold(&key, Reason::Command("model"));
        let agent = self.deps.agent.clone();
        crate::i18n::spawn(async move {
            let _thinking = thinking; // Drop = clear (goes away even if the TUI never confirms)
            let ctx = LogCtx {
                session_id: Some(sid),
                thread_key: Some(key.clone()),
            };
            // None = this agent doesn't support switching model. Can't happen while there is only one implementation
            let done = agent.set_model(&target, &name, &key, &ctx).await == Some(true);
            let out = if done {
                crate::t!("✅ Switched this thread's model to *{name}*.", "✅ このスレッドのモデルを *{name}* に切り替えました。")
            } else {
                crate::t!("Couldn't switch the model. Try again.", "モデルを切り替えられませんでした。もう一度試してください。")
            };
            api.post_now(&channel, &root, out, &key).await;
        });
    }

    /// Bare `model`. The current model is named by the **last** assistant record in the
    /// transcript. No TUI and no probe needed, so it answers inside the select loop
    /// (it reads only the last 256KB — a long session's .jsonl can be tens of MB).
    pub(super) fn model_show(&self, msg: &InboundMsg, key: &ThreadKey, root_ts: &str, ctx: &LogCtx) {
        let Some(sid) = self.threads.get(root_ts).and_then(|e| e.agent_id.clone()) else {
            ctx.info(
                "bridge",
                &format!("model: no bound session for thread tts={root_ts} — no current model"),
            );
            self.post(&msg.channel, root_ts, no_session(), key);
            return;
        };
        let short: String = sid.chars().take(8).collect();
        // Where the history lives: the path the hook brought wins (an agent that entered a worktree moves
        // along with its transcript). If forgotten, search exhaustively — the same resolution order as resume
        let remembered = self
            .workers
            .warm(&sid)
            .and_then(|h| h.transcript_path.clone());
        let found = self.deps.agent.current_model(remembered.as_deref(), &sid);
        let failed = || crate::t!("Couldn't read the current model.", "今のモデルを読み取れませんでした。");
        let out = match found {
            None => {
                ctx.info(
                    "bridge",
                    &format!(
                        "model: no transcript for session={short} tts={root_ts} — \
                         cannot read current model"
                    ),
                );
                failed()
            }
            Some(read) => match read {
                Err(e) => {
                    ctx.error(
                        "bridge",
                        &format!("model: transcript read failed for session={short}: {e}"),
                    );
                    failed()
                }
                Ok(model) => match model {
                    None => {
                        ctx.info(
                            "bridge",
                            &format!("model: no model id in transcript tail of session={short}"),
                        );
                        failed()
                    }
                    Some(model) => {
                        ctx.info(
                            "bridge",
                            &format!("model: current={model} session={short} key={key}"),
                        );
                        match self.deps.agent.model_alias(&model) {
                            Some(alias) => crate::t!("Model: *{alias}* (`{model}`)", "モデル: *{alias}*(`{model}`)"),
                            None => crate::t!("Model: `{model}`", "モデル: `{model}`"),
                        }
                    }
                },
            },
        };
        self.post(&msg.channel, root_ts, out, key);
    }

    /// `effort`. With a level, it drives the TUI
    /// like model. The current value of bare `effort` is **recorded nowhere**, so it asks the TUI —
    /// open the slider, close it with Escape, and read the status line the TUI prints.
    ///
    /// **How the TUI behaves** (all three paths confirmed on a real machine, 2026-07-29): without history it immediately says
    /// `Set effort level to …`; with history it shows a confirm dialog and then **only the status line**;
    /// re-picking the same level says `Kept effort level as …`.
    pub(super) fn user_effort(
        &self,
        msg: &InboundMsg,
        level: Option<String>,
        key: &ThreadKey,
        root_ts: &str,
        ctx: &LogCtx,
    ) {
        let (tail, busy) = match &level {
            Some(_) => ("nothing to set", "refusing (busy)"),
            None => ("no current level", "refusing read (busy)"),
        };
        let (target, sid) = match self.tui_guard("effort", tail, busy, key, root_ts, ctx) {
            Ok(v) => v,
            Err(text) => {
                self.post(&msg.channel, root_ts, text, key);
                return;
            }
        };
        let (api, channel, root, key) = (
            self.deps.slack.clone(),
            msg.channel.clone(),
            root_ts.to_string(),
            key.clone(),
        );
        // Bare `effort` only reads the current value — no status is shown
        let Some(level) = level else {
            crate::i18n::spawn(Self::run_effort_show(
                api,
                self.deps.agent.clone(),
                channel,
                root,
                key,
                target,
                sid,
            ));
            return;
        };
        let thinking = self.presence_hold(&key, Reason::Command("effort"));
        let agent = self.deps.agent.clone();
        crate::i18n::spawn(async move {
            let _thinking = thinking; // Drop = clear
            let ctx = LogCtx {
                session_id: Some(sid),
                thread_key: Some(key.clone()),
            };
            // None = this agent doesn't support effort. Can't happen while there is only one implementation
            let done = agent.set_effort(&target, &level, &key, &ctx).await == Some(true);
            let out = if done {
                crate::t!("✅ Set this thread's effort level to *{level}*.", "✅ このスレッドの effort を *{level}* にしました。")
            } else {
                crate::t!("Couldn't set the effort level. Try again.", "effort を設定できませんでした。もう一度試してください。")
            };
            api.post_now(&channel, &root, out, &key).await;
        });
    }

    /// `mode` (new in this implementation). Claude Code's permission mode can only be changed with shift+tab
    /// in the TUI, so there is no slash command like `/effort` — it **presses the key** repeatedly until
    /// it lands on the wanted mode. Bare `mode` just reads the footer once.
    pub(super) fn user_mode(
        &self,
        msg: &InboundMsg,
        name: Option<String>,
        key: &ThreadKey,
        root_ts: &str,
        ctx: &LogCtx,
    ) {
        let (tail, busy) = match &name {
            Some(_) => ("nothing to switch", "refusing (busy)"),
            None => ("no current mode", "refusing read (busy)"),
        };
        let (target, sid) = match self.tui_guard("mode", tail, busy, key, root_ts, ctx) {
            Ok(v) => v,
            Err(text) => {
                self.post(&msg.channel, root_ts, text, key);
                return;
            }
        };
        let ctx = LogCtx {
            session_id: Some(sid),
            thread_key: Some(key.clone()),
        };
        // Reading only pokes tmux once — no spawn or shimmer needed
        let Some(name) = name else {
            let out = match self.deps.agent.mode(&target, &ctx) {
                Some(m) => crate::t!("Permission mode: *{m}*", "権限モード: *{m}*"),
                None => crate::t!("Couldn't read the permission mode.", "権限モードを読み取れませんでした。"),
            };
            self.post(&msg.channel, root_ts, out, key);
            return;
        };
        let (api, channel, root, key) = (
            self.deps.slack.clone(),
            msg.channel.clone(),
            root_ts.to_string(),
            key.clone(),
        );
        let thinking = self.presence_hold(&key, Reason::Command("mode"));
        let agent = self.deps.agent.clone();
        crate::i18n::spawn(async move {
            let _thinking = thinking; // Drop = clear
            let done = agent.set_mode(&target, &name, &key, &ctx).await == Some(true);
            let out = if done {
                crate::t!("✅ Switched this thread's permission mode to *{name}*.", "✅ このスレッドの権限モードを *{name}* にしました。")
            } else {
                crate::t!("Couldn't switch the permission mode. Try again.", "権限モードを切り替えられませんでした。もう一度試してください。")
            };
            api.post_now(&channel, &root, out, &key).await;
        });
    }

    /// Type `/compact` and stream the pane's spinner into a Slack progress message. The progress message is created **only after the first progress appears** — that is why
    /// a busy / no-session refusal stays a single message. The last line edits the progress message if there is one, otherwise posts anew.
    ///
    /// Driving the TUI is the agent's job (`Agent::compact`). This is **only the side that draws progress on Slack** —
    /// it can take up to 6 minutes, so it runs outside the select loop (spawned).
    pub(super) async fn run_compact(
        api: crate::chat::ChatRef,
        agent: crate::agent::AgentRef,
        channel: String,
        root: String,
        key: ThreadKey,
        target: Window,
        sid: String,
    ) {

        let ctx = LogCtx {
            session_id: Some(sid.clone()),
            thread_key: Some(key.clone()),
        };
        // The agent sends each reading; this task draws them one at a time, in order.
        // Capacity 1 keeps the agent at most one reading ahead of the drawing.
        let (tx, mut rx) = mpsc::channel::<CompactProgress>(1);
        let draw = async {
            let mut progress_ts: Option<String> = None;
            let mut last_rendered = String::new();
            while let Some(st) = rx.recv().await {
                let rendered = st.render();
                // Don't redraw the same picture (Slack edits aren't free)
                if rendered == last_rendered {
                    continue;
                }
                last_rendered.clone_from(&rendered);
                let posted = match &progress_ts {
                    Some(ts) => api
                        .update_message(&channel, ts, &rendered)
                        .await
                        .map(|()| None),
                    None => api
                        .post_message_no_unfurl(&channel, &rendered, Some(&root))
                        .await
                        .map(Some),
                };
                match posted {
                    Ok(Some(ts)) => progress_ts = Some(ts),
                    Ok(None) => {}
                    // Compaction continues even if a draw fails
                    Err(e) => ctx.error("bridge", &format!(
                        "slack-events: compact progress render failed for {channel}:{root}: {e}"
                    )),
                }
            }
            progress_ts
        };
        let (outcome, progress_ts) = tokio::join!(agent.compact(&target, &key, &sid, tx), draw);
        // None = this agent doesn't support compact. Can't happen while there is only one implementation
        let final_text = match outcome {
            Some(CompactOutcome::Done) => crate::t!("✅ Compacted the context.", "✅ コンテキストを圧縮しました。"),
            Some(CompactOutcome::Nothing) => crate::t!(
                "There isn't enough history to compact yet.",
                "圧縮するほどの履歴がまだありません。"
            ),
            Some(CompactOutcome::Failed) | None => crate::t!(
                "Couldn't compact the context. Try again.",
                "コンテキストを圧縮できませんでした。もう一度試してください。"
            ),
        };
        let posted = match &progress_ts {
            Some(ts) => api.update_message(&channel, ts, &final_text).await,
            None => api
                .post_message_no_unfurl(&channel, &final_text, Some(&root))
                .await
                .map(|_| ()),
        };
        if let Err(e) = posted {
            ctx.error(
                "bridge",
                &format!("slack-events: compact final post failed for {channel}:{root}: {e}"),
            );
        }
    }

    /// Bare `effort`. Asking the TUI for the current level is the agent's side
    /// (`Agent::effort`). This only turns the answer into one line and posts it.
    pub(super) async fn run_effort_show(
        api: crate::chat::ChatRef,
        agent: crate::agent::AgentRef,
        channel: String,
        root: String,
        key: ThreadKey,
        target: Window,
        sid: String,
    ) {
        let failed = || crate::t!("Couldn't read the current effort level.", "今の effort を読み取れませんでした。");
        // None = unsupported, or the status line couldn't be read — both get the same refusal
        let out = match agent.effort(&target, &key, &sid).await {
            Some(level) => crate::t!("Effort level: *{level}*", "effort: *{level}*"),
            None => failed(),
        };
        api.post_now(&channel, &root, out, &key).await;
    }

    /// The way in while there is no Owner, and the pasted code of a sign-in in progress.
    /// **true = consumed** — the caller stops there (the gate would drop all of it otherwise).
    ///   • A sign-in waiting in this channel: the next message from the person who started it is the
    ///     code from the sign-in page (with or without an Owner — a machine's re-sign-in starts with one)
    ///   • No Owner, on the gateway: the setup code the installer showed. A match starts a Claude
    ///     sign-in, and whoever finishes it becomes the Owner ([`CmdFx::LoginFinished`]) — so the Owner's
    ///     Slack account is tied to a Claude account. A DM, a mention or `login` without the code is
    ///     asked for it; a wrong code is told so. Other chatter is left to the gate, which drops it
    ///   • No Owner, on a machine: it never decides one; it waits for the gateway's
    pub(in crate::bridge) fn login_carve_out(&mut self, msg: &InboundMsg) -> bool {
        let dm = msg.channel_kind == crate::chat::ChannelKind::Dm;
        let sender = msg.user.as_deref().unwrap_or("");
        let pending = self.sign_in.pending.get(&msg.channel).cloned();
        // Hang the reply under "the message that person sent". Posting it at the DM/channel root would land
        // somewhere other than the thread they are watching
        let reply_ts = msg.thread_ts.clone().unwrap_or_else(|| msg.ts.clone());
        let key = ThreadKey::new(&msg.channel, &reply_ts);
        let venue = if dm { "dm" } else { "channel" };
        let ch = msg.channel.clone();
        let ctx = LogCtx::default();
        if let Some(login) = pending {
            if login.user != sender {
                return false; // a bystander never gets to touch the code prompt
            }
            // Once there is an Owner the channel is in use: a `login` left open must not take what
            // is said there for its code (2026-12-28: every message after it went into the sign-in
            // window, and none got an answer)
            let code = if self.access.owner.is_empty() {
                msg.text.trim().to_string()
            } else {
                let body = crate::bridge::command::Message::new(&msg.text, self.bot_user_id.as_deref());
                match pasted_code(&body.cleaned(), reply_ts == login.thread_ts) {
                    Some(c) => c.to_string(),
                    None => return false,
                }
            };
            ctx.info("bridge", &format!("slack-events: login code from {sender} ({venue} {ch})"));
            self.submit_code(ch, code, reply_ts, login);
            return true;
        }
        if !self.access.owner.is_empty() {
            return false;
        }
        let body = crate::bridge::command::Message::new(&msg.text, self.bot_user_id.as_deref());
        let addressed = dm || body.mentions_bot() || body.is("login");
        if self.link.is_some() {
            if !addressed {
                return false;
            }
            ctx.info("bridge", &format!("slack-events: no owner from the gateway yet ({venue} {ch})"));
            self.post(&ch, &reply_ts, crate::t!(
                "This machine hasn't got its owner from the gateway yet. The owner is set on the gateway with its setup code; this machine follows once it is connected.",
                "このマシンはまだゲートウェイから Owner を受け取っていません。Owner はゲートウェイでセットアップコードを使って決まり、つながっていればこのマシンにも届きます。"
            ), &key);
            return true;
        }
        let code = match crate::owner_code::ensure(&self.deps.dir) {
            Ok(c) => c,
            Err(e) => {
                ctx.error("bridge", &format!("owner: could not read or save the setup code: {e}"));
                return false;
            }
        };
        match crate::owner_code::check(&body.normalized(), &code) {
            crate::owner_code::Check::Match => {
                ctx.info("bridge", &format!("owner: setup code accepted from {sender} ({venue} {ch}) — starting the sign-in"));
                self.start_login(ch, sender.to_string(), reply_ts, None);
            }
            crate::owner_code::Check::Wrong => {
                ctx.info("bridge", &format!("owner: wrong setup code from {sender} ({venue} {ch})"));
                let next = crate::cli::command("next-steps");
                self.post(&ch, &reply_ts, crate::t!(
                    "That setup code doesn't match. To see the right one, run this on the machine agentgw is installed on, then send the code here: `{next}`",
                    "セットアップコードが違います。agentgw を入れたマシンで次を実行すると、正しいコードが出ます。それをここに送ってください: `{next}`"
                ), &key);
            }
            crate::owner_code::Check::NotACode if addressed => {
                ctx.info("bridge", &format!("owner: none yet — asked {sender} for the setup code ({venue} {ch})"));
                self.post(&ch, &reply_ts, crate::owner_code::ask_text(), &key);
            }
            crate::owner_code::Check::NotACode => return false,
        }
        true
    }

    /// Start a sign-in. Runs `claude auth login` in a dedicated tmux session,
    /// scoops up the auth URL it prints and returns it. From here on it waits for the code.
    ///
    /// `account` names the account (its folder is made first); `None` signs in the config folder
    /// agentgw itself runs with — the very first sign-in, before there is an Owner.
    pub(in crate::bridge) fn start_login(&mut self, channel: String, user: String, reply_ts: String, account: Option<String>) {
        let key = ThreadKey::new(&channel, &reply_ts);
        let ctx = LogCtx::default();
        ctx.info(
            "bridge",
            &format!("login: starting sign-in for {user} (channel {channel})"),
        );
        // The account's folder, made (and linked to the shared parts) before the sign-in writes to it
        let folder = match &account {
            None => None,
            Some(name) => match crate::accounts::prepare(self.deps.dir.path(), &self.access.owner, name, &crate::accounts::inherited()) {
                Ok(dir) => Some((name.clone(), dir.to_string_lossy().into_owned())),
                Err(e) => {
                    ctx.error("bridge", &format!("login: could not make the folder of account {name}: {e}"));
                    self.post(&channel, &reply_ts, crate::t!(
                        "Couldn't make the folder for `{name}`: {e}",
                        "`{name}` の置き場所を作れませんでした: {e}"
                    ), &key);
                    return;
                }
            },
        };
        // Registered before the task starts, not once the link is there: a second `login` in this
        // channel meanwhile has to find this one. Fixed width, so that no seat starts another's name
        self.sign_in.started += 1;
        let login = crate::bridge::command::Login {
            user: user.clone(),
            thread_ts: reply_ts.clone(),
            account: folder.clone(),
            seat: format!("{:06}", self.sign_in.started),
            replaced: Default::default(),
        };
        let (seat, replaced) = (login.seat.clone(), login.replaced.clone());
        if let Some(old) = self.sign_in.pending.insert(channel.clone(), login) {
            let say = (old.thread_ts != reply_ts).then_some(login_replaced_text as fn(Option<&str>) -> String);
            self.end_login(&channel, &old, say);
        }
        let (api, cmd_tx, home) = (self.deps.slack.clone(), self.cmd_tx.clone(), Host::home());
        // Sign-in takes tens of seconds (show the URL, then wait for the code) — keep the shimmer up the whole time
        let thinking = self.presence_hold(&ThreadKey::new(&channel, &reply_ts), Reason::Command("login"));
        let agent = self.deps.agent.clone();
        let machine = self.machine_name.clone();
        let had_owner = !self.access.owner.is_empty();
        crate::i18n::spawn(async move {
            let _thinking = thinking; // Drop = clear, whichever path exits
            let ctx = LogCtx::default();
            let started = agent.login_begin(&seat, &home, folder.as_ref().map(|(_, d)| d.as_str()));
            let mut url = None;
            if let Err(e) = &started {
                ctx.error(
                    "bridge",
                    &format!(
                        "login: could not start the sign-in session for {user} \
                         (channel {channel}): {e}"
                    ),
                );
            } else {
                // Wait **only** for the URL. A broad error check here would give up by mistake on an "error/failed"
                // buried in the decoration before the URL. A real early failure shows up below
                // as "timed out without a URL"
                for _ in 0..URL_POLL_MAX {
                    tokio::time::sleep(LOGIN_POLL).await;
                    url = agent.login_url(&seat);
                    if url.is_some() {
                        break;
                    }
                }
            }
            if replaced.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            let Some(url) = url else {
                // Read the screen before the session is killed: without it, a CLI that changed how it
                // prints the URL leaves nothing to tell "slow" from "different shape" from "stuck"
                let screen = login_screen_report(&agent.login_screen(&seat), "");
                ctx.error(
                    "bridge",
                    &format!(
                        "login: no sign-in URL captured within {URL_POLL_MAX}s for {user} \
                         (channel {channel}) — aborting; screen: {}",
                        screen.replace('\n', " | ")
                    ),
                );
                // Main frees the seat (and kills the session too). If this isn't sent back,
                // `login` would never be accepted again
                let _ = cmd_tx
                    .send(CmdFx::LoginFinished {
                        channel: channel.clone(),
                        seat,
                        bound: None,
                    })
                    .await;
                let text = login_not_started_reply(
                    started.err().as_deref(),
                    &screen,
                    &machine,
                    had_owner,
                    folder.as_ref().map(|(n, _)| n.as_str()),
                    &agent.sign_in_command(folder.as_ref().map(|(_, d)| d.as_str())),
                );
                api.post_now(&channel, &reply_ts, text, &key).await;
                return;
            };
            let text = login_url_text(&machine, folder.as_ref().map(|(n, _)| n.as_str()), &url);
            api.post_now(&channel, &reply_ts, text, &key).await;
            ctx.info(
                "bridge",
                &format!(
                    "login: sign-in URL sent to {user} (channel {channel}) — awaiting pasted code"
                ),
            );
        });
    }

    /// Stops an open sign-in: its window closes, the tasks watching it end quietly, and what
    /// `say` makes of its account goes to its thread, in that thread's language.
    fn end_login(&self, channel: &str, login: &crate::bridge::command::Login, say: Option<fn(Option<&str>) -> String>) {
        login.replaced.store(true, std::sync::atomic::Ordering::SeqCst);
        self.deps.agent.login_kill(&login.seat);
        if let Some(say) = say {
            let lang = crate::bridge::thread_lang::current(channel, &login.thread_ts);
            let text = crate::i18n::with(lang, || say(login.account.as_ref().map(|(n, _)| n.as_str())));
            self.post(channel, &login.thread_ts, text, &ThreadKey::new(channel, &login.thread_ts));
        }
    }

    /// Feed the pasted code to the waiting CLI and wait for the screen's verdict.
    /// The Owner is bound **only on seeing an explicit success marker** — neither silence nor interruption counts as success.
    ///
    /// ponytail: no detection of the CLI returning to the shell — a 30-second
    /// timeout stands in (at worst the failure reply is up to 30 seconds late)
    pub(super) fn submit_code(&self, channel: String, code: String, reply_ts: String, login: crate::bridge::command::Login) {
        let crate::bridge::command::Login { user, account, seat, replaced, .. } = login;
        let key = ThreadKey::new(&channel, &reply_ts);
        LogCtx::default().info(
            "bridge",
            &format!("login: submitting pasted code for {user} (channel {channel})"),
        );
        let (api, cmd_tx) = (self.deps.slack.clone(), self.cmd_tx.clone());
        // If an Owner already exists, this is re-signing-in Claude Code on this machine. The Owner doesn't change
        let had_owner = !self.access.owner.is_empty();
        let bot = self.bot_user_id.as_deref().map(|id| format!("<@{id}>")).unwrap_or_else(|| "@bot".into());
        let machine = self.machine_name.clone();
        // The second half of sign-in (checking the pasted code, up to CODE_POLL_MAX seconds) is also waiting —
        // login_start's guard dropped once the URL was shown, so set it again here
        let thinking = self.presence_hold(&ThreadKey::new(&channel, &reply_ts), Reason::Command("code"));
        let agent = self.deps.agent.clone();
        crate::i18n::spawn(async move {
            let _thinking = thinking; // Drop = clear
            let ctx = LogCtx::default();
            let mut outcome = "timeout";
            if let Err(e) = agent.login_submit_code(&seat, &code) {
                ctx.error(
                    "bridge",
                    &format!(
                        "login: could not submit the pasted code for {user} \
                         (channel {channel}): {e}"
                    ),
                );
                outcome = "error";
            } else {
                for _ in 0..CODE_POLL_MAX {
                    tokio::time::sleep(LOGIN_POLL).await;
                    // Read including scrollback: right after printing "Login successful." the CLI returns to the shell,
                    // and the marker scrolls off screen before the next poll
                    match agent.login_outcome(&seat) {
                        LoginOutcome::Success => {
                            outcome = "success";
                            break;
                        }
                        LoginOutcome::Error => {
                            outcome = "error";
                            break;
                        }
                        LoginOutcome::Pending => {}
                    }
                }
            }
            if outcome != "success" && replaced.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            // Cleaning up the session, removing the pending entry and writing the Owner are main's job
            // Signed in to a named account: mark its folder and say as whom
            let mut signed_in_as = None;
            if outcome == "success"
                && let Some((name, dir)) = &account
            {
                crate::accounts::mark_signed_in(std::path::Path::new(dir));
                let email = agent.auth_status(Some(dir.clone())).await.map(|a| a.email).unwrap_or_default();
                ctx.info("bridge", &format!("login: account {name} signed in ({dir})"));
                let _ = cmd_tx.send(CmdFx::AccountSignedIn { name: name.clone(), signed_in: true, email: email.clone() }).await;
                signed_in_as = Some((name.clone(), email));
            }
            let (text, bound) = if let Some((name, email)) = signed_in_as {
                (signed_in_text(&machine, &name, &email), Some(user))
            } else if outcome == "success" {
                (
                    if had_owner {
                        crate::t!("Signed in ✅", "サインインしました ✅")
                    } else {
                        owner_welcome(&bot)
                    },
                    Some(user),
                )
            } else {
                let screen = login_screen_report(&agent.login_screen(&seat), &code);
                ctx.error(
                    "bridge",
                    &format!(
                        "login: sign-in {outcome} for {user} (channel {channel}) — no Owner bound; \
                         screen: {}",
                        screen.replace('\n', " | ")
                    ),
                );
                let head = if outcome == "timeout" {
                    crate::t!(
                        "Sign-in did not finish within {CODE_POLL_MAX} seconds. {}",
                        "{CODE_POLL_MAX}秒たってもサインインが終わりませんでした。{}",
                        sign_in_again(had_owner, account.as_ref().map(|(n, _)| n.as_str()))
                    )
                } else {
                    crate::t!(
                        "Sign-in failed — the code may be wrong or expired. {}",
                        "サインインできませんでした。コードが違うか、期限が切れた可能性があります。{}",
                        sign_in_again(had_owner, account.as_ref().map(|(n, _)| n.as_str()))
                    )
                };
                let text = if screen.is_empty() {
                    head.to_string()
                } else {
                    format!(
                        "{head}\n{}\n```\n{screen}\n```",
                        crate::t!("The sign-in screen said:", "サインインの画面の表示:")
                    )
                };
                (text, None)
            };
            let _ = cmd_tx
                .send(CmdFx::LoginFinished {
                    channel: channel.clone(),
                    seat,
                    bound,
                })
                .await;
            api.post_now(&channel, &reply_ts, text.to_string(), &key)
                .await;
        });
    }

    /// `logout`. Only the CLI sign-out is spawned;
    /// cleaning up agents is handed back to main. The Owner is kept.
    pub(in crate::bridge) fn user_logout(&mut self, channel: &str, root_ts: &str) {
        // Unlike the restart flag this one **really matters** — user_logout spawns and returns at once,
        // so a second logout can arrive during the few seconds `claude auth logout` runs
        if self.sign_in.signing_out {
            LogCtx {
                session_id: None,
                thread_key: Some(ThreadKey::new(channel, root_ts)),
            }
            .info("bridge", "logout ignored — already signing out");
            return;
        }
        self.sign_in.signing_out = true;
        // The shimmer lasts until `claude auth logout` returns. Tearing down agents afterwards is main's side
        // (CmdFx::LogoutFinished), so holding it here guarantees it **always** goes away
        let thinking = self.presence_hold(&ThreadKey::new(channel, root_ts), Reason::Command("logout"));
        let (cmd_tx, channel, thread_ts) = (
            self.cmd_tx.clone(),
            channel.to_string(),
            root_ts.to_string(),
        );
        let agent = self.deps.agent.clone();
        // Once `login` signed the Owner's `default` folder in, that is the one bare `logout` signs out
        let folder = self.logout_folder();
        crate::i18n::spawn(async move {
            let _thinking = thinking; // Drop = clear
            let ctx = LogCtx::default();
            ctx.info("bridge", "logout: signing out (claude auth logout)");
            let result = sign_out(agent.as_ref(), folder.clone()).await;
            match &result {
                Ok(()) => ctx.info("bridge", "logout: claude auth logout OK"),
                Err(why) => ctx.error("bridge", &format!("logout: {why}")),
            }
            let _ = cmd_tx
                .send(CmdFx::LogoutFinished {
                    result,
                    folder,
                    channel,
                    thread_ts,
                })
                .await;
        });
    }

    /// Watch this machine's Claude Code sign-in. Checked at startup and every 12 hours (a user decision);
    /// notify the notification target **once, at the moment it is found expired**. Nothing is said when it comes back. If it
    /// couldn't be checked (`None`), the state is left alone. Not watched while there is no Owner yet (before first setup) —
    /// being signed out is expected then, and there is nobody to tell
    /// Starts the sign-in check **off the loop** and returns at once: it runs a `claude`, which
    /// takes seconds. The answer comes back as [`crate::bridge::ProbeDone::SignIn`].
    pub(in crate::bridge) fn sign_in_kick(&mut self) {
        if !self.sign_in_due() {
            return;
        }
        let (agent, tx) = (self.deps.agent.clone(), self.probe_tx.clone());
        crate::i18n::spawn(async move {
            let answer = agent.signed_in().await;
            let _ = tx.send(crate::bridge::ProbeDone::SignIn(answer)).await;
        });
    }

    /// Whether this round should ask, **and marks it asked**. Every 12 hours, owner permitting.
    fn sign_in_due(&mut self) -> bool {
        const EVERY_MS: u64 = 12 * 60 * 60 * 1000;
        let now = self.deps.clock.now_ms();
        let due = self.sign_in.checked_at_ms == 0 || now >= self.sign_in.checked_at_ms + EVERY_MS;
        if !due || self.access.owner.is_empty() {
            return false;
        }
        // Once `login` signed `default` into its own folder, the ordinary sign-in is not what runs
        // here: the accounts' watch checks that folder. Asking the ordinary one would say "signed
        // out" of a machine whose agents work
        if crate::accounts::holds_sign_in(&crate::accounts::folder(self.deps.dir.path(), &self.access.owner, crate::accounts::DEFAULT)) {
            return false;
        }
        self.sign_in.checked_at_ms = now;
        true
    }

    /// Asks and acts in one go. **The loop never calls this** — it kicks the asking off itself.
    #[cfg(test)]
    pub(in crate::bridge) async fn sign_in_tick(&mut self) {
        if !self.sign_in_due() {
            return;
        }
        let answer = self.deps.agent.signed_in().await;
        self.on_sign_in_probe(answer).await;
    }

    /// What the sign-in check came back with. `None` = unanswerable, so nothing changes.
    pub(in crate::bridge) async fn on_sign_in_probe(&mut self, answer: Option<bool>) {
        let Some(signed_in) = answer else {
            return;
        };
        let was = self.sign_in.last_known.replace(signed_in);
        if signed_in || was == Some(false) {
            return;
        }
        let ctx = LogCtx::default();
        ctx.info("bridge", "sign-in watch: this machine's agent is signed out — telling the owner");
        let machine = &self.machine_name;
        let text = crate::t!(
            "🔑 Claude Code on *{machine}* is signed out. Send `login` in a channel {machine} handles to sign in again.",
            "🔑 *{machine}* の Claude Code のサインインが切れています。{machine} が受け持つチャンネルで `login` と送ると、サインインし直せます。"
        );
        self.post_notice(&text, &ctx).await;
    }

    /// Apply, one by one on main's side, the state changes returned by spawned sign-ins and sign-outs.
    pub(in crate::bridge) async fn on_cmd_fx(&mut self, fx: CmdFx) {
        let ctx = LogCtx::default();
        match fx {
            CmdFx::ThreadTitled { root_ts, title } => self.remember_thread_title(&root_ts, &title, &ctx),
            CmdFx::DoneLooked { msg, root_ts, issue, look } => self.on_done_looked(*msg, root_ts, issue, look).await,
            CmdFx::AccountSignedIn { name, signed_in, email } => {
                // A new sign-in is a fresh start for its limit too (as the bare `login` below)
                if signed_in && self.limit_of(&name) > 0 {
                    self.set_limit(&name, 0, None);
                }
                self.on_account_signed_in(&name, signed_in, email);
                // The first sign-in to `default` moves it from `~/.claude` to its own folder: the
                // conversations still running on the old one start again there, keeping what was said
                if signed_in && self.queue_moved_conversations(None, Some(&name)) > 0 {
                    self.stop_switched().await;
                }
                if signed_in && name == crate::accounts::DEFAULT {
                    self.retire_moved_pools().await;
                }
            }
            CmdFx::LoginFinished { channel, seat, bound } => {
                self.deps.agent.login_kill(&seat);
                // Not the one started in this channel since
                let mut done = None;
                if self.sign_in.pending.get(&channel).is_some_and(|l| l.seat == seat) {
                    done = self.sign_in.pending.remove(&channel);
                }
                // Another channel's open sign-in to the same account would, once its code is pasted,
                // sign this one over without a word
                if let Some(done) = done.filter(|_| bound.is_some()) {
                    let same: Vec<String> = self
                        .sign_in
                        .pending
                        .iter()
                        .filter(|(_, l)| l.account == done.account)
                        .map(|(c, _)| c.clone())
                        .collect();
                    for c in same {
                        let Some(other) = self.sign_in.pending.remove(&c) else { continue };
                        self.end_login(&c, &other, Some(signed_in_elsewhere_text));
                    }
                }
                let Some(user) = bound else { return };
                // Only the gateway decides the Owner (the setup code got this far); a machine takes the
                // gateway's and never binds whoever signed it in
                if self.access.owner.is_empty() && self.link.is_none() {
                    let mut access = self.access.clone();
                    access.owner.clone_from(&user);
                    self.adopt_access(access, &ctx);
                    // Used: the next person can't make themselves the Owner with it
                    if let Err(e) = crate::owner_code::clear(&self.deps.dir) {
                        ctx.error("bridge", &format!("owner: could not remove the setup code: {e}"));
                    }
                    ctx.info(
                        "bridge",
                        &format!("login: SUCCESS — {user} bound as Owner (channel {channel}); setup code removed"),
                    );
                } else if self.access.owner.is_empty() {
                    ctx.info("bridge", &format!("login: SUCCESS — signed in by {user}; the Owner comes from the gateway (channel {channel})"));
                } else {
                    // The Owner is already set — this is re-signing-in on this machine
                    ctx.info(
                        "bridge",
                        &format!(
                            "login: SUCCESS — signed in again by {user}; Owner unchanged (channel {channel})"
                        ),
                    );
                }
                // The usage-limit gate belonged to the account signed in before — usually the reason
                // for signing in with another one. A new account at its limit raises it again on its
                // first refused turn or `/usage` check
                if self.limited_until_ms > 0 {
                    ctx.info(
                        "bridge",
                        &format!(
                            "login: lifting the usage-limit gate (was until epoch={})",
                            self.limited_until_ms
                        ),
                    );
                    self.limited_until_ms = 0;
                }
                // Sign-in is a fresh start — retry slots that gave up under the previous auth state
                // (without this, a temporary failure leaves the slot empty for the Bridge's whole lifetime)
                if self.workers.gave_up_count() > 0 {
                    ctx.info(
                        "bridge",
                        &format!(
                            "login: retrying {} pool(s) given up on earlier",
                            self.workers.gave_up_count()
                        ),
                    );
                }
                self.workers.clear_gave_up();
                // pool_targets only becomes real once the Owner is set — this is the first pool fill
                self.start_missing_pool_workers(&ctx);
            }
            CmdFx::LogoutFinished {
                result,
                folder,
                channel,
                thread_ts,
            } => {
                let key = ThreadKey::new(&channel, &thread_ts);
                // Still signed in: the conversations keep running on it
                if let Err(why) = result {
                    self.sign_in.signing_out = false;
                    let command = self.deps.agent.sign_out_command(folder.as_deref());
                    self.post(&channel, &thread_ts, not_signed_out_text(&self.machine_name, None, &why, &command), &key);
                    return;
                }
                if let Some(dir) = &folder {
                    crate::accounts::unmark_signed_in(std::path::Path::new(dir));
                    self.on_account_signed_in(crate::accounts::DEFAULT, false, String::new());
                }
                self.teardown_all_workers("logout", "", &ctx).await;
                // The Owner stays: `logout` signs this machine's Claude Code out, nothing more. Clearing
                // the Owner left every machine dropping all messages as `no-owner`, and `login` in the
                // channel along with them (seen 2026-11-28)
                self.sign_in.signing_out = false;
                ctx.info("bridge", "logout: signed out; Owner kept");
                let machine = &self.machine_name;
                self.post(
                    &channel,
                    &thread_ts,
                    crate::t!(
                        "Signed out of Claude Code on *{machine}*. Send `login` to sign in again.",
                        "*{machine}* の Claude Code からサインアウトしました。また使うときは `login` と送ってサインインしてください。"
                    ),
                    &key,
                );
            }
            CmdFx::SpawnScreen { outcome, what, key, session_id } => {
                let ctx = LogCtx::default();
                match outcome {
                    // Only news while the agent never took its first message. One that started and later
                    // exited is someone else's story (exit / logout / the recovery paths), and a window the
                    // watch merely lost sight of (the process is still there) isn't an exit at all
                    SpawnOutcome::Exited => {
                        let window = self
                            .workers
                            .warm(&session_id)
                            .and_then(|h| h.window_id.clone());
                        let name = crate::agent::SessionId::from(session_id.clone()).window_name();
                        // Not found while tmux is not answering is not gone
                        let gone = self.deps.agent.windows_known()
                            && self.deps.agent.pid_of(window.as_deref(), &name).is_none();
                        if !self.workers.is_starting(&session_id) || !gone {
                            return;
                        }
                        match key {
                            Some(key) => {
                                let ctx = LogCtx {
                                    session_id: Some(session_id.clone()),
                                    thread_key: Some(key.clone()),
                                };
                                let text = self.stopped_before_reading();
                                self.agent_never_started(&key, &session_id, text, &ctx);
                            }
                            // A warm pool agent: nobody is waiting on it. Refilling the pool is its own job
                            None => {
                                self.workers.clear_starting(&session_id);
                                ctx.error(
                                    "bridge",
                                    &format!("{what} exited before its first message (nobody waiting)"),
                                );
                            }
                        }
                    }
                    // Its window is closed: nothing gets it past that screen, and left there it would be
                    // handed the thread's next message too
                    SpawnOutcome::Stuck => {
                        if !self.workers.is_starting(&session_id) {
                            return;
                        }
                        let ctx = LogCtx { session_id: Some(session_id.clone()), thread_key: key.clone() };
                        ctx.error("bridge", &format!("{what} is stuck at a start-up screen — closing its window"));
                        let Some(key) = key else {
                            // Another one would end at the same screen
                            self.give_up_pool_agent(&session_id, "stuck at a start-up screen", &ctx);
                            return;
                        };
                        let name = crate::agent::SessionId::from(session_id.clone()).window_name();
                        let windows = self.windows_named(&name);
                        self.close_windows(&windows, &ctx);
                        let machine = &self.machine_name;
                        let text = crate::t!(
                            "Claude Code could not start on *{machine}*. It stopped at its first screen, and your message was not read. Send it again. If it still does not start, change the folder with `cd <folder>`.",
                            "*{machine}* の Claude Code が、最初の画面で止まって起動できませんでした。このメッセージはまだ読まれていません。もう一度送ってください。それでも起動しない時は、`cd <フォルダ>` で作業フォルダを変えてください。"
                        );
                        self.agent_never_started(&key, &session_id, text, &ctx);
                    }
                    // The pane is only a **suspicion**. Confirming it is the existing /usage watch's job,
                    // so just move its deadline into the past so the next flush checks. **Never use 0** —
                    // `usage_tick` uses it as the "first run, wait a bit" signal, so writing 0 not only
                    // skips the check but pushes the next probe 60 seconds out
                    SpawnOutcome::UsageLimited => {
                        ctx.error(
                            "bridge",
                            &format!(
                                "spawn screen of {what} reads like the USAGE-LIMIT modal — \
                                 asking the usage monitor to confirm against /usage now \
                                 (the pane alone does NOT gate the fleet)"
                            ),
                        );
                        self.usage_polled_at_ms = 1;
                    }
                    // No fleet gate (there is no `claude auth status` confirmation).
                    // Just say it. The Owner can send `login`
                    SpawnOutcome::LoginRequired => {
                        ctx.error(
                            "bridge",
                            &format!(
                                "spawn screen of {what} reads like the LOGIN screen — the worker \
                                 is stuck at it and no key clears it. NOT gating the fleet \
                                 (no auth-status confirmation here yet); telling the Owner"
                            ),
                        );
                        // **A warm agent at the sign-in screen leaves the pool and its window closes.**
                        // Kept, it looked ready (its hooks fire) and the next new thread was handed to an
                        // agent that can do nothing. The slot is given up rather than refilled every
                        // sweep into the same screen; a successful `login` refills it
                        if key.is_none() {
                            self.give_up_pool_agent(&session_id, "at the sign-in screen", &ctx);
                        }
                        self.post_notice(
                            &crate::t!(
                                "⚠️ An agent stopped at Claude's sign-in screen. Send `login` to sign in again.",
                                "⚠️ エージェントが Claude のサインイン画面で止まりました。 `login` と送ってサインインし直してください。"
                            ),
                            &ctx,
                        )
                        .await;
                    }
                    SpawnOutcome::Answered | SpawnOutcome::NoScreen => {}
                }
            }
        }
    }
}

impl UsageRow {
    /// The window in minutes this row is projected over (None for rows not projected).
    pub fn window_minutes(label: &str, session_minutes: i64) -> Option<i64> {
        let l = label.to_ascii_lowercase();
        if l.contains("current session") {
            Some(session_minutes)
        } else if l.contains("current week") {
            Some(UsageProjection::WEEK_MINUTES)
        } else {
            None
        }
    }
}

/// Inputs for `resume`.
pub struct ResumeInfo {
    pub session_id: Option<String>,
    /// Where the session's history lives (= the agent's startup cwd)
    pub cwd: Option<String>,
    /// No history found on disk → resuming will most likely fail
    pub transcript_missing: bool,
    /// An agent is alive in this thread right now → end it after handing the line over
    pub worker_running: bool,
}

impl ResumeInfo {
    /// The `resume` answer as Slack mrkdwn. The command to continue with is built by `agent`.
    pub fn render(&self, agent: &dyn Agent) -> String {
        let info = self;
        let Some(sid) = info.session_id.as_deref().filter(|s| !s.is_empty()) else {
            return crate::t!(
                "This thread has no session to resume yet. Send a message to start one first.",
                "このスレッドには、まだ再開できるセッションがありません。先にメッセージを送ってセッションを始めてください。"
            );
        };
        let cmd = agent.resume_command(info.cwd.as_deref().filter(|c| !c.is_empty()), sid);
        let mut lines = vec![
            crate::t!(
                "Run this to continue the session in your own terminal:",
                "手元の端末でセッションを続けるには、次を実行してください。"
            ),
            String::new(),
            "```".to_string(),
            cmd,
            "```".to_string(),
        ];
        if info.transcript_missing {
            lines.push(String::new());
            lines.push(crate::t!(
                "⚠️ This session's history isn't on disk, so resuming may fail.",
                "⚠️ このセッションの履歴がディスクに見つからないので、再開できないかもしれません。"
            ));
        }
        if info.worker_running {
            lines.push(String::new());
            lines.push(crate::t!(
                "The agent for this thread has been stopped so the session can continue there.",
                "続きを手元で進められるよう、このスレッドのエージェントは止めました。"
            ));
        }
        lines.join("\n")
    }
}

// ── `context` / `ctx` — this thread's own context breakdown ─
// **Reading** the output is `Pane::context_report` in `agent/claude.rs` (reading the screen and output
// is the agent implementation's job). What remains here is only **how to draw it** for Slack.

/// Parsed `/context` as Slack mrkdwn: a human-readable model name + a monospace usage bar + an aligned breakdown table.
/// The table ends with a **`Used space` total row** instead of the raw `Free space` row (to show the same "used" side
/// as the bar). The usage ratio prefers `100 − Free space` — one digit finer than the header's integer `4%`.
impl ContextReport {
    /// Like JS `parseFloat` — reads only the leading number (`"95.6%"` → 95.6). NaN if unreadable.
    /// No exponent notation: /context prints only decimal percentages and token counts.
    fn leading_f64(s: &str) -> f64 {
        let t = s.trim_start();
        let mut end = 0;
        let mut seen_dot = false;
        for (i, c) in t.char_indices() {
            match c {
                '+' | '-' if i == 0 => {}
                '.' if !seen_dot => seen_dot = true,
                _ if c.is_ascii_digit() => {}
                _ => break,
            }
            end = i + c.len_utf8();
        }
        t[..end].parse().unwrap_or(f64::NAN)
    }

    pub fn render(&self) -> String {
        let r = self;
        let mut lines = vec![
            crate::t!("📊 *Context Usage*", "📊 *コンテキストの使用量*"),
            model_label_shown(&r.model_label),
        ];

        let free_pct = r
            .categories
            .iter()
            .find(|(name, _, _)| name.eq_ignore_ascii_case("free space"))
            .map_or(f64::NAN, |(_, _, pct)| Self::leading_f64(pct));
        let used_pct = if free_pct.is_finite() {
            100.0 - free_pct
        } else {
            Self::leading_f64(&r.pct)
        };
        let used_int = if used_pct.is_finite() {
            used_pct.round() as i64
        } else {
            0
        };
        let (bar, used, total) = (UsageReport::bar(used_pct, 24), &r.used, &r.total);
        lines.push(crate::t!("`{bar}`  {used} / {total} ( {used_int}% used )", "`{bar}`  {used} / {total} ({used_int}% 使用)"));

        // Table: the consuming categories (raw Free space dropped) + a `Used space` total row
        let consumers: Vec<&ContextCategory> = r
            .categories
            .iter()
            .filter(|(name, _, _)| !name.eq_ignore_ascii_case("free space"))
            .collect();
        let used_row_pct = if used_pct.is_finite() {
            format!("{used_pct:.1}%")
        } else {
            r.pct.clone()
        };
        // Names in the thread's language. Widths in monospace columns: a Japanese letter takes two
        let consumers: Vec<(String, &String, &String)> = consumers.iter().map(|(n, t, p)| (context_category_name(n), t, p)).collect();
        let total_name = crate::t!("Used space", "使用中の合計");
        let cols = |s: &str| s.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum::<usize>();
        let width = |min: usize, f: &dyn Fn(&(String, &String, &String)) -> String, own: &str| {
            consumers.iter().map(|c| cols(&f(c))).chain([min, cols(own)]).max().unwrap_or(min)
        };
        let name_w = width(10, &|c| c.0.clone(), &total_name);
        let tok_w = width(6, &|c| c.1.to_string(), &r.used);
        let pct_w = width(5, &|c| c.2.to_string(), &used_row_pct);
        let pad = |s: &str, w: usize, right: bool| {
            let fill = " ".repeat(w.saturating_sub(cols(s)));
            if right { format!("{fill}{s}") } else { format!("{s}{fill}") }
        };
        let row = |n: &str, t: &str, p: &str| format!("{}  {}  {}", pad(n, name_w, false), pad(t, tok_w, true), pad(p, pct_w, true));
        let divider = "─".repeat(name_w + tok_w + pct_w + 4);

        let mut body = vec![
            "```".to_string(),
            row(&crate::t!("Category", "項目"), &crate::t!("Tokens", "トークン"), "%"),
            divider.clone(),
        ];
        body.extend(consumers.iter().map(|(n, t, p)| row(n, t, p)));
        body.push(divider);
        body.push(row(&total_name, &r.used, &used_row_pct));
        body.push("```".to_string());
        lines.push(body.join("\n"));
        lines.join("\n")
    }
}

/// `/context`'s model line (`Opus 4.8（1M context）`) with its window size in the thread's language:
/// `Opus 4.8 (コンテキスト 1M)`. The model's name stays as Claude Code wrote it.
fn model_label_shown(label: &str) -> String {
    if crate::i18n::lang() != crate::i18n::Lang::Ja {
        return label.to_string();
    }
    // The last bracket pair, full-width or not: `<size> context` inside it
    let Some(open) = label.rfind(['（', '(']) else { return label.to_string() };
    let rest = &label[open..];
    let first = rest.chars().next().map_or(0, char::len_utf8);
    let Some(close) = rest.find(['）', ')']) else { return label.to_string() };
    let inner = rest[first..close].trim();
    let Some(size) = inner.strip_suffix("context").map(str::trim).filter(|s| !s.is_empty() && !s.contains(' ')) else {
        return label.to_string();
    };
    let after = &rest[close + rest[close..].chars().next().map_or(0, char::len_utf8)..];
    format!("{} (コンテキスト {size}){after}", label[..open].trim_end())
}

/// A `/context` category in the thread's language (Claude Code's own names; one it adds later stays as it is).
fn context_category_name(name: &str) -> String {
    let ja = match name.to_ascii_lowercase().as_str() {
        "system prompt" => "システムプロンプト",
        "system tools" => "システムのツール",
        "mcp tools" => "MCP のツール",
        "custom agents" => "カスタムエージェント",
        "memory files" => "メモリのファイル",
        "skills" => "スキル",
        "messages" => "会話",
        "autocompact buffer" => "自動圧縮の予備",
        _ => return name.to_string(),
    };
    crate::t!("{name}", "{ja}")
}

// ── `usage` / `usg` — summary of the account's subscription limits ────
// Usage for the **bot account**, not per thread. No burn-rate projection
// in this implementation — label + bar + `Resets …`.

// **Reading** the limit rows is `Pane::usage_rows` in `agent/claude.rs`. This is only how they are drawn.

// ── `compact` — drawing the progress line ─────────────
// **Reading** the pane during compaction is `Pane::compact_progress` in `agent/claude.rs`.

/// Width of the drawn bar, and of the glowing window that sweeps across it.
const CELLS: usize = 24;
const WINDOW: usize = 5;

/// Compaction state as a Slack progress line. A 🗜️ label + elapsed time, and if the pane shows a real %, a
/// **determinate** bar filled to it (the % goes **after** the bar — matching the real TUI's bar line `▐▏███…░ 31%`).
/// Without a %, fall back to the token count and an indeterminate bar whose glowing window moves (and wraps) with elapsed seconds.
impl CompactProgress {
    pub fn render(&self) -> String {
        let p = self;
        let s = p.seconds.unwrap_or(0);
        let elapsed = match p.seconds {
            None => String::new(),
            Some(_) if s >= 60 => format!(" {}m{}s", s / 60, s % 60),
            Some(_) => format!(" {s}s"),
        };
        if let Some(pct) = p.percent {
            // Determinate: the same bar /usage draws, with the % after it
            let pct = pct.min(100);
            let bar = UsageReport::bar(f64::from(pct), CELLS);
            return crate::t!(
                "🗜️ Compacting the context…{elapsed}\n`{bar}` {pct}%",
                "🗜️ コンテキストを圧縮中…{elapsed}\n`{bar}` {pct}%"
            );
        }
        // Indeterminate: a glowing window sweeping over the bar with elapsed seconds
        let tok = match &p.tokens {
            // No arrow → an **empty string**. `Option<char>`'s default is `'\0'`, so it can't be used
            Some(t) => format!(
                " · {}{t} tokens",
                p.tokens_dir.map(String::from).unwrap_or_default()
            ),
            None => String::new(),
        };
        let pos = s as usize % CELLS;
        let bar: String = (0..CELLS)
            .map(|i| {
                if (i + CELLS - pos) % CELLS < WINDOW {
                    '█'
                } else {
                    '░'
                }
            })
            .collect();
        crate::t!(
            "🗜️ Compacting the context…{elapsed}{tok}\n`{bar}`",
            "🗜️ コンテキストを圧縮中…{elapsed}{tok}\n`{bar}`"
        )
    }
}

/// What's needed to draw the `/usage` answer.
///
/// If `projection` is set, a burn-rate projection line is added
/// (placed right after `Resets …`).
/// One limit of `/usage`, ready to show ([`UsageReport::limits`]).
pub struct Limit {
    pub label: String,
    pub bar: String,
    pub pct: String,
    pub full: bool,
    /// When it resets, `12/06 16:30 JST`.
    pub reset: Option<String>,
    /// When it is expected to be used up at this pace, `12/11 04:50 JST`.
    pub hit: Option<String>,
    /// The reset as a moment (epoch ms, rounded like `reset`), when it could be read.
    pub reset_ms: Option<u64>,
}

impl Limit {
    /// `13% used - Resets 12/06 16:30 JST`. A used-up limit in the account list says when it comes
    /// back instead (`back_at`): `100% 使用 - 12/08 15:00 JST に戻る`.
    pub fn used_line(&self, back_at: bool) -> String {
        let n = &self.pct;
        let mut line = crate::t!("{n}% used", "{n}% 使用");
        if let Some(when) = &self.reset {
            line.push_str(&if back_at && self.full {
                crate::t!(" - back at {when}", " - {when} に戻る")
            } else {
                crate::t!(" - Resets {when}", " - {when} にリセット")
            });
        }
        line
    }
}

pub struct UsageReport<'a> {
    pub rows: &'a [UsageRow],
    /// `(now, window_minutes)` — the window used for the "Current session" row (normally 300).
    /// The "Current week" row uses `USAGE_WEEK_WINDOW_MINUTES`.
    pub projection: Option<(WallClock, i64)>,
}

impl UsageReport<'_> {
    /// The blocks' texts, one limit per paragraph (for tests).
    #[cfg(test)]
    pub fn render(&self) -> String {
        let (_, blocks) = self.blocks(None);
        blocks.as_array().unwrap().iter().map(|b| b["text"]["text"].as_str().unwrap().to_string()).collect::<Vec<_>>().join("\n\n")
    }

    /// The answer to `usg` as Slack blocks: a title, then **one section per limit** (the gap between
    /// blocks keeps the limits apart; the Owner chose it over a blank line), each a bold name and
    /// `<bar> 10% used - Resets 12/06 16:30 JST`, with the expected hit below when at risk.
    /// Returns (notification text with the same contents, blocks). `account` is named in the title.
    pub fn blocks(&self, account: Option<&str>) -> (String, serde_json::Value) {
        let head = crate::t!("Claude Code usage", "Claude Code の利用量");
        let title = match account {
            Some(a) => format!("📊 *{head}* ・ `{a}`"),
            None => format!("📊 *{head}*"),
        };
        let mut text = vec![match account {
            Some(a) => format!("{head} ({a})"),
            None => head.clone(),
        }];
        let mut blocks = vec![serde_json::json!({"type": "section", "text": {"type": "mrkdwn", "text": title}})];
        for l in self.limits() {
            let line = l.used_line(false);
            let hit = l.hit.as_ref().map(|when| crate::t!("- Expected to reach limit at : {when}", "- このペースだと {when} ごろに上限に達します"));
            let mut body = format!("*{}*\n`{}` {line}", l.label, l.bar);
            text.push(format!("{} {line}", l.label));
            if let Some(h) = hit {
                body.push_str(&format!("\n{h}"));
                text.push(h.trim_start_matches("- ").to_string());
            }
            blocks.push(serde_json::json!({"type": "section", "text": {"type": "mrkdwn", "text": body}}));
        }
        (text.join(crate::t!(". ", "。").as_str()), serde_json::Value::Array(blocks))
    }

    /// Each limit as it is shown: name in the thread's language, a 24-wide bar, and the reset and
    /// expected hit as `12/06 16:30 JST` (the reset up to the next 5 minutes, `11:59` → `12:00`).
    pub fn limits(&self) -> Vec<Limit> {
        let now_ms = crate::clock::now_ms();
        // `12/06 16:30 JST`: the form the Owner wrote for these answers (24-hour, the zone's short name)
        let at = |clock: &WallClock, ms: u64| format!("{} {}", clock.format("%m/%d %H:%M"), crate::clock::zone_abbrev_at(ms));
        self.rows
            .iter()
            .map(|r| {
                let pct: f64 = r.pct.parse().unwrap_or(0.0);
                let label = match crate::i18n::lang() {
                    crate::i18n::Lang::Ja => crate::bridge::accounts::short_limit(&r.label),
                    crate::i18n::Lang::En => r.label.clone(),
                };
                let reset_ms = (!r.reset.is_empty())
                    .then(|| WallClock::parse_reset_epoch(&r.reset, now_ms).map(crate::bridge::limits::round_up))
                    .flatten();
                let reset = (!r.reset.is_empty()).then(|| match reset_ms {
                    Some(ms) => at(&WallClock::here(ms), ms),
                    None => crate::clock::reset_text_here(&r.reset),
                });
                // A used-up limit has nothing left to be used up
                let hit = (pct < 100.0)
                    .then_some(self.projection)
                    .flatten()
                    .and_then(|(now, w)| {
                        UsageRow::window_minutes(&r.label, w)
                            .zip(WallClock::parse_reset_here(&r.reset, &now))
                            .map(|(window, reset)| UsageProjection::of(pct, &reset, &now, window))
                            .filter(|p| p.enough_data && p.at_risk)
                            .and_then(|p| p.projected_hit)
                    })
                    .map(|h| at(&h, now_ms));
                Limit { label, bar: Self::bar(pct, 24), pct: r.pct.clone(), full: pct >= 100.0, reset, hit, reset_ms }
            })
            .collect()
    }

    /// A 0–100 percentage as a fixed-width unicode bar (a copy of the /usage TUI screen).
    pub(crate) fn bar(pct: f64, width: usize) -> String {
        let p = if pct.is_finite() {
            pct.clamp(0.0, 100.0)
        } else {
            0.0
        };
        let filled = (p / 100.0 * width as f64).round() as usize;
        "█".repeat(filled) + &"░".repeat(width - filled)
    }
}

/// `help`'s sections for the commands in this file: (title, [(trigger, description)]).
/// The values `model` / `effort` / `mode` take come from the agent.
pub(super) fn help_sections(agent: &dyn Agent) -> Vec<(String, Vec<(String, String)>)> {
    let choice = |verb: &str, values: &[&str]| format!("{verb} [{}]", values.join("|"));
    vec![
        (
            crate::t!("In the threads", "スレッドで"),
            vec![
                ("stop".to_string(), crate::t!("stop the current turn (a 🛑 reaction works too)", "実行中のターンを止める(🛑 のリアクションでも可)")),
                ("exit / bye".to_string(), crate::t!("end this thread's agent; your next message resumes it", "このスレッドのエージェントを終える。次に書けば再開する")),
                ("done".to_string(), crate::t!("the same, and mark the thread done (✅)", "同じく終えて、スレッドを完了にする(✅)")),
                ("compact".to_string(), crate::t!("compact the context, with a progress bar", "コンテキストを圧縮する(進捗バー付き)")),
                (choice("model", agent.models()), crate::t!("show or switch the model", "モデルを見る・切り替える")),
                (choice("effort", agent.effort_levels()), crate::t!("show or set the effort level", "effort を見る・決める")),
                (choice("mode", agent.modes()), crate::t!("show or switch the permission mode", "権限モードを見る・切り替える")),
                ("context / ctx".to_string(), crate::t!("show this agent's context usage", "このエージェントのコンテキストの使用量")),
                ("resume".to_string(), crate::t!("show the command to continue this session in your own terminal (stops the agent here)", "このセッションを手元の端末で続けるコマンドを出す(ここのエージェントは止める)")),
            ],
        ),
        (
            crate::t!("Account", "アカウント"),
            vec![
                (crate::t!("login [name]", "login [名前]"), crate::t!("sign in to an account (no name: the one this channel uses; a new name adds an account)", "アカウントにサインインする(名前が無ければ、このチャンネルが使うアカウント。新しい名前ならアカウントを足す)")),
                (crate::t!("logout [name]", "logout [名前]"), crate::t!("sign out and stop the conversations running on that account (no name: the one this channel uses)", "サインアウトして、そのアカウントで動いている会話を止める(名前が無ければ、このチャンネルが使うアカウント)")),
                ("account".to_string(), crate::t!("list the accounts: email, sign-in, channels using it, usage", "アカウントの一覧(メール・サインイン・使っているチャンネル・利用量)")),
                (crate::t!("account <name>", "account <名前>"), crate::t!("use that account for new conversations in this channel", "このチャンネルの新しい会話を、そのアカウントで動かす")),
                ("usage / usg".to_string(), crate::t!("show your Claude subscription usage", "Claude のサブスクリプションの利用量")),
            ],
        ),
    ]
}

/// What a person's `exit` (or `done`) posts in the thread: what ended, and that it is not gone —
/// "Ended the session" alone read as final, and nobody could tell that writing again picks it up.
pub(in crate::bridge) fn exit_line(done: bool) -> String {
    match done {
        true => crate::t!(
            "Thread done and session exited. To continue, write here again.",
            "このスレッドを完了にして、セッションを終えました。続けるときは、ここにまた書いてください。"
        ),
        false => crate::t!(
            "Session exited. To continue, write here again.",
            "セッションを終えました。続けるときは、ここにまた書いてください。"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // The drawing test calls one reader (`renders_context_report`). The parser's own net
    // lives in `mod tests` of `agent/claude.rs`.
    use crate::agent::screen::Pane;

    #[test]
    fn only_a_code_is_read_as_the_sign_in_code() {
        let code = "PwjqVahVDDuJLYaVCRaZ#XqSukjgt3MWXEdKHh";
        for (text, there, elsewhere) in [
            (code.to_string(), Some(code), Some(code)),
            (format!("this is it: {code}"), Some(code), None),
            ("PwjqVahVDDuJLYaVCRaZ".into(), Some("PwjqVahVDDuJLYaVCRaZ"), None),
            ("never mind".into(), None, None),
            ("login personal".into(), None, None),
            ("https://example.com/some/long/page#part".into(), None, None),
            ("次の会話です。返事をください".into(), None, None),
        ] {
            assert_eq!(pasted_code(&text, true), there, "{text}");
            assert_eq!(pasted_code(&text, false), elsewhere, "{text}");
        }
    }

    #[test]
    fn the_login_failure_report_masks_the_pasted_code() {
        let code = "PwjqVahVDDuJLYaVCRaZ#XqSukjgt3MWXEdKHh";
        let screen = "Paste code here if prompted > PwjqVahVDDuJLYaVCRaZ#XqSukjgt3MWXEdKHh\nSigning in…";
        let report = login_screen_report(screen, code);
        assert!(!report.contains("PwjqVahVDDuJLYaVCRaZ"), "{report}");
        assert!(report.contains("Signing in…"), "{report}");
        // Only the code part showing (no #state) is masked too
        let half = login_screen_report("> PwjqVahVDDuJLYaVCRaZ", code);
        assert_eq!(half, "> ***");
        // Only the reason is shown, not the shell it ran in
        let failed = "me@box:~$ claude auth login\nPaste code here if prompted > nope\nLogin failed: Invalid code\nme@box:~$";
        assert_eq!(login_screen_report(failed, "nope"), "Login failed: Invalid code");
    }

    #[test]
    fn a_sign_in_that_cannot_start_says_why_and_what_next() {
        // No link appeared: show what the screen said, and the way round agentgw
        let r = login_not_started_reply(None, "claude auth login\nSomething new >", "dock", true, Some("personal"), "X=1 claude auth login");
        assert!(r.contains("no sign-in link appeared on *dock* within 20 seconds"), "{r}");
        assert!(r.contains("```\nclaude auth login\nSomething new >\n```"), "{r}");
        assert!(r.contains("Send `login personal` to try again.\nIf it fails the same way"), "{r}");
        assert!(r.contains("then send `login personal` here.\n```\nX=1 claude auth login\n```"), "{r}");
        // The session would not open: the error, no empty screen box
        let r = login_not_started_reply(Some("tmux: no server"), "", "dock", true, None, "claude auth login");
        assert!(r.contains("would not open (tmux: no server)"), "{r}");
        assert!(!r.contains("The sign-in screen said"), "{r}");
        assert!(r.contains("Send `login` to try again"), "{r}");
        assert!(r.contains("```\nclaude auth login\n```"), "{r}");
    }

    fn sample_now() -> WallClock {
        WallClock::new(2026, 7, 29, 13, 0).expect("valid wall clock")
    }

    #[test]
    fn resume_report_variants() {
        let agent = crate::agent::fake::FakeAgent::default();
        let none = ResumeInfo {
            session_id: None,
            cwd: None,
            transcript_missing: false,
            worker_running: false,
        };
        assert!(
            none.render(&agent)
                .starts_with("This thread has no session to resume yet")
        );
        let full = ResumeInfo {
            session_id: Some("sid-1".into()),
            cwd: Some("/repo".into()),
            transcript_missing: true,
            worker_running: true,
        };
        let out = full.render(&agent);
        assert!(out.contains("cd /repo && claude --resume sid-1"));
        assert!(out.contains("⚠️ This session's history isn't on disk"));
        assert!(out.contains("The agent for this thread has been stopped"));
    }

    const CONTEXT_RAW: &str = "\
some preamble\n\n**Model:** claude-opus-4-8[1m]\n**Tokens:** 43.8k / 1m (4%)\n\n\
### Estimated usage by category\n\n| Category | Tokens | % |\n| --- | --- | --- |\n\
| System prompt | 3.2k | 0.3% |\n| Messages | 40.6k | 4.1% |\n| Free space | 956k | 95.6% |\n\n\
### Custom Agents\nignored\n";

    /// Net for the drawing side. The **reading side**'s (`Pane::context_report`) net lives in `agent/claude.rs`.
    #[test]
    fn renders_context_report() {
        let r = Pane::new(CONTEXT_RAW).context_report().unwrap();
        let out = r.render();
        assert!(out.starts_with("📊 *Context Usage*\nOpus 4.8（1M context）"));
        assert!(out.contains("43.8k / 1m ( 4% used )"));
        assert!(out.contains("Used space")); // total row
        assert!(!out.contains("Free space")); // the raw Free row is not shown
        // In a Japanese thread: the heading, "used" and the table's names
        let ja = crate::i18n::with(crate::i18n::Lang::Ja, || r.render());
        println!("{ja}");
        assert!(ja.starts_with("📊 *コンテキストの使用量*\n"), "{ja}");
        assert!(ja.contains("43.8k / 1m (4% 使用)") && ja.contains("項目") && ja.contains("使用中の合計"), "{ja}");
        assert!(ja.contains("\nOpus 4.8 (コンテキスト 1M)\n"), "{ja}");
        assert!(!ja.contains("Used space") && !ja.contains("Category") && !ja.contains("System prompt"), "{ja}");
    }

    #[test]
    fn renders_usage_report() {
        let rows = vec![UsageRow {
            label: "Current week (all models)".into(),
            pct: "66".into(),
            reset: "Aug 1 at 9am".into(),
        }];
        crate::clock::set_owner_zone("Asia/Tokyo");
        let out = UsageReport {
            rows: &rows,
            projection: None,
        }
        .render();
        assert!(out.starts_with("📊 *Claude Code usage*"), "{out}");
        assert!(out.contains("*Current week (all models)*"));
        assert!(out.contains("66% used"));
        assert!(out.contains("66% used - Resets 08/01 ") && out.contains(":00 JST"), "{out}");
        assert!(!crate::bridge::turn::tests::has_am_pm(&out), "{out}");
        let ja = crate::i18n::with(crate::i18n::Lang::Ja, || UsageReport { rows: &rows, projection: None }.render());
        assert!(ja.starts_with("📊 *Claude Code の利用量*"), "{ja}");
        assert!(ja.contains("*1週間*") && ja.contains("66% 使用 - 08/01 ") && ja.contains(":00 JST にリセット"), "{ja}");
        assert!(!crate::bridge::turn::tests::has_am_pm(&ja), "{ja}");
        assert_eq!(
            UsageReport::bar(50.0, 24),
            format!("{}{}", "█".repeat(12), "░".repeat(12))
        );
        // Out of range is clamped; a 0% row prints no Resets line
        assert_eq!(UsageReport::bar(150.0, 10), "█".repeat(10));
        assert_eq!(UsageReport::bar(-5.0, 10), "░".repeat(10));
        let zero = vec![UsageRow {
            label: "Current session".into(),
            pct: "0".into(),
            reset: String::new(),
        }];
        assert!(
            !UsageReport {
                rows: &zero,
                projection: None
            }
            .render()
            .contains("Resets")
        );
    }

    /// Not a check: prints `usg`'s answer for the rows Owner saw on 2026-12-06 12:39 JST.
    /// `cargo test --lib show_the_usage_answer -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn show_the_usage_answer() {
        crate::clock::set_owner_zone("Asia/Tokyo");
        let row = |l: &str, p: &str, r: &str| UsageRow { label: l.into(), pct: p.into(), reset: r.into() };
        let rows = vec![
            row("Current session", "13", "Dec 6, 4:29pm (Asia/Tokyo)"),
            row("Current week (all models)", "18", "Dec 12, 11:59am (Asia/Tokyo)"),
            row("Current week (Fable)", "0", "Dec 12, 12pm (Asia/Tokyo)"),
        ];
        for lang in [crate::i18n::Lang::Ja, crate::i18n::Lang::En] {
            let now = WallClock::new(2026, 12, 6, 12, 39).unwrap();
            let (text, blocks) = crate::i18n::with(lang, || UsageReport { rows: &rows, projection: Some((now, 300)) }.blocks(Some("default")));
            println!("==== {lang:?}\n{}", serde_json::json!({"text": text, "blocks": blocks}));
        }
    }

    /// `usg` is one section per limit, no blank lines (the gap between blocks keeps them apart), and
    /// the notification text carries the same numbers (Owner's choice, 2026-12-06).
    #[test]
    fn usage_answer_is_one_section_per_limit() {
        crate::clock::set_owner_zone("Asia/Tokyo");
        let row = |l: &str, p: &str, r: &str| UsageRow { label: l.into(), pct: p.into(), reset: r.into() };
        // Claude Code names 11:59 for a reset on the hour: shown as 12:00, like the other rows
        let rows = vec![row("Current session", "10", "Dec 6, 4:29pm (Asia/Tokyo)"), row("Current week (all models)", "18", "Dec 12, 11:59am (Asia/Tokyo)")];
        let (text, blocks) = crate::i18n::with(crate::i18n::Lang::Ja, || UsageReport { rows: &rows, projection: None }.blocks(Some("default")));
        let b = blocks.as_array().unwrap();
        assert_eq!(b.len(), 3, "a title and one section per limit");
        assert_eq!(b[1]["text"]["text"], "*5時間*\n`██░░░░░░░░░░░░░░░░░░░░░░` 10% 使用 - 12/06 16:30 JST にリセット");
        assert!(b.iter().all(|x| !x["text"]["text"].as_str().unwrap().contains("\n\n")));
        assert_eq!(text, "Claude Code の利用量 (default)。5時間 10% 使用 - 12/06 16:30 JST にリセット。1週間 18% 使用 - 12/12 12:00 JST にリセット");
        let (en, _) = crate::i18n::with(crate::i18n::Lang::En, || UsageReport { rows: &rows, projection: None }.blocks(None));
        assert_eq!(en, "Claude Code usage. Current session 10% used - Resets 12/06 16:30 JST. Current week (all models) 18% used - Resets 12/12 12:00 JST");
        assert!(!crate::bridge::turn::tests::has_am_pm(&en));
    }

    #[test]
    fn usage_report_appends_projection_line_only_when_at_risk() {
        let rows = vec![UsageRow {
            label: "Current session".into(),
            pct: "40".into(),
            reset: "5:30pm".into(),
        }];
        let out = UsageReport {
            rows: &rows,
            projection: Some((sample_now(), 300)),
        }
        .render();
        // 24-hour, with the zone's short name, like the `Resets` line above it
        assert!(out.contains("- Expected to reach limit at : 07/29 13:45 "), "{out}");
        assert!(!crate::bridge::turn::tests::has_am_pm(&out), "{out}");

        // Nothing is added to rows that can't be projected or aren't at risk
        let calm = vec![UsageRow {
            label: "Current session".into(),
            pct: "6".into(),
            reset: "5:30pm".into(),
        }];
        assert!(
            !UsageReport {
                rows: &calm,
                projection: Some((sample_now(), 300))
            }
            .render()
            .contains("Expected to reach limit")
        );
        let unknown = vec![UsageRow {
            label: "Current month".into(),
            pct: "40".into(),
            reset: "5:30pm".into(),
        }];
        assert!(
            !UsageReport {
                rows: &unknown,
                projection: Some((sample_now(), 300))
            }
            .render()
            .contains("Expected to reach limit")
        );
        // The week row is judged over a 7-day window (using the session window misjudges it)
        assert_eq!(
            UsageRow::window_minutes("Current week (Fable)", 300),
            Some(UsageProjection::WEEK_MINUTES)
        );
        assert_eq!(UsageRow::window_minutes("Current session", 300), Some(300));
        assert_eq!(UsageRow::window_minutes("Current month", 300), None);
    }

    #[test]
    fn compact_progress_without_an_arrow_renders_no_nul() {
        // A driver can build a state holding only tokens (all fields are pub). The arrow must fall back to an empty string;
        // mixing in `Option<char>::unwrap_or_default()`'s `'\0'` would leak an invisible NUL to Slack
        let p = CompactProgress {
            active: true,
            seconds: Some(3),
            tokens: Some("876".into()),
            tokens_dir: None,
            percent: None,
        };
        let out = p.render();
        assert!(!out.contains('\0'));
        assert!(out.starts_with("🗜️ Compacting the context… 3s · 876 tokens\n"));
        // If there is an arrow it goes right before the number (no space in between)
        let with_dir = CompactProgress {
            tokens_dir: Some('↑'),
            ..p
        };
        assert!(
            with_dir
                .render()
                .starts_with("🗜️ Compacting the context… 3s · ↑876 tokens\n")
        );
    }
}

