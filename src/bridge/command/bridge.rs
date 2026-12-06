//! Commands aimed at agentgw itself: status / pwd and the Owner commands
//! (warm / set-home / allow-bot / remove-bot).

use crate::bridge::turn::Reason;
use super::Target;
use crate::agent::SessionId;
use crate::chat::InboundMsg;
use crate::bridge::state::{self as bridge};
use crate::log::LogCtx;
use crate::chat::ThreadKey;
use crate::bridge::{Bridge, Host};
use std::collections::HashMap;

impl Bridge {
    /// `status`. Lists only agents that are **actually running** —
    /// whether one is alive is answered solely by the claude pid in tmux (the real thing, not memory).
    /// Slack lookups (permalink / channel name) happen outside the select loop.
    pub(super) fn user_status(&self, msg: &InboundMsg, key: &ThreadKey, root_ts: &str, ctx: &LogCtx) {
        let mut threads: Vec<StatusThread> = Vec::new();
        // The windows are listed **once**. Asking tmux per record cost one process each: with 1,293
        // records holding a session that was 3.6 s, during which this loop held up every other event
        let rows = self.deps.agent.windows();
        let pid_of = |id: Option<&str>, name: &str| {
            rows.iter()
                .find(|r| id.is_some_and(|id| id == r.id))
                .or_else(|| rows.iter().find(|r| r.name == name))
                .map(|r| r.pid)
        };
        for (tts, e) in &self.threads.entries {
            let (Some(channel_id), Some(sid)) = (e.channel_id.clone(), e.agent_id.as_deref())
            else {
                continue;
            };
            let h = self.workers.warm(sid);
            let window = SessionId::from(sid.to_string()).window_name();
            let alive = pid_of(h.and_then(|h| h.window_id.as_deref()), &window);
            if alive.is_none() {
                continue;
            }
            // Idle is measured from the transcript mtime = the last time it **actually worked**.
            // An inherited agent that has not sent a hook yet is looked up by session id
            let remembered = h.and_then(|h| h.transcript_path.clone());
            let last_activity_ms = self
                .deps.agent
                .last_activity_ms(remembered.as_deref(), sid)
                .unwrap_or(0);
            threads.push(StatusThread {
                channel_id,
                thread_ts: tts.clone(),
                // **The link goes to the newest message we saw, not the thread's first.** Slack's
                // permalink for a reply carries the root in `thread_ts`, so it opens the same thread
                // already scrolled down. Older records have no such ts and still link to the root
                link_ts: e.last_ts.clone().unwrap_or_else(|| tts.clone()),
                last_activity_ms,
                permalink: None,
                topic: e.last_text.clone().or_else(|| e.topic.clone()),
            });
        }
        ctx.debug(
            "bridge",
            &format!(
                "status: {} live thread(s) of {} recorded",
                threads.len(),
                self.threads.entries.len()
            ),
        );
        let (api, channel, root, key) = (
            self.deps.slack.clone(),
            msg.channel.clone(),
            root_ts.to_string(),
            key.clone(),
        );
        // $HOME is for folding paths into `~`. Host::home() is
        // "where an agent without a route starts", a different thing, so don't mix them here
        let home = crate::state_dir::home_env().unwrap_or_default();
        // `self` cannot be carried into a 'static spawn — build the whole picture here and move it in.
        // Every channel handed to this machine, plus any that has something running (DMs have no route)
        let mut ids: Vec<String> = self
            .access
            .routes
            .iter()
            .filter(|(_, r)| r.bridge.as_deref().is_none_or(|b| b == self.machine_name))
            .map(|(ch, _)| ch.clone())
            .collect();
        for t in &threads {
            if !ids.contains(&t.channel_id) {
                ids.push(t.channel_id.clone());
            }
        }
        let agent_home = Host::home();
        let mut channels: Vec<StatusChannel> = ids
            .into_iter()
            .map(|channel_id| {
                let folder = self.access.repo_path(&channel_id, &agent_home).0;
                let mine: Vec<StatusThread> = threads
                    .iter()
                    .filter(|t| t.channel_id == channel_id)
                    .cloned()
                    .collect();
                StatusChannel {
                    notices: false,
                    warm_on: self
                        .access
                        .routes
                        .get(&channel_id)
                        .and_then(|r| r.warm)
                        .unwrap_or(false),
                    threads: mine,
                    folder,
                    name: None,
                    channel_id,
                }
            })
            .collect();
        // The gateway handles every channel nobody was assigned, so it asks Slack which ones the bot is in
        let gateway_fills_in = self.machines_now.is_some();
        let assigned_elsewhere: Vec<String> = self
            .access
            .routes
            .iter()
            .filter(|(_, r)| r.bridge.as_deref().is_some_and(|b| b != self.machine_name))
            .map(|(ch, _)| ch.clone())
            .collect();
        let home_channel = self.access.home_channel.clone();
        // Busy channels first, then by id — the same shape every time it is asked
        channels.sort_by(|a, b| {
            b.threads
                .len()
                .cmp(&a.threads.len())
                .then(a.channel_id.cmp(&b.channel_id))
        });
        // Where we sit in the fleet. Read here (the spawn below can't hold `self`): the gateway asks its
        // own link server, a machine reads the link it keeps
        let machine = self.machine_name.clone();
        let role = match (&self.machines_now, &self.link) {
            (Some(connected), _) => {
                let live = connected();
                // Machines we know of from the assignments too, so one that is away still shows (in red)
                let mut names: Vec<String> = live.clone();
                for id in self.access.routes.values().filter_map(|r| r.bridge.clone()) {
                    if id != machine && !names.contains(&id) {
                        names.push(id);
                    }
                }
                names.sort();
                StatusRole::Gateway {
                    machines: names
                        .into_iter()
                        .map(|name| {
                            let online = live.contains(&name);
                            (name, online)
                        })
                        .collect(),
                }
            }
            (None, Some(link)) => StatusRole::Machine {
                gateway: link.gateway.clone(),
                address: link.address.clone(),
                online: link.up.load(std::sync::atomic::Ordering::SeqCst),
            },
            (None, None) => StatusRole::Alone,
        };
        // The report hits Slack once per thread to resolve permalinks and channel names — show a shimmer while waiting
        let thinking =
            self.presence_hold(&key, Reason::Command("status"));
        let (slack, clock) = (self.deps.slack.clone(), self.deps.clock.clone());
        crate::i18n::spawn(async move {
            let _thinking = thinking; // Drop = clear. It goes away whichever path exits
            let ctx = LogCtx {
                session_id: None,
                thread_key: Some(key.clone()),
            };
            // Resolve each channel name only once (one conversation can have many threads)
            if gateway_fills_in {
                match slack.bot_channels().await {
                    Ok(in_slack) => {
                        for (id, name) in in_slack {
                            if assigned_elsewhere.contains(&id)
                                || channels.iter().any(|c| c.channel_id == id)
                            {
                                continue;
                            }
                            channels.push(StatusChannel {
                                channel_id: id,
                                name: (!name.is_empty()).then(|| format!("#{name}")),
                                folder: agent_home.clone(),
                                warm_on: false,
                                threads: vec![],
                                notices: false,
                            });
                        }
                    }
                    Err(e) => ctx.error("bridge", &format!("status: could not list the bot's channels: {e}")),
                }
            }
            for c in &mut channels {
                c.notices = home_channel.as_deref() == Some(c.channel_id.as_str());
            }
            // **All the lookups go out at once**, with the memory read beside them. One after another
            // they were a round trip each (about 30 on the gateway: 3.9 s); together they take about
            // the longest one. A channel the bot list already named is not asked again
            let links = futures_util::future::join_all(channels.iter().flat_map(|c| c.threads.iter()).map(|t| {
                let (slack, ctx) = (&slack, &ctx);
                async move {
                    slack.get_permalink(&t.channel_id, &t.link_ts).await.map_err(|e| {
                        ctx.debug("bridge", &format!("status: getPermalink failed for {}/{}: {e}", t.channel_id, t.thread_ts))
                    }).ok()
                }
            }));
            let mut unnamed: Vec<String> = channels.iter().filter(|c| c.name.is_none()).map(|c| c.channel_id.clone()).collect();
            unnamed.dedup();
            let names = futures_util::future::join_all(unnamed.iter().map(|id| {
                let slack = &slack;
                async move { (id.clone(), slack.channel_display_name(id).await) }
            }));
            // Reading every process takes a moment and blocks, so it runs off the event loop. Tests
            // do not read the real machine (it is slow, and its numbers are not theirs to check)
            let memory = async {
                if cfg!(test) {
                    None
                } else {
                    tokio::task::spawn_blocking(crate::memory::read).await.ok().flatten()
                }
            };
            let (links, names, memory) = tokio::join!(links, names, memory);
            let names: HashMap<String, Option<String>> = names.into_iter().collect();
            let mut links = links.into_iter();
            for c in &mut channels {
                for t in &mut c.threads {
                    t.permalink = links.next().flatten();
                }
                if let Some(n) = names.get(&c.channel_id) {
                    c.name = n.clone();
                }
            }
            let report = StatusReport {
                bridge_version: crate::build_label::LABEL.to_string(),
                machine,
                role,
                now_ms: clock.now_ms(),
                home,
                channels,
                memory,
            }
            .render();
            api.post_now(&channel, &root, report, &key).await;
        });
    }

    /// Move this thread to another folder **on this machine**.
    ///
    /// **The agent moves itself.** Claude Code's own `/cd` keeps the conversation, loads the new
    /// folder's `CLAUDE.md` and settings, and files the session where `--resume` will find it. Doing
    /// it by hand instead would mean copying the record to a directory whose name we can only guess
    /// at, and tearing the agent down to do it — for a move that never leaves the machine.
    ///
    /// The row is written only after the agent says it arrived, so a refusal leaves both where they
    /// were rather than pointing the record at a folder the agent is not in.
    async fn cd_here(&mut self, key: &ThreadKey, root_ts: &str, path: &str, ctx: &LogCtx) -> String {
        let machine = self.machine_name.clone();
        // **Not in the middle of a turn.** Typing into the box while the agent is working is how a
        // command ends up as part of the answer, so this waits like every other TUI command does
        if !self.ledger.pending(key).is_empty() {
            return crate::t!(
                "The agent is busy. Send `stop` first, then `cd`.",
                "エージェントが作業中です。`stop` で止めてから `cd` を送ってください。"
            );
        }
        // No agent running: nothing to tell. The row alone decides where the next one starts
        let Ok((target, _)) =
            self.tui_guard("cd", "recording it only", "refusing (busy)", key, root_ts, ctx)
        else {
            self.record_thread_cwd(root_ts, path, ctx);
            return moved_here(&machine, path);
        };
        // Answer the trust prompt in the record, the way spawning already does, so `/cd` doesn't stop
        // on a modal nobody is watching
        let config_dir = self.thread_account(root_ts).ok().and_then(|(_, d)| d);
        if let Err(e) = self.deps.agent.pre_answer_dialogs_as(path, config_dir.as_deref()) {
            ctx.error("bridge", &format!("cd: could not pre-answer dialogs for {path}: {e}"));
        }
        if self.deps.agent.cd(&target, path, key, ctx).await != Some(true) {
            ctx.info("bridge", &format!("cd: the agent did not move to {path}"));
            return cd_refused(path);
        }
        self.record_thread_cwd(root_ts, path, ctx);
        moved_here(&machine, path)
    }

    /// Write down that this thread works in `path` from now on.
    fn record_thread_cwd(&mut self, root_ts: &str, path: &str, ctx: &LogCtx) {
        let mut entry = self.threads.get(root_ts).cloned().unwrap_or_default();
        entry.repo_path = Some(path.to_string());
        self.threads.upsert(root_ts, entry);
        if let Err(e) = self.threads.save() {
            ctx.error("bridge", &format!("threads.json save failed: {e}"));
        }
    }

    /// Where this thread works, for `pwd`.
    ///
    /// **This thread's own machine and folder, not its channel's.** The machine is simply this one:
    /// `pwd` is not answered by the gateway, it is delivered to whichever machine handles the thread,
    /// so the one running this *is* the answer. Reading it from the channel named the machine the
    /// thread used to be on, and reading it from the thread's row named nobody — that field is the
    /// gateway's copy and is never written on a machine (measured 2026-09-24: 0 of 32 rows).
    pub(super) fn pwd_answer(&mut self, msg: &InboundMsg, root_ts: &str) -> String {
        let (repo_path, _) = self.thread_cwd(root_ts, &msg.channel);
        PwdEntry {
            machine: self.machine_name.clone(),
            repo_path,
        }
        .render()
    }

    /// `cd` and `route` once the gateway is out of the picture — either there is none, or the target
    /// named a machine it has never heard of.
    ///
    /// A path with no machine in it is this machine's own business, and the two verbs part company
    /// here: `route` writes the channel's folder, `cd` moves this thread into it.
    ///
    /// `None` = the answer is already in the thread: the offer to create a missing folder.
    pub(super) async fn set_target(
        &mut self,
        msg: &InboundMsg,
        target: Target,
        for_thread: bool,
        dm: bool,
        key: &ThreadKey,
        root_ts: &str,
        ctx: &LogCtx,
    ) -> Option<String> {
        let typed = match target {
            Target::Usage => return Some(if for_thread { cd_usage() } else { route_usage() }),
            // Only the gateway knows the machines and answers these. Reaching a Bridge means there is
            // no gateway, or no such machine behind it
            Target::Machine { machine, .. } => {
                return Some(crate::t!(
                    "No machine named `{machine}` is connected. This machine works on its own.",
                    "`{machine}` という名前のマシンはつながっていません。このマシンは単独で動いています。"
                ));
            }
            Target::Path(typed) => typed,
        };
        // A DM has no route (its agent always starts at Home), so say so instead of silently
        // recording it. **Before the folder check**, or a DM would be offered a folder it can't use
        if !for_thread && (dm || !crate::chat::slack::SlackId::is_channel(&msg.channel)) {
            ctx.info(
                "bridge",
                &format!(
                    "slack-events: route refused — not a channel (dm={dm}) msg={}",
                    msg.ts
                ),
            );
            return Some(route_dm_refusal());
        }
        // No shell ever sees this path (tmux gets it as is), so `~` and relative paths are
        // resolved here, on the machine that runs this channel's agents
        let path = &bridge::absolute_project_path(&typed, &Host::home());
        if !self.deps.agent.workdir_exists(path) {
            ctx.info(
                "bridge",
                &format!("slack-events: no folder {path} here msg={}", msg.ts),
            );
            let offer = bridge::FolderOffer {
                channel: msg.channel.clone(),
                thread_ts: root_ts.to_string(),
                path: path.clone(),
                for_thread,
                machine: None,
            };
            return self.offer_folder(&offer, ctx).await;
        }
        Some(if for_thread {
            self.cd_here(key, root_ts, path, ctx).await
        } else {
            match self.set_channel_folder(&msg.channel, path, &msg.ts, root_ts, ctx) {
                Ok(said) | Err(said) => said,
            }
        })
    }

    /// Ask whether to create a folder that isn't here. `None` once the question is in the thread; if it
    /// couldn't be posted, the plain "no such folder" so the person still hears something.
    async fn offer_folder(&self, offer: &bridge::FolderOffer, ctx: &LogCtx) -> Option<String> {
        let question = offer.question(&self.machine_name);
        let blocks = crate::chat::slack::folder_offer_blocks(&question, &offer.encode());
        match self
            .deps
            .slack
            .post_blocks(&offer.channel, &question, blocks, Some(&offer.thread_ts))
            .await
        {
            Ok(_) => None,
            Err(e) => {
                ctx.error("bridge", &format!("could not post the folder offer: {e}"));
                Some(bridge::no_such_folder(&offer.path, &self.machine_name))
            }
        }
    }

    /// `route <path>` with the folder known to exist. `Err` carries the text for the Owner too —
    /// the difference is only whether anything changed.
    fn set_channel_folder(
        &mut self,
        channel: &str,
        path: &str,
        msg_ts: &str,
        root_ts: &str,
        ctx: &LogCtx,
    ) -> Result<String, String> {
        let op = bridge::AccessOp::SetRepo {
            channel: channel.to_string(),
            path: path.to_string(),
        };
        match self.access.apply(op) {
            Ok((access, message, warnings)) => {
                self.adopt_access(access, ctx);
                // No thread = nothing to say, just keep the gateway's copy current (`route`)
                self.ask_the_gateway(
                    crate::bridge::gateway::link::LinkFrame::ProjectSet {
                        channel: channel.to_string(),
                        thread_ts: String::new(),
                        result: Ok(path.to_string()),
                        thread_only: false,
                        missing: None,
                        created: false,
                    },
                    ctx,
                );
                ctx.info(
                    "bridge",
                    &format!("slack-events: route channel={channel} path={path} msg={msg_ts}"),
                );
                Ok(with_warnings(&message, &warnings))
            }
            // For a path that fails validation, the error text itself is what the Owner reads
            Err(e) => {
                ctx.error(
                    "bridge",
                    &format!("slack-events: route failed for {channel}:{root_ts}: {e}"),
                );
                Err(e)
            }
        }
    }

    /// Whether this thread has an agent running right now. A thread keeps its session id after the
    /// agent is gone, so the record alone doesn't say.
    fn thread_has_agent(&self, root_ts: &str) -> bool {
        let Some(sid) = self.threads.get(root_ts).and_then(|e| e.agent_id.clone()) else {
            return false;
        };
        let name = crate::agent::SessionId::from(sid.clone()).window_name();
        let window_id = self.workers.window_of(&sid);
        self.deps.agent.pid_of(window_id.as_deref(), &name).is_some()
    }

    /// A press on the buttons of a [`bridge::FolderOffer`].
    ///
    /// Also how the gateway asks this machine to move a thread into a folder here: then there is no
    /// message to rewrite (`message_ts` is empty) and the outcome is posted instead.
    pub(in crate::bridge) async fn on_folder_answer(&mut self, click: crate::chat::slack::PermClick) {
        let Some(offer) = bridge::FolderOffer::decode(&click.value) else {
            LogCtx::default().error("bridge", "folder offer: unreadable button value");
            return;
        };
        let key = ThreadKey::new(&offer.channel, &offer.thread_ts);
        let ctx = LogCtx {
            session_id: None,
            thread_key: Some(key.clone()),
        };
        // Same rule as typing the command. The buttons stay for the Owner
        if click.by != self.access.owner {
            ctx.info("bridge", &format!("folder offer: ignored a press by {}", click.by));
            return;
        }
        let path = offer.path.as_str();
        let root_ts = offer.thread_ts.as_str();
        let out = if click.action == crate::chat::slack::FOLDER_NO {
            bridge::folder_not_created(path)
        } else if let Err(e) = self.deps.agent.create_workdir(path) {
            ctx.error("bridge", &format!("folder offer: could not create {path}: {e}"));
            bridge::could_not_create_folder(path, &self.machine_name, &e)
        } else if offer.for_thread {
            self.cd_here(&key, root_ts, path, &ctx).await
        } else {
            match self.set_channel_folder(&offer.channel, path, &click.message_ts, root_ts, &ctx) {
                Ok(said) if self.thread_has_agent(root_ts) => {
                    format!("{said}\n{}", self.cd_here(&key, root_ts, path, &ctx).await)
                }
                Ok(said) | Err(said) => said,
            }
        };
        if click.message_ts.is_empty() {
            self.post(&offer.channel, root_ts, out, &key);
        } else if let Err(e) = self
            .deps
            .slack
            .update_markdown(&offer.channel, &click.message_ts, &out)
            .await
        {
            ctx.error("bridge", &format!("folder offer: could not update the message: {e}"));
        }
    }

    /// Access-management verbs. These are not MCP tools:
    /// the Bridge runs them on the Owner's raw message **before** delivery, so there is zero prompt-injection surface.
    pub(super) async fn owner_command(
        &mut self,
        msg: &InboundMsg,
        oc: crate::bridge::command::OwnerCmd,
        dm: bool,
        root_ts: &str,
        key: &ThreadKey,
        ctx: &LogCtx,
    ) {
        let op = match oc.verb {
            // `warm on|off [<#channel>]`. No argument means "the current channel" — the Owner is usually
            // standing in it. A DM has no route and is always pre-started, so it is refused
            "warm" => {
                // parse_owner_command already guarantees the first argument is on/off
                let on = oc
                    .args
                    .first()
                    .is_some_and(|a| a.eq_ignore_ascii_case("on"));
                let ch = match oc.args.get(1) {
                    Some(tok) => crate::chat::slack::SlackId::from_channel_mention(tok),
                    None if !dm => Some(msg.channel.clone()),
                    None => None,
                };
                let Some(channel) = ch else {
                    let usage = if dm && oc.args.len() < 2 {
                        crate::t!(
                            "DMs use the agent of the home folder. Name a channel: `warm on|off <#channel>`",
                            "DM はホームのフォルダのエージェントを使います。チャンネルを指定してください: `warm on|off <#channel>`"
                        )
                    } else {
                        crate::t!("Usage: `warm on|off [<#channel>]`", "使い方: `warm on|off [<#channel>]`")
                    };
                    self.post(&msg.channel, root_ts, usage, key);
                    return;
                };
                bridge::AccessOp::SetWarm { channel, on }
            }
            // Home must be a real channel — the place where it was typed becomes Home
            "set-home" => {
                if dm || !crate::chat::slack::SlackId::is_channel(&msg.channel) {
                    let refusal = crate::t!(
                        "Run `set-home` in the *channel* you want notices in. A DM can't be the notice channel.",
                        "`set-home` は、通知を出したい *チャンネル* で実行してください。DM は通知先にできません。"
                    );
                    self.post(&msg.channel, root_ts, refusal, key);
                    return;
                }
                // Every machine writes its notices to the same place, so the gateway decides and tells
                // them all; deciding it here alone would leave the others pointing somewhere else
                if self.ask_the_gateway(
                    crate::bridge::gateway::link::LinkFrame::SetHome {
                        channel: msg.channel.clone(),
                        thread_ts: root_ts.to_string(),
                    },
                    ctx,
                ) {
                    return;
                }
                bridge::AccessOp::SetHome(msg.channel.clone())
            }
            verb @ ("allow-bot" | "remove-bot") => {
                let raw = oc.args.first().map(String::as_str).unwrap_or("");
                let bot_id = if crate::chat::slack::SlackId::is_bot(raw) {
                    raw.to_string() // A bare B… id is taken as-is
                } else {
                    // A bot is mentioned by its USER id (`<@U…>`), but the allowlist is keyed by bot_id (B…)
                    let Some(uid) = crate::chat::slack::SlackId::from_user_mention(raw) else {
                        self.post(
                            &msg.channel,
                            root_ts,
                            crate::t!("Usage: `{verb} <@bot>`", "使い方: `{verb} <@bot>`"),
                            key,
                        );
                        return;
                    };
                    match self.deps.slack.resolve_bot_id(&uid).await {
                        Ok(Some(b)) => b,
                        Ok(None) => {
                            let human = crate::t!(
                                "`{verb}` needs a bot — that mention is a person.",
                                "`{verb}` にはボットを指定してください。今のメンションは人です。"
                            );
                            self.post(&msg.channel, root_ts, human, key);
                            return;
                        }
                        Err(e) => {
                            ctx.error("bridge", &format!(
                                    "slack-events: owner-command '{verb}' failed for {}:{root_ts}: {e}",
                                    msg.channel
                                ));
                            self.post(&msg.channel, root_ts, e, key);
                            return;
                        }
                    }
                };
                if verb == "allow-bot" {
                    bridge::AccessOp::BotAllow(bot_id)
                } else {
                    bridge::AccessOp::BotRemove(bot_id)
                }
            }
            // Unreachable today, since parse_owner_command only passes verbs it knows.
            // Still, don't vanish silently — reply to the Owner with the error
            // text **as-is**
            other => {
                let e = format!("unknown owner command: {other}");
                ctx.error(
                    "bridge",
                    &format!(
                        "slack-events: owner-command '{other}' failed for {}:{root_ts}: {e}",
                        msg.channel
                    ),
                );
                self.post(&msg.channel, root_ts, e, key);
                return;
            }
        };
        match self.access.apply(op) {
            Ok((access, message, warnings)) => {
                self.adopt_access(access, ctx);
                self.post(
                    &msg.channel,
                    root_ts,
                    with_warnings(&message, &warnings),
                    key,
                );
            }
            // The validation error text is what the Owner reads
            Err(e) => {
                ctx.error(
                    "bridge",
                    &format!(
                        "slack-events: owner-command '{}' failed for {}:{root_ts}: {e}",
                        oc.verb, msg.channel
                    ),
                );
                self.post(&msg.channel, root_ts, e, key);
            }
        }
    }
}

// ── `status` — rendering the raw diagnostic snapshot the Bridge collected ─────

/// One "running thread" that `status` draws on a single line.
///
/// **Carries no version** — there is no mechanism for agents to report their version,
/// so no version-skew display.
#[derive(Clone)]
pub struct StatusThread {
    pub channel_id: String,
    pub thread_ts: String,
    /// Last activity in epoch ms. 0 = unknown
    pub last_activity_ms: u64,
    pub permalink: Option<String>,
    /// The message the link points at: the newest one seen, falling back to the thread root.
    pub link_ts: String,
    /// The thread's topic (first line of the opening message) — used as the link text
    pub topic: Option<String>,
}

impl StatusThread {
    /// One thread's line: a monospace chip with the elapsed time + a link to the topic. Readers look for
    /// "which one is old", and a column of short fixed-width chips on the left is easy to scan (instead of
    /// aligning columns). An unknown time is not written — an `unknown` takes up a column while saying nothing.
    fn line(&self, now_ms: u64) -> String {
        let label = Self::link_text(self.topic.as_deref());
        let text = match self.permalink.as_deref().filter(|p| !p.is_empty()) {
            Some(p) => format!("<{p}|{label}>"),
            None => label,
        };
        match Self::idle_label(now_ms, self.last_activity_ms) {
            None => format!("　{text}"),
            Some(idle) => format!("`{idle}`　{text}"),
        }
    }

    /// Human-readable idle: `just now` (<1 min) / `45m ago` (<60 min) / `9.4h ago` (≥60 min).
    /// A raw `565m` is hard to judge.
    ///
    /// **A deliberate change from the original**: append "ago". A bare `4m` doesn't say what the 4 minutes are
    /// (user feedback, 2026-07-31). Not a porting omission.
    /// `None` = the last activity time is unknown.
    fn idle_label(now_ms: u64, last_activity_ms: u64) -> Option<String> {
        if last_activity_ms == 0 {
            return None;
        }
        let mins = now_ms.saturating_sub(last_activity_ms) / 60_000;
        if mins < 1 {
            return Some(crate::t!("just now", "たった今"));
        }
        if mins < 60 {
            return Some(crate::t!("{mins}m ago", "{mins}分前"));
        }
        let hours = format!("{:.1}", mins as f64 / 60.0);
        Some(crate::t!("{hours}h ago", "{hours}時間前"))
    }

    /// mrkdwn link text cannot contain `<` `>` `|` (the link delimiters). A thread's topic is the
    /// opening message itself, so it usually starts with `<@…>` — a mention inside link text is never
    /// resolved and leaks the raw id. Drop all Slack tokens first, then strip leftover delimiters and
    /// fold newlines.
    fn link_text(topic: Option<&str>) -> String {
        // Hand-written scan equivalent to `/<[@#!][^>]*>/g` (no regex, to avoid adding a dependency)
        let raw = topic.unwrap_or("");
        let mut stripped = String::with_capacity(raw.len());
        let mut rest = raw;
        while let Some(i) = rest.find('<') {
            let after = &rest[i + 1..];
            let Some(j) = after.find('>') else {
                // A `<` that closes nowhere is just a character — don't delete it, move on
                stripped.push_str(&rest[..=i]);
                rest = after;
                continue;
            };
            let (token, tail) = (&after[..j], &after[j + 1..]);
            stripped.push_str(&rest[..i]);
            // Slack's own tokens (`<@U1>`, `<#C1|general>`, `<!here>`) say nothing about the thread.
            // A link keeps the half people wrote: `<url|label>` → `label`, and a bare `<url>` → nothing
            if !token.starts_with(['@', '#', '!'])
                && let Some((_, label)) = token.split_once('|')
            {
                stripped.push_str(label);
            }
            rest = tail;
        }
        stripped.push_str(rest);
        let cleaned: String = stripped
            .chars()
            .filter(|c| !matches!(c, '<' | '>' | '|'))
            .collect();
        // **A bare URL inside the label breaks the link.** Slack linkifies it and the surrounding
        // `<permalink|label>` stops working: confirmed on a real client 2026-09-22, where the same
        // permalink jumped to the thread with a plain label and did nothing with a URL in it. A URL
        // is not a title anyway, and a long one ate most of the 50 characters below.
        // `\s+` → ' ' plus trim, in one pass
        let t = cleaned
            .split_whitespace()
            .filter(|w| !w.starts_with("http://") && !w.starts_with("https://"))
            .collect::<Vec<_>>()
            .join(" ");
        if t.is_empty() {
            return crate::t!("(untitled)", "(無題)");
        }
        // Counts characters, not UTF-16 units (safer not to split emoji)
        if t.chars().count() > 50 {
            format!("{}…", t.chars().take(50).collect::<String>())
        } else {
            t
        }
    }
}

/// A snapshot with everything `status` needs to render. It includes the clock, so rendering stays a pure function.
///
/// `pool` holds only the cwd (an opaque internal pool key is not shown, and
/// there is no `version` since this implementation has no version skew).
pub struct StatusReport {
    pub bridge_version: String,
    /// This machine's name.
    pub machine: String,
    /// Where this Bridge sits in the fleet.
    pub role: StatusRole,
    /// The snapshot carries the clock (so rendering stays pure and testable with a fixed now)
    pub now_ms: u64,
    /// $HOME. Used to fold long absolute paths into `~` for readability
    pub home: String,
    /// The channels this machine handles, each with its folder and what is running in it.
    pub channels: Vec<StatusChannel>,
    /// This machine's memory, when it could be read.
    pub memory: Option<crate::memory::MemUse>,
}

/// One channel this machine handles.
pub struct StatusChannel {
    pub channel_id: String,
    /// The resolved name (`#general`, or `@alice` for a DM).
    pub name: Option<String>,
    /// Where its agents work.
    pub folder: String,
    /// Whether an agent is kept started ahead of time for it.
    pub warm_on: bool,
    /// Only threads whose agents are **actually running**.
    pub threads: Vec<StatusThread>,
    /// Whether notices (online, offline, errors) go here.
    pub notices: bool,
}

/// Where a Bridge sits: the gateway, a machine linked to one, or on its own.
pub enum StatusRole {
    /// The gateway. `machines` is every machine it knows, and whether each is connected right now.
    Gateway { machines: Vec<(String, bool)> },
    /// A machine. The gateway's name (as it said in the handshake), where the link runs, and whether it is up.
    Machine {
        gateway: Option<String>,
        address: String,
        online: bool,
    },
    /// No gateway anywhere.
    Alone,
}

/// A machine and whether it is connected, as one word: `` `build-box` 🟢 ``.
fn machine_mark(name: &str, online: bool) -> String {
    let dot = if online { "🟢" } else { "🔴" };
    format!("`{name}` {dot}")
}

/// StatusReport as Slack mrkdwn. A pure function (the clock is the report's now_ms).
///
/// Design: show names, not ids, and stay quiet when nothing is wrong. Each channel group gets a heading
/// with its resolved name (`<#id|name>` for a channel, the other party's `@name` for a DM) and its routed
/// repository; threads are bullets of the opening message (bot mention removed) + idle time.
impl StatusReport {
    /// Absolute paths under $HOME become `~`-relative. Paths outside $HOME stay as-is (not basename —
    /// neighbouring repos share a prefix, so the distinction would be lost).
    fn short_path(p: Option<&str>, home: &str) -> String {
        let Some(p) = p.filter(|s| !s.is_empty()) else {
            return crate::t!("(unknown)", "(不明)");
        };
        match p.strip_prefix(home).filter(|_| !home.is_empty()) {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("~{rest}"),
            _ => p.to_string(),
        }
    }

    pub fn render(&self) -> String {
        let r = self;
        let mut lines: Vec<String> = Vec::new();
        let version = if r.bridge_version.is_empty() {
            "(unversioned)"
        } else {
            r.bridge_version.as_str()
        };
        let me = &r.machine;
        // **The version sits beside the machine it runs on.** On a line of its own it read as a heading
        // for everything below it, when it says something about this one machine
        let who = crate::t!("*Machine*: `{me}` `{version}`", "*マシン*: `{me}` `{version}`");
        match &r.role {
            StatusRole::Gateway { machines } => {
                lines.push(crate::t!("{who} (gateway)", "{who}(ゲートウェイ)"));
                let list = machines
                    .iter()
                    .map(|(name, online)| machine_mark(name, *online))
                    .collect::<Vec<_>>()
                    .join(", ");
                let list = if list.is_empty() {
                    crate::t!("none", "なし")
                } else {
                    list
                };
                lines.push(crate::t!(
                    "*Connected machines*: {list}",
                    "*つながっているマシン*: {list}"
                ));
            }
            StatusRole::Machine {
                gateway,
                address,
                online,
            } => {
                lines.push(who);
                let name = gateway.as_deref().unwrap_or("?");
                let dot = if *online { "🟢" } else { "🔴" };
                // A loopback address is the ssh tunnel `add-machine` sets up when there is no direct route
                let via = if address.contains("127.0.0.1")
                    || address.contains("localhost")
                    || address.contains("[::1]")
                {
                    crate::t!(" · via ssh", " · ssh トンネル")
                } else {
                    String::new()
                };
                lines.push(crate::t!(
                    "*Gateway*: `{name}` (`{address}`{via}) {dot}",
                    "*ゲートウェイ*: `{name}`(`{address}`{via}) {dot}"
                ));
            }
            StatusRole::Alone => lines.push(who),
        }
        // **This machine's memory, beside its name** (Owner, 2026-12-06): a bar like `usg`'s, and under
        // it what the memory goes to
        if let Some(m) = r.memory.as_ref().filter(|m| m.total > 0) {
            let pct = m.used as f64 / m.total as f64 * 100.0;
            let bar = super::agent::UsageReport::bar(pct, 24);
            let pct = pct.round() as u64;
            let gb = |b: u64| format!("{:.1} GB", b as f64 / (1u64 << 30) as f64);
            // **The total, what is used now in GB, and the share** on one line (Owner, 21:39): the
            // breakdown below adds up to the used figure, so nobody has to sum it
            let (total, used) = (gb(m.total), gb(m.used));
            let used = used.trim_end_matches(" GB");
            lines[0].push_str(&crate::t!(
                "  `{bar}` memory {used} of {total} ({pct}%) used",
                "　`{bar}` メモリ {total} 中 {used} GB({pct}%)使用"
            ));
            let mut parts = Vec::new();
            // Without Claude's share, "other" would be everything: leave both out
            if let Some(c) = m.claude {
                let other = m.used.saturating_sub(c).saturating_sub(m.kernel.unwrap_or(0));
                parts.push(format!("Claude {}", gb(c)));
                parts.push(crate::t!("everything else {}", "Claude 以外 {}", gb(other)));
            }
            match m.kernel {
                Some(k) => parts.push(crate::t!("kernel {}", "カーネル {}", gb(k))),
                // **Say why it is missing** (the Owner asked for it): only a Linux container hides it,
                // where the host's kernel is not counted in this machine's memory
                None if m.claude.is_some() => parts.push(crate::t!(
                    "kernel not visible (in a container)",
                    "カーネル 見えない(コンテナーの中)"
                )),
                None => {}
            }
            if !parts.is_empty() {
                let parts = parts.join(" · ");
                lines.insert(1, crate::t!("\u{3000}Breakdown: {parts}", "\u{3000}内訳: {parts}"));
            }
        }
        // A bare blank line only gives a paragraph gap in Slack, which loses to the bullet spacing below,
        // so the heading looks glued to the body. A line with one full-width space survives as a tall line
        lines.push("　".to_string());

        // **Only channels with a conversation running.** A channel with none said "no active threads"
        // on a line of its own, and those lines outnumbered the rest (Owner, 2026-12-06: leave out what
        // has no running session). An agent only waiting for work is not a conversation, so a channel
        // with nothing else is left out too. Where each channel works is `route`'s answer
        let active: Vec<&StatusChannel> = r.channels.iter().filter(|c| !c.threads.is_empty()).collect();
        if r.channels.is_empty() {
            lines.push(crate::t!(
                "*Sessions on this machine* — none yet",
                "*このマシンの上のセッション* — まだありません"
            ));
        } else if active.is_empty() {
            lines.push(crate::t!(
                "*Sessions on this machine* — nothing running",
                "*このマシンの上のセッション* — 動いているセッションはありません"
            ));
        } else {
            lines.push(crate::t!("*Sessions on this machine*", "*このマシンの上のセッション*"));
        }
        for (i, c) in active.into_iter().enumerate() {
            // Blank lines only **between** channels; right after the heading it looks detached
            if i > 0 {
                lines.push(String::new());
            }
            let dm = c.channel_id.starts_with('D');
            // Bake the resolved name into the label — readable even where a bare `<#id>` isn't resolved.
            // Slack strips the leading '#' itself, so pass the bare word
            let head = match (c.name.as_deref().filter(|n| !n.is_empty()), dm) {
                (Some(n), true) => n.to_string(),
                (Some(n), false) => format!("<#{}|{}>", c.channel_id, n.strip_prefix('#').unwrap_or(n)),
                (None, true) => "DM".to_string(),
                (None, false) => format!("<#{}>", c.channel_id),
            };
            let folder = Self::short_path(Some(&c.folder), &r.home);
            let mut flags: Vec<String> = Vec::new();
            if c.warm_on {
                flags.push(crate::t!("warm on", "warm on"));
            }
            if c.notices {
                flags.push(crate::t!("notices", "通知先"));
            }
            let flags = match flags.is_empty() {
                true => String::new(),
                false => format!(" ({})", flags.join(", ")),
            };
            lines.push(format!("{head} · `{folder}`{flags}"));
            let mut rows: Vec<(u64, String)> = c
                .threads
                .iter()
                .map(|t| (t.last_activity_ms, t.line(r.now_ms)))
                .collect();
            // **Agents waiting for work are not listed** (Owner, 2026-12-06: only running sessions) —
            // one is not anybody's conversation, and a channel's waiting agent showed under it for days
            rows.sort_by_key(|(idle, _)| *idle); // Longest idle first
            // **Indented under their channel** — they belong to the line
            // before them, and read as a list of their own without it. Slack keeps leading whitespace on
            // every line but a message's first
            lines.extend(rows.into_iter().map(|(_, line)| format!("　{line}")));
        }
        lines.join("\n")
    }
}

/// One resolved "channel → path" line for display.
///
/// `is_fallback` means it comes from the Home fallback (the channel has no explicit `repo_path`
/// route).
pub struct PwdEntry {
    /// The machine that works in it. Written in front of the path (`hub:/srv/app`), because the same
    /// path means different folders on different machines.
    pub machine: String,
    pub repo_path: String,
}

/// One channel's project directory (the `pwd` answer) as Slack mrkdwn.
impl PwdEntry {
    /// One line: where this channel's agents work, machine first (`build-box:/root`). A channel with no folder
    /// of its own shows the machine's home — the folder it actually starts in, so there is nothing to note.
    pub fn render(&self) -> String {
        let (machine, path) = (&self.machine, &self.repo_path);
        crate::t!(
            "Current project directory: `{machine}:{path}`",
            "いまの作業ディレクトリ: `{machine}:{path}`"
        )
    }
}

/// Append warnings to a refusal or notice. **Only when there are warnings**, one per line, prefixed
/// with `⚠️ `.
fn with_warnings(message: &str, warnings: &[String]) -> String {
    if warnings.is_empty() {
        return message.to_string();
    }
    let w: Vec<String> = warnings.iter().map(|w| format!("⚠️ {w}")).collect();
    format!("{message}\n{}", w.join("\n"))
}

/// help as Slack mrkdwn. Grouped by purpose; each line is a monospace trigger (with aliases) + a one-line description.
/// Kept in sync **by hand** with `COMMAND_WORDS` and the argument parser — this is their human-facing index.
///
/// `machines` decides whether the machine commands (`pwd <machine>`, `route`) are listed: true on the
/// gateway and on any machine linked to one (it passes those commands up). A Bridge on its own has
/// nobody to hand a channel to, so it doesn't offer.
pub(in crate::bridge) fn help(machines: bool, agent: &dyn crate::agent::Agent) -> String {
    fn section<C: std::fmt::Display>(lines: &mut Vec<String>, title: String, rows: Vec<(C, String)>) {
        lines.push(format!("*{title}*"));
        for (cmd, desc) in rows {
            lines.push(format!("  • `{cmd}` — {desc}"));
        }
        lines.push(String::new());
    }

    let mut lines: Vec<String> = vec![crate::t!("*agentgw commands*", "*agentgw のコマンド*"), String::new()];

    let mut sections = super::agent::help_sections(agent);
    // `pwd` and `cd` are per-thread too, so they go with the rest rather than in a section of their own
    if let Some((_, rows)) = sections.first_mut() {
        rows.push(("pwd".into(), crate::t!("show where this thread works", "このスレッドの作業ディレクトリを見る")));
        rows.push(("cd <path>".into(), crate::t!("move this thread to that folder", "このスレッドをそのフォルダへ移す")));
        if machines {
            rows.push((
                "cd <machine>[:<path>]".into(),
                crate::t!("move this thread to that machine, conversation and all", "このスレッドをそのマシンへ移す(会話ごと)"),
            ));
        }
    }
    for (title, rows) in sections {
        section(&mut lines, title, rows);
    }
    let mut channels: Vec<(&str, String)> = Vec::new();
    if machines {
        channels.push(("route", crate::t!("show which machine handles this channel and the others", "このチャンネルとほかのチャンネルを受け持つマシンを見る")));
    }
    channels.push(("route <path>", crate::t!("set this channel's default project directory (`/…`, `~/…`)", "このチャンネルの既定の作業ディレクトリを決める(`/…`・`~/…`)")));
    if machines {
        channels.push(("route <machine>[:<path>]", crate::t!("map this channel's default machine (its home folder or specific path)", "このチャンネルの既定のマシンを割り当てる(そのマシンの家、またはパスを指定)")));
    }
    channels.push(("warm on|off [<#channel>]", crate::t!("keep an agent started ahead of time for a channel", "チャンネルのエージェントを先に起動しておくか")));
    channels.push(("allow-bot <@bot>", crate::t!("let a bot's messages start work", "そのボットの投稿で作業を始められるようにする")));
    channels.push(("remove-bot <@bot>", crate::t!("stop letting that bot's messages through", "そのボットの投稿を通さないようにする")));
    channels.push(("set-home", crate::t!("send notices to this channel", "通知をこのチャンネルに出す")));
    section(&mut lines, crate::t!("Channels", "チャンネル"), channels);
    section(
        &mut lines,
        crate::t!("Agent Gateway", "Agent Gateway"),
        vec![
            ("status", crate::t!("version, memory, connected gateway, sessions running on this machine", "版・メモリ・つながっているゲートウェイ・このマシンの上で動いているセッション")),
            ("machines", crate::t!("the gateway and every machine, with where each can be reached", "ゲートウェイと各マシン、それぞれの居場所")),
            ("channel", crate::t!("every channel with its machine, folder, account and running sessions", "全部のチャンネルと、それぞれのマシン・フォルダ・アカウント・動いているセッションの数")),
            ("rename-machine <old> <new>", crate::t!("give a machine a new name (it has to be connected)", "マシンの名前を変える(つながっているマシンだけ)")),
            ("restart", crate::t!("restart agentgw (picks up a new version)", "agentgw を再起動する(新しい版を読み込む)")),
            ("update [version]", crate::t!("the latest release on the gateway, then on each machine in turn", "最新の release をゲートウェイに、次に各マシンへ1台ずつ入れる")),
        ],
    );
    section(
        &mut lines,
        crate::t!("Help", "ヘルプ"),
        vec![("help / ?", crate::t!("show this list", "この一覧を出す"))],
    );

    if lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.push(String::new());
    lines.push(crate::t!(
        "_A command only runs when it's the whole message (with its arguments). Inside a sentence it's just part of a normal message._",
        "_コマンドは、メッセージ全体がそのコマンド(引数を含む)のときだけ動きます。文の中に書いたときは、普通のメッセージとして届きます。_"
    ));
    lines.join("\n")
}

/// `pwd` **shows and nothing else**, so anything after it is a mistake to point out rather than a
/// sentence to hand to the agent. It says which verb changes what, because that is the question a
/// person who typed an argument was asking.
pub(super) fn pwd_usage() -> String {
    crate::t!(
        "`pwd` shows where this thread works and takes nothing else.\n\
         • `cd …` — move **this thread**\n\
         • `route …` — set **this channel's** default, for the threads it starts next",
        "`pwd` はこのスレッドの作業ディレクトリを見るだけで、引数は取りません。\n\
         • `cd …` — **このスレッド**を移す\n\
         • `route …` — **このチャンネル**の既定を決める(これから立つスレッド用)"
    )
}

/// What `cd` accepts.
/// `cd` typed under the channel rather than inside a thread. It names `route`, because wanting to
/// point the channel somewhere is the reason someone types this there.
pub(super) fn cd_outside_a_thread() -> String {
    crate::t!(
        "`cd` moves **a thread**, so type it inside one.\n\
         To point **this channel** at a machine or a default project folder, use `route`:\n\
         • `route <machine>[:<path>]` — this channel's default machine\n\
         • `route ~/dev/app` — this channel's default project folder",
        "`cd` は**スレッド**を移すので、スレッドの中で打ってください。\n\
         **このチャンネル**のマシンや既定の作業ディレクトリを決めるのは `route` です:\n\
         • `route <マシン>[:<パス>]` — このチャンネルの既定のマシン\n\
         • `route ~/dev/app` — このチャンネルの既定の作業ディレクトリ"
    )
}

fn cd_usage() -> String {
    crate::t!(
        "`cd` moves **this thread**. It takes one of these:\n\
         • `cd ~/dev/app` · `cd /srv/app` — move it to that folder\n\
         • `cd <machine>` — move it to that machine (its home folder)\n\
         • `cd <machine>:~/dev/app` — move it to that folder there\n\
         The conversation carries on. On the same machine the agent keeps running; \
         to another machine, its record goes with it.",
        "`cd` は**このスレッド**を移します。書き方:\n\
         • `cd ~/dev/app`・`cd /srv/app` — そのフォルダへ移す\n\
         • `cd <マシン>` — そのマシンへ移す(そのマシンの家のディレクトリ)\n\
         • `cd <マシン>:~/dev/app` — そのマシンの、そのフォルダへ移す\n\
         会話はそのまま続きます。同じマシンの中ならエージェントは走ったまま、\
         別のマシンなら記録ごと運ばれます。"
    )
}

/// What `route` accepts.
fn route_usage() -> String {
    crate::t!(
        "`route` sets **this channel's** machine and folder. It takes one of these:\n\
         • `route <machine>` — hand this channel to that machine (its home folder)\n\
         • `route <machine>:~/dev/app` — hand it over and work in that folder there\n\
         • `route ~/dev/app` — keep the machine, change the folder\n\
         It decides where the threads this channel starts **next** begin. \
         Threads already running stay where they are — move one with `cd`.",
        "`route` は**このチャンネル**のマシンと作業ディレクトリを決めます。書き方:\n\
         • `route <マシン>` — このチャンネルをそのマシンに任せる(そのマシンの家のディレクトリ)\n\
         • `route <マシン>:~/dev/app` — そのマシンの、そのフォルダに任せる\n\
         • `route ~/dev/app` — マシンはそのままで、フォルダだけ決める\n\
         決まるのは**これから立つ**スレッドの既定です。\
         動いているスレッドはそのまま — 移すには `cd` を使います。"
    )
}

/// The answer when `route <path>` is typed in a DM. A DM's agent always runs in the default
/// directory — there is nothing to set, so say so instead of silently doing nothing.
fn route_dm_refusal() -> String {
    crate::t!(
        "Agents in DMs always work in the default directory; only channels can have their own.",
        "DM のエージェントは常に既定のディレクトリで動きます。作業ディレクトリを決められるのはチャンネルだけです。"
    )
}

/// `cd` within one machine, once the agent has moved.
fn moved_here(machine: &str, path: &str) -> String {
    crate::t!(
        "This thread now works in `{}:{}`.",
        "このスレッドは `{}:{}` で作業します。",
        machine,
        path,
    )
}

/// `cd` within one machine, when the agent would not move. **Nothing was changed** — say that,
/// rather than leaving the record pointing somewhere the agent is not.
fn cd_refused(path: &str) -> String {
    crate::t!(
        "The agent did not move to `{}`, so this thread is still where it was. \
         A folder it has not been trusted with, or one a `Cd` rule forbids, is refused this way.",
        "エージェントが `{}` へ移らなかったので、このスレッドは元の場所のままです。\
         信頼していないフォルダや、`Cd` の規則で禁じられているフォルダは、こう断られます。",
        path,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_and_paths() {
        let _en = crate::i18n::pin(crate::i18n::Lang::En);
        let idle = |now, last| StatusThread::idle_label(now, last);
        assert_eq!(idle(10_000, 0), None);
        assert_eq!(idle(60_000, 30_000).as_deref(), Some("just now"));
        assert_eq!(idle(46 * 60_000, 60_000).as_deref(), Some("45m ago"));
        assert_eq!(idle(10 * 60 * 60_000, 36 * 60_000).as_deref(), Some("9.4h ago"));
        assert_eq!(
            StatusReport::short_path(Some("/Users/t/dev/x"), "/Users/t"),
            "~/dev/x"
        );
        assert_eq!(
            StatusReport::short_path(Some("/opt/x"), "/Users/t"),
            "/opt/x"
        );
        assert_eq!(StatusReport::short_path(None, "/Users/t"), "(unknown)");
    }

    fn thread(channel: &str, ts: &str, idle: u64, topic: Option<&str>, link: Option<&str>) -> StatusThread {
        StatusThread {
            channel_id: channel.into(),
            thread_ts: ts.into(),
            link_ts: ts.into(),
            last_activity_ms: idle,
            permalink: link.map(str::to_string),
            topic: topic.map(str::to_string),
        }
    }

    fn sample_report() -> StatusReport {
        StatusReport {
            bridge_version: "0.1.0-rs".into(),
            now_ms: 1_000_000,
            home: "/Users/t".into(),
            machine: "hub".into(),
            role: StatusRole::Gateway {
                machines: vec![("build-box".into(), true), ("mac".into(), false)],
            },
            channels: vec![],
            memory: None,
        }
    }

    /// The machine's memory: a bar beside its name like `usg`'s, and under it what the memory goes
    /// to (Owner, 2026-12-06). A value that could not be read is left out with its label.
    #[test]
    fn status_shows_the_machines_memory_beside_its_name() {
        use crate::memory::MemUse;
        let gib = |g: f64| (g * (1u64 << 30) as f64) as u64;
        let r = StatusReport {
            memory: Some(MemUse { total: gib(24.0), used: gib(9.84), claude: Some(gib(5.3)), kernel: Some(gib(0.3)) }),
            ..sample_report()
        };
        let _ja = crate::i18n::pin(crate::i18n::Lang::Ja);
        let out = r.render();
        assert!(out.starts_with("*マシン*: `hub` `0.1.0-rs`(ゲートウェイ)　`██████████░░░░░░░░░░░░░░` メモリ 24.0 GB 中 9.8 GB(41%)使用\n　内訳: Claude 5.3 GB · Claude 以外 4.2 GB · カーネル 0.3 GB\n*つながっているマシン*"), "{out}");
        let _en = crate::i18n::pin(crate::i18n::Lang::En);
        let out = r.render();
        assert!(out.starts_with("*Machine*: `hub` `0.1.0-rs` (gateway)  `██████████░░░░░░░░░░░░░░` memory 9.8 of 24.0 GB (41%) used\n\u{3000}Breakdown: Claude 5.3 GB · everything else 4.2 GB · kernel 0.3 GB\n"), "{out}");
        // Inside a container the kernel is not known: the line says so instead of dropping it
        let r = StatusReport { memory: Some(MemUse { kernel: None, ..r.memory.clone().unwrap() }), ..sample_report() };
        assert!(
            r.render().contains("Breakdown: Claude 5.3 GB · everything else 4.5 GB · kernel not visible (in a container)\n"),
            "{}",
            r.render()
        );
        let _ja = crate::i18n::pin(crate::i18n::Lang::Ja);
        assert!(r.render().contains("Claude 以外 4.5 GB · カーネル 見えない(コンテナーの中)\n"), "{}", r.render());
        let _en = crate::i18n::pin(crate::i18n::Lang::En);
        // Without Claude's share, only the bar
        let r = StatusReport { memory: Some(MemUse { total: gib(24.0), used: gib(12.0), claude: None, kernel: None }), ..sample_report() };
        let out = r.render();
        assert!(out.contains("memory 12.0 of 24.0 GB (50%) used\n*Connected machines*"), "{out}");
        assert!(!out.contains("Breakdown"), "{out}");
    }

    /// Writes the head of `status` with this machine's real memory and name, in both languages, to
    /// `target/status-head-{ja,en}.txt` for a person to read or post:
    /// `scripts/test-clean.sh --lib prints_this_machines_status_head -- --ignored`.
    /// `target/status-machines.txt` (`name:1,name:0`, 1 = connected) stands in for the gateway's
    /// machine list.
    #[test]
    #[ignore]
    fn prints_this_machines_status_head() {
        let dir = env!("CARGO_MANIFEST_DIR");
        let machines = std::fs::read_to_string(format!("{dir}/target/status-machines.txt"))
            .unwrap_or_default()
            .trim()
            .split(',')
            .filter_map(|m| m.split_once(':').map(|(n, on)| (n.to_string(), on == "1")))
            .collect();
        let r = StatusReport {
            bridge_version: crate::build_label::LABEL.to_string(),
            machine: std::fs::read_to_string("/etc/hostname").map(|h| h.trim().to_string()).unwrap_or_default(),
            role: StatusRole::Gateway { machines },
            memory: crate::memory::read(),
            ..sample_report()
        };
        for (lang, name) in [(crate::i18n::Lang::Ja, "ja"), (crate::i18n::Lang::En, "en")] {
            let _l = crate::i18n::pin(lang);
            std::fs::write(format!("{dir}/target/status-head-{name}.txt"), r.render()).unwrap();
        }
    }

    /// The channels with something running, each with its folder and what runs in it: threads and
    /// agents waiting. A channel with nothing running is left out (Owner, 2026-12-06).
    #[test]
    fn status_lists_each_channel_with_its_threads() {
        let r = StatusReport {
            channels: vec![
                StatusChannel {
                    channel_id: "C1".into(),
                    name: Some("#general".into()),
                    folder: "/Users/t/dev/x".into(),
                    warm_on: true,
                    threads: vec![thread(
                        "C1",
                        "1.0",
                        940_000,
                        Some("<@UBOT> READMEを要約して"),
                        Some("https://s/p1"),
                    )],
                    notices: false,
                },
                StatusChannel {
                    channel_id: "C2".into(),
                    name: Some("#agentgw".into()),
                    folder: "/Users/t/dev/agentgw".into(),
                    warm_on: false,
                    threads: vec![],
                    notices: true,
                },
            ],
            ..sample_report()
        };
        let out = r.render();
        assert!(out.contains("*Sessions on this machine*\n"), "{out}");
        // Folder next to the channel, warm flag only where it is on
        assert!(out.contains("<#C1|general> · `~/dev/x` (warm on)\n"), "{out}");
        // A channel with nothing running is not listed at all
        assert!(!out.contains("C2"), "{out}");
        // The thread indented under its channel; the agent waiting in the same channel is not listed
        assert!(out.contains("(warm on)\n　`1m ago`　<https://s/p1|READMEを要約して>"), "{out}");
        assert!(!out.contains("waiting"), "{out}");
        assert!(!out.contains("UBOT"), "{out}");
        assert!(!out.contains("no active threads"), "{out}");
    }

    /// Channels exist but none has a conversation running — an agent only waiting for work is not
    /// one: the heading says so instead of an empty list.
    #[test]
    fn status_says_nothing_runs_when_every_channel_is_idle() {
        let _en = crate::i18n::pin(crate::i18n::Lang::En);
        let r = StatusReport {
            channels: vec![StatusChannel {
                channel_id: "C9".into(),
                name: Some("#quiet".into()),
                folder: "/Users/t".into(),
                warm_on: true,
                threads: vec![],
                notices: true,
            }],
            ..sample_report()
        };
        let out = r.render();
        assert!(out.ends_with("*Sessions on this machine* — nothing running"), "{out}");
        assert!(!out.contains("C9") && !out.contains("waiting"), "{out}");
        let _ja = crate::i18n::pin(crate::i18n::Lang::Ja);
        assert!(r.render().ends_with("*このマシンの上のセッション* — 動いているセッションはありません"));
    }

    /// A DM has no channel name of its own and no route; it still shows what is running.
    #[test]
    fn status_shows_a_dm_and_says_when_there_is_nothing() {
        let r = StatusReport {
            channels: vec![StatusChannel {
                channel_id: "D1".into(),
                name: Some("@alice".into()),
                folder: "/Users/t".into(),
                warm_on: false,
                threads: vec![thread("D1", "2.0", 0, None, None)],
                notices: false,
            }],
            ..sample_report()
        };
        let out = r.render();
        assert!(out.contains("@alice · `~`\n　　(untitled)"), "{out}");

        let empty = StatusReport {
            channels: vec![],
            ..sample_report()
        };
        assert!(empty.render().contains("*Sessions on this machine* — none yet"));
    }

    /// Net for the hand-written token scan (the three replaces) that avoids regex.
    #[test]
    fn link_text_strips_tokens_and_truncates() {
        assert_eq!(StatusThread::link_text(None), "(untitled)");
        assert_eq!(
            StatusThread::link_text(Some("<@U1> <#C1|general>")),
            "(untitled)"
        ); // All tokens → empty
        assert_eq!(StatusThread::link_text(Some("a<b\nc  d")), "ab c d"); // An unclosed `<` just disappears (no gap left)
        // A URL in the label breaks the link Slack builds around it (confirmed on a real client:
        // the same permalink jumped to the thread only once the URL was out of the label)
        assert_eq!(
            StatusThread::link_text(Some("I got error again https://example.slack.com/archives/C1/p1790077014781109")),
            "I got error again"
        );
        assert_eq!(StatusThread::link_text(Some("https://example.com/only")), "(untitled)");
        // A link written in Slack's own form keeps what a person wrote, not the address
        assert_eq!(StatusThread::link_text(Some("<https://x|見出し>")), "見出し");
        assert_eq!(StatusThread::link_text(Some("<https://x> 見出し")), "見出し");
        let long = "あ".repeat(60);
        let cut = StatusThread::link_text(Some(&long));
        assert!(cut.ends_with('…') && cut.chars().count() == 51);
    }

    /// A machine's header names its gateway and where the link runs. A loopback address is the ssh
    /// tunnel `add-machine` sets up when there's no direct route, so say so.
    #[test]
    fn status_header_of_a_machine_names_its_gateway() {
        let head = |role| StatusReport {
            bridge_version: "1.2.3".into(),
            machine: "build-box".into(),
            role,
            now_ms: 0,
            home: "/root".into(),
            channels: vec![],
            memory: None,
        }
        .render();

        let direct = head(StatusRole::Machine {
            gateway: Some("hub".into()),
            address: "wss://hub.example".into(),
            online: true,
        });
        // **The version rides on this line**, not one of its own
        assert!(direct.contains("*Machine*: `build-box` `1.2.3`\n"), "{direct}");
        assert!(!direct.contains("*version*"), "{direct}");
        assert!(direct.contains("*Gateway*: `hub` (`wss://hub.example`) 🟢"), "{direct}");

        let tunnel = head(StatusRole::Machine {
            gateway: Some("hub".into()),
            address: "ws://127.0.0.1:8799".into(),
            online: false,
        });
        assert!(tunnel.contains("(`ws://127.0.0.1:8799` · via ssh) 🔴"), "{tunnel}");

        let alone = head(StatusRole::Alone);
        assert!(alone.contains("*Machine*: `build-box` `1.2.3`"), "{alone}");
        assert!(!alone.contains("gateway"), "{alone}");
    }

    #[test]
    fn help_lists_every_command() {
        let h = help(false, &crate::agent::fake::FakeAgent::default());
        for word in [
            "stop",
            "exit / bye",
            "done",
            "compact",
            "model [fable|opus|sonnet|haiku]",
            "effort [low|medium|high|xhigh|max|ultracode|auto]",
            "mode [manual|plan|edit|auto]",
            "context / ctx",
            "resume",
            "login",
            "logout",
            "usage / usg",
            "status",
            "restart",
            "route <path>",
            "pwd",
            "cd <path>",
            "warm on|off [<#channel>]",
            "set-home",
            "allow-bot <@bot>",
            "remove-bot <@bot>",
            "help / ?",
        ] {
            assert!(h.contains(word), "{word}");
        }
        // A gateway with no machines has nobody to hand a channel or a thread to
        assert!(!h.contains("route <machine>"));
        assert!(!h.contains("cd <machine>"));
        assert!(h.ends_with("just part of a normal message._"));
    }

    #[test]
    fn a_bridge_that_takes_children_lists_the_machine_commands() {
        let h = help(true, &crate::agent::fake::FakeAgent::default());
        assert!(h.contains("route <machine>[:<path>]") && h.contains("channels"));
        // **Default**, because that is the whole difference from `cd`: it decides where the threads
        // this channel starts next begin, and moves none of the ones already running
        assert!(h.contains("map this channel's default machine"));
        assert!(h.contains("cd <machine>[:<path>]"));
        assert!(h.contains("move this thread"));
        // `pwd` and `cd` sit in the thread section, not one of their own: the reader looking for
        // "what can I do to this thread" finds them where `stop` and `exit` already are
        let threads = h.split("*In the threads*").nth(1).expect("no thread section");
        let threads = threads.split("\n\n").next().unwrap();
        for row in ["`stop`", "`pwd`", "`cd <path>`", "`cd <machine>[:<path>]`"] {
            assert!(threads.contains(row), "{row} is outside the thread section: {threads}");
        }
        // Having machines doesn't change the other sections
        assert!(h.contains("status") && h.contains("help / ?"));
    }

    /// Writes `target/status-{ja,en}.txt`: the `status` answer with this machine's real memory and the
    /// running build, for a test post. The machines and the running sessions come from
    /// `target/status-input.json` (`machines`: [[name, online]], `channels`: [{id, name, folder,
    /// threads: [{ts, idle_min, topic}]}]). Run by hand: `-- --ignored prints_the_status`.
    #[test]
    #[ignore]
    fn prints_the_status() {
        let input: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string("target/status-input.json").unwrap()).unwrap();
        let now_ms = 10_000_000_000u64;
        let machines = input["machines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| (m[0].as_str().unwrap().to_string(), m[1].as_bool().unwrap()))
            .collect();
        let channels: Vec<StatusChannel> = input["channels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| StatusChannel {
                channel_id: c["id"].as_str().unwrap().into(),
                name: Some(c["name"].as_str().unwrap().into()),
                folder: c["folder"].as_str().unwrap().into(),
                warm_on: false,
                notices: c["notices"].as_bool().unwrap_or(false),
                threads: c["threads"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|t| {
                        let ts = t["ts"].as_str().unwrap();
                        let link = format!(
                            "https://example.slack.com/archives/{}/p{}",
                            c["id"].as_str().unwrap(),
                            ts.replace('.', "")
                        );
                        let idle = now_ms - t["idle_min"].as_u64().unwrap() * 60_000;
                        thread(c["id"].as_str().unwrap(), ts, idle, t["topic"].as_str(), Some(&link))
                    })
                    .collect(),
            })
            .collect();
        let report = StatusReport {
            bridge_version: crate::build_label::LABEL.to_string(),
            machine: "dock".into(),
            role: StatusRole::Gateway { machines },
            now_ms,
            home: std::env::var("HOME").unwrap_or_default(),
            channels,
            memory: crate::memory::read(),
        };
        for (lang, file) in [(crate::i18n::Lang::Ja, "target/status-ja.txt"), (crate::i18n::Lang::En, "target/status-en.txt")] {
            let _pin = crate::i18n::pin(lang);
            std::fs::write(file, report.render() + "\n").unwrap();
        }
    }
}
