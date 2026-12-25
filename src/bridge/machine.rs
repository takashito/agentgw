//! The machine-side connection — dials **outward** to the gateway and receives events for the channels it handles.
//! Also home to the listener (`GatewayInlet`) for setups where the gateway dials the machine.
//!
//! Dialing outward is the point: no port forwarding on a home router and no VPN needed (it connects from
//! café Wi-Fi or tethering too).
//!
//! > **When the connection drops, agents are never touched.**
//! > This module is deliberately **not given** a handle to the agents. A dropped agent
//! > liveness signal really does mean "that agent died", but bringing that reflex in
//! > here would let a 2-second Wi-Fi blink kill agents that are alive and working.
//! > Losing the gateway causes only this: **no new Slack messages until it comes back.**
//! > What is running keeps running, and the link reconnects underneath.
//!
//! Refusals that talking can't fix (wrong key, wrong version) are **reported loudly**, but
//! **the process does not exit** — if it did, the supervisor would restart it at once, the rapid restarts would hit
//! systemd's start rate limit (default 5 in 10 seconds) and leave the unit `failed`, and a momentary
//! 401 during a deploy would keep the machine down for good. Even for an unfixable refusal it keeps
//! reconnecting at intervals, and recovers on its own the moment it is fixed.

use crate::bridge::gateway::link::{self, LinkFrame};
use crate::bridge::gateway::{Beat, IdleWatch, RECONNECT_MAX_MS, RECONNECT_MIN_MS, beat};
use crate::log::LogCtx;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;


use crate::bridge::gateway;

/// Reasons the handshake was refused where **the caller should change its behaviour**.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fatal {
    /// 401 — wrong api token. A restart won't fix it. Only a human fixing the config will.
    BadToken,
    /// 426 — version mismatch. The kind that **is fixed by restarting with this machine's new code**.
    WrongVersion,
    /// 400 — the name is rejected (Bridge ID empty / invalid characters). Only fixing the config helps.
    BadBridgeId,
}

impl Fatal {
    /// From an HTTP status. **Anything else is not fatal** — it just didn't connect, so retry quietly.
    fn of(status: u16) -> Option<Fatal> {
        match status {
            401 => Some(Fatal::BadToken),
            426 => Some(Fatal::WrongVersion),
            400 => Some(Fatal::BadBridgeId),
            _ => None,
        }
    }

    pub fn message(&self) -> &'static str {
        match self {
            Fatal::BadToken => {
                "the gateway rejected the key; add this machine again with `agentgw add-machine`"
            }
            Fatal::WrongVersion => {
                "this machine and the gateway run incompatible versions; upgrade both"
            }
            Fatal::BadBridgeId => {
                "the gateway rejected this machine's name; check AGENTGW_BRIDGE_ID"
            }
        }
    }
}

/// The gateway refused this version (426): **update to the latest release**, so a machine left behind by
/// a change in the link format finds its own way back. `true` = a new binary is in place and the caller
/// should restart.
///
/// **Once per process**, and only to something newer — if the latest is no newer than us the refusal is
/// not ours to fix, and trying again on every reconnect would download the same file every few seconds.
pub async fn update_after_refusal() -> bool {
    static TRIED: AtomicBool = AtomicBool::new(false);
    if TRIED.swap(true, Ordering::SeqCst) {
        return false;
    }
    let ctx = LogCtx::default();
    let me = env!("CARGO_PKG_VERSION");
    let latest = match crate::setup::update::latest_tag().await {
        Ok(t) => t,
        Err(e) => {
            ctx.error("bridge", &format!("remote link: refused as too old, and {e}"));
            return false;
        }
    };
    if !crate::setup::update::older(me, &latest) {
        ctx.error(
            "bridge",
            &format!("remote link: refused as too old, but the latest release ({latest}) is no newer than {me}"),
        );
        return false;
    }
    ctx.info("bridge", &format!("remote link: refused as too old — updating {me} → {latest}"));
    match crate::setup::update::self_replace(&latest, "").await {
        Ok(()) => true,
        Err(e) => {
            ctx.error("bridge", &format!("remote link: could not update to {latest}: {e}"));
            false
        }
    }
}

/// What the Bridge uses out of what arrives from the Relay.
pub enum FromRelay {
    /// Accepted. The bot token (**in memory only**) and the current home.
    Ready {
        bot_token: String,
        home: Option<String>,
        /// Who the gateway is (`status` says so).
        gateway: Option<String>,
        /// The gateway tells an `update` in its progress message alone (`AGENTGW_UPDATE_NOTICES`).
        quiet_updates: bool,
        /// The gateway's Owner (`None` = none yet, or an older gateway).
        owner: Option<String>,
        /// The text for the end of every agent's system prompt (`None` = the gateway has none).
        system_prompt: Option<String>,
        /// The output style every agent runs with (`None` = the gateway has none).
        output_style: Option<String>,
    },
    /// The gateway's system prompt text changed while this machine stayed connected (`None` = none now).
    SystemPrompt { text: Option<String> },
    /// The same for the output style.
    OutputStyle { text: Option<String> },
    /// One Slack event.
    Event {
        name: String,
        event: serde_json::Value,
    },
    /// One button press.
    Action {
        action: serde_json::Value,
        body: serde_json::Value,
    },
    /// The Owner assigned this machine to some place.
    Linked {
        owner_user_id: String,
        channel: String,
        thread_ts: String,
    },
    /// The notice channel decided by the gateway.
    Home { channel: String },
    /// `pwd <this machine>:<path>` — check the folder here, store it, answer up the link.
    SetProject {
        channel: String,
        thread_ts: String,
        path: String,
        /// Asked inside a thread: only that conversation moves, not the channel.
        thread_only: bool,
        /// The Owner agreed to have the folder made.
        create: bool,
    },
    /// This thread is another machine's now — drop it, so two agents never answer one conversation.
    /// `to`/`path` say where it went, so the conversation can be sent after it.
    ThreadLeft {
        channel: String,
        thread_ts: String,
        to: String,
        path: String,
    },
    /// Slack says this channel is gone: drop its folder and its threads, and stop their agents.
    ChannelGone { channel: String },
    /// One slice of a conversation arriving from the machine that had this thread.
    ThreadChunk {
        channel: String,
        thread_ts: String,
        session_id: String,
        path: String,
        from_machine: String,
        from_path: String,
        entry: Option<serde_json::Value>,
        seq: u32,
        last: bool,
        data: String,
    },
    /// Replace this machine's agentgw with this release, then restart.
    Update { version: String, build: String },
    /// This machine is called `to` from now on: write it into `.env`, then restart into it.
    Rename { to: String },
    /// A file is waiting at the gateway's `GET /files/<id>`.
    FileReady {
        id: String,
        from: String,
        kind: String,
        meta: serde_json::Value,
        size: u64,
        sha256: String,
    },
    /// The gateway's answer to an ask this machine made (`ask_channel` / `list_channels`).
    AskAnswer {
        req_id: String,
        result: Result<serde_json::Value, String>,
    },
    /// A message from an agent in another channel, for an agent here.
    AgentMessage(crate::bridge::asks::AgentDelivery),
    /// Read the project notes of this channel's folder for the gateway.
    ReadProject { req_id: String, channel: String },
    /// Say what one of this machine's threads is doing, for the gateway (`thread_activity`).
    ReadActivity { req_id: String, channel: String, thread_ts: String },
    /// An excerpt of a Claude Code session's record, for the gateway (`schedule_runs`).
    ReadTranscript { req_id: String, session_id: String },
    /// How many conversations run in each channel here, for the gateway (`accounts::live_counts`).
    ReadLive { req_id: String },
    /// How every thread here stands, for the bot's Home (`gateway::home`).
    ReadThreads { req_id: String },
    /// Run a scheduled task's check program, for the gateway ([`crate::bridge::check_run`]).
    RunCheck { req_id: String, folder: String, command: Vec<String>, timeout_seconds: u64 },
    /// Answer a permission prompt the gateway holds for this thread (the Lead's answer, or the
    /// Owner's press on the gateway's notice).
    PermDecision {
        req_id: String,
        conf_id: String,
        channel: String,
        thread_ts: String,
        allow: bool,
        lead: bool,
        by: String,
        reason: String,
        pick: String,
    },
    /// A refusal that talking won't fix. **No retry.**
    Fatal(Fatal),
}

/// How long an agent's tool call waits for the gateway before giving up (nothing is posted then).
pub const GATEWAY_ANSWER_WAIT: Duration = Duration::from_secs(15);

type AnswerSlot = tokio::sync::oneshot::Sender<Result<serde_json::Value, String>>;

/// An agent's tool call that needs **the gateway's answer** (`ask_channel`, `list_channels`).
///
/// Link frames are otherwise fire-and-forget; this pairs a request with its answer by `req_id`. The
/// gateway's own Bridge uses it too: its uplink loops back into its own fleet, and the answer comes
/// back down the same way a machine's does.
#[derive(Clone)]
pub struct GatewayAsk {
    up: tokio::sync::mpsc::UnboundedSender<LinkFrame>,
    waiting: Arc<std::sync::Mutex<std::collections::HashMap<String, AnswerSlot>>>,
}

impl GatewayAsk {
    pub fn new(up: tokio::sync::mpsc::UnboundedSender<LinkFrame>) -> Self {
        Self {
            up,
            waiting: Default::default(),
        }
    }

    /// Send the request `make` builds around a fresh `req_id`, and wait for its answer.
    pub async fn ask(
        &self,
        make: impl FnOnce(String) -> LinkFrame,
    ) -> Result<serde_json::Value, String> {
        self.ask_within(make, GATEWAY_ANSWER_WAIT).await
    }

    pub async fn ask_within(
        &self,
        make: impl FnOnce(String) -> LinkFrame,
        wait: Duration,
    ) -> Result<serde_json::Value, String> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let req_id = format!("ask-{}-{n}", crate::clock::now_ms());
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.slots().insert(req_id.clone(), tx);
        if self.up.send(make(req_id.clone())).is_err() {
            self.slots().remove(&req_id);
            return Err("the link to the gateway is closed; nothing was posted".into());
        }
        match tokio::time::timeout(wait, rx).await {
            Ok(Ok(result)) => result,
            _ => {
                self.slots().remove(&req_id);
                // The request is out: the gateway may still post and deliver it after we stop
                // waiting, so asking again blind could make it twice
                Err(format!(
                    "the gateway did not answer within {}s. It may still post and deliver this; \
                     before asking again, check the target channel with fetch_messages",
                    wait.as_secs()
                ))
            }
        }
    }

    /// The gateway answered. An answer nobody waits for any more (timed out) is dropped.
    pub fn answer(&self, req_id: &str, result: Result<serde_json::Value, String>) {
        if let Some(tx) = self.slots().remove(req_id) {
            let _ = tx.send(result);
        }
    }

    fn slots(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, AnswerSlot>> {
        self.waiting.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// Answers a machine sends up the link (see [`LinkFrame::ProjectSet`]). Shared by every connection this
/// machine has had, so an answer queued while the link was down goes out on the next one.
pub type Uplink = Arc<tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<LinkFrame>>>;

/// Whether a frame must reach the gateway even when the link it was written to turns out dead.
///
/// After a laptop wakes, its link is usually dead without either side knowing yet: what we write
/// goes into the kernel's buffer and is lost with the connection (and a write that fails is dropped
/// too). For most frames that is fine — they are answers to the gateway's own questions, or are
/// repeated. **A reply cut off by the machine going offline is reported exactly then**, so it is
/// kept until the gateway confirms it ([`Unconfirmed`]) and sent again on the next link.
fn must_arrive(frame: &LinkFrame) -> bool {
    matches!(frame, LinkFrame::AgentReply { outcome, .. }
        if outcome == crate::bridge::turn::CUT_OFF_RESUMED || outcome == crate::bridge::turn::CUT_OFF_STOPPED)
}

/// The frames that [`must_arrive`], written but not yet known to be read. Each is followed by a Ping
/// carrying a number; the gateway answers a Ping only after reading what came before it, so the Pong
/// with that number confirms the frame. Whatever is still here when a link ends is sent on the next.
#[derive(Default)]
pub(crate) struct Unconfirmed {
    pings: u64,
    sent: Vec<(u64, LinkFrame)>,
}

impl Unconfirmed {
    /// `frame` is being written: the payload of the Ping to write right after it.
    fn written(&mut self, frame: LinkFrame) -> Vec<u8> {
        self.pings += 1;
        self.sent.push((self.pings, frame));
        self.pings.to_be_bytes().to_vec()
    }

    /// A Pong came back: everything written before the Ping it answers was read.
    fn ponged(&mut self, payload: &[u8]) {
        if let Ok(n) = <[u8; 8]>::try_from(payload).map(u64::from_be_bytes) {
            self.sent.retain(|(k, _)| *k > n);
        }
    }

    /// A new link: what the last one did not confirm, to write again.
    fn take(&mut self) -> Vec<LinkFrame> {
        std::mem::take(&mut self.sent).into_iter().map(|(_, f)| f).collect()
    }
}

/// Write a frame that [`must_arrive`], with the Ping that will confirm it. `false` = the link broke
/// (the frame stays in `book`, for the next link).
async fn write_confirmed<S>(socket: &mut S, book: &std::sync::Mutex<Unconfirmed>, frame: LinkFrame) -> bool
where
    S: futures_util::Sink<tokio_tungstenite::tungstenite::protocol::Message> + Unpin,
{
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::protocol::Message as M;
    let text = link::encode(&frame);
    let ping = book.lock().unwrap_or_else(|e| e.into_inner()).written(frame);
    socket.send(M::Text(text.into())).await.is_ok() && socket.send(M::Ping(ping.into())).await.is_ok()
}

/// What woke a machine's link loop: something from the gateway, or an answer of ours to send up.
enum Wake {
    Beat(Beat),
    Up(LinkFrame),
}

async fn wake<S: crate::bridge::gateway::LinkRead + Send>(
    socket: &mut S,
    watch: &mut IdleWatch,
    up: &Uplink,
) -> Wake {
    tokio::select! {
        b = beat(socket, watch) => Wake::Beat(b),
        Some(f) = async { up.lock().await.recv().await } => Wake::Up(f),
    }
}

/// A frame from the gateway becomes an upstream message as-is. The bridge that lets **both the dialing side and the
/// accepted side use the same sink** (`Fatal` is a local matter, so it never comes from a frame).
/// `None` for [`LinkFrame::ProjectSet`] — that one only ever goes the other way.
impl FromRelay {
    pub(crate) fn of(frame: LinkFrame) -> Option<Self> {
        use LinkFrame as F;
        Some(match frame {
            F::Ready {
                bot_token,
                home,
                gateway,
                quiet_updates,
                owner,
                system_prompt,
                output_style,
            } => FromRelay::Ready {
                bot_token,
                home,
                gateway,
                quiet_updates,
                owner,
                system_prompt,
                output_style,
            },
            F::SystemPrompt { text } => FromRelay::SystemPrompt { text },
            F::OutputStyle { text } => FromRelay::OutputStyle { text },
            F::Event { name, event } => FromRelay::Event { name, event },
            F::Action { action, body } => FromRelay::Action { action, body },
            F::Linked {
                owner_user_id,
                channel,
                thread_ts,
            } => FromRelay::Linked {
                owner_user_id,
                channel,
                thread_ts,
            },
            F::SetProject {
                channel,
                thread_ts,
                path,
                thread_only,
                create,
            } => FromRelay::SetProject {
                channel,
                thread_ts,
                path,
                thread_only,
                create,
            },
            F::ThreadLeft {
                channel,
                thread_ts,
                to,
                path,
            } => FromRelay::ThreadLeft {
                channel,
                thread_ts,
                to,
                path,
            },
            F::ThreadChunk {
                channel,
                thread_ts,
                session_id,
                path,
                from_machine,
                from_path,
                entry,
                seq,
                last,
                data,
                ..
            } => FromRelay::ThreadChunk {
                channel,
                thread_ts,
                session_id,
                path,
                from_machine,
                from_path,
                entry,
                seq,
                last,
                data,
            },
            F::ChannelGone { channel } => FromRelay::ChannelGone { channel },
            F::Home { channel } => FromRelay::Home { channel },
            F::Update { version, build } => FromRelay::Update { version, build },
            F::Rename { to } => FromRelay::Rename { to },
            F::FileReady {
                id,
                from,
                kind,
                meta,
                size,
                sha256,
            } => FromRelay::FileReady {
                id,
                from,
                kind,
                meta,
                size,
                sha256,
            },
            F::AskAnswer { req_id, result } => FromRelay::AskAnswer { req_id, result },
            // An unreadable delivery is not a frame for us (an older or newer gateway's shape)
            F::AgentMessage { msg } => FromRelay::AgentMessage(serde_json::from_value(msg).ok()?),
            F::ReadProject { req_id, channel } => FromRelay::ReadProject { req_id, channel },
            F::ReadActivity { req_id, channel, thread_ts } => FromRelay::ReadActivity { req_id, channel, thread_ts },
            F::ReadTranscript { req_id, session_id } => FromRelay::ReadTranscript { req_id, session_id },
            F::ReadLive { req_id } => FromRelay::ReadLive { req_id },
            F::ReadThreads { req_id } => FromRelay::ReadThreads { req_id },
            F::RunCheck { req_id, folder, command, timeout_seconds } => FromRelay::RunCheck { req_id, folder, command, timeout_seconds },
            F::PermDecision { req_id, conf_id, channel, thread_ts, allow, lead, by, reason, pick } => {
                FromRelay::PermDecision { req_id, conf_id, channel, thread_ts, allow, lead, by, reason, pick }
            }
            // Answers and asks only ever go the other way
            F::ProjectSet { .. }
            | F::AskChannel { .. }
            | F::EndAsk { .. }
            | F::ThreadActivity { .. }
            | F::ActivityRead { .. }
            | F::ListChannels { .. }
            | F::ReadAccounts { .. }
            | F::SetAccount { .. }
            | F::AllowCopy { .. }
            | F::SetCopyMode { .. }
            | F::Schedule { .. }
            | F::Schedules { .. }
            | F::ScheduleEvent { .. }
            | F::SetChannelInfo { .. }
            | F::CreateChannel { .. }
            | F::JoinChannel { .. }
            | F::InviteToChannel { .. }
            | F::LookUpIssue { .. }
            | F::AgentReply { .. }
            | F::NeedsHuman { .. }
            | F::PermAsk { .. }
            | F::AnswerPermission { .. }
            | F::PermApplied { .. }
            | F::PermClosed { .. }
            | F::AskEnded { .. }
            | F::Farewell { .. }
            | F::ProjectRead { .. }
            | F::Routes { .. }
            | F::PwdOn { .. }
            | F::SetHome { .. }
            | F::MachineHome { .. }
            | F::MachineHost { .. }
            | F::KeychainSplit { .. }
            | F::MachineVersion { .. }
            | F::ChecksCapable { .. }
            | F::ThreadsNow { .. }
            | F::StartUpdate { .. }
            | F::UpdateFailed { .. }
            | F::RenameMachine { .. }
            | F::RenameFailed { .. }
            | F::Machines { .. }
            | F::ChannelList { .. } => {
                return None;
            }
        })
    }
}

/// This process is on its way out (`shutdown`, or a maintenance restart stepping down). **It does not
/// dial the gateway again, nor take a build**: a successor is coming up, and what the gateway hands a
/// process that is leaving is lost with it. Seen 2026-12-07: a machine's old process, killed for
/// stalling, dialled back during its last seconds, was handed a build, and was cut off mid-download by
/// its own hard exit; the successor came up on the old build and the update failed 5 minutes later.
/// A stop owed to one of its threads went the same way, and the successor resumed that thread.
pub static LEAVING: AtomicBool = AtomicBool::new(false);

/// Whether this process is on its way out ([`LEAVING`]).
pub fn leaving() -> bool {
    LEAVING.load(Ordering::SeqCst)
}

pub struct RelayLink {
    url: String,
    api_token: String,
    bridge_id: String,
    stopped: Arc<AtomicBool>,
    up: Uplink,
    /// Whether the link to the gateway is up right now (`status` says so).
    live: Arc<AtomicBool>,
    /// Frames that must arrive, not yet confirmed. Outlives each link.
    unconfirmed: std::sync::Mutex<Unconfirmed>,
}

impl RelayLink {
    pub fn new(url: &str, api_token: &str, bridge_id: &str, up: Uplink, live: Arc<AtomicBool>) -> Self {
        Self {
            url: url.trim_end_matches('/').to_string(),
            api_token: api_token.to_string(),
            bridge_id: bridge_id.to_string(),
            stopped: Arc::new(AtomicBool::new(false)),
            up,
            live,
            unconfirmed: Default::default(),
        }
    }

    /// Keep connected, forwarding what arrives to `tx`. **Does not return** (only when `stop()` is called).
    pub async fn run(&self, tx: tokio::sync::mpsc::Sender<FromRelay>) {
        let mut backoff = RECONNECT_MIN_MS;
        while !self.stopped.load(Ordering::SeqCst) {
            match self.connect_once(&tx).await {
                // The handshake succeeded this time. The next reconnect may start from a short wait
                Ok(true) => backoff = RECONNECT_MIN_MS,
                Ok(false) => {}
                // A refusal talking won't fix. **Say it loudly, but don't give up** — leaving here
                // makes the process exit, and the supervisor's rapid restarts hit systemd's start rate limit
                // and leave the unit `failed` (2026-08-03: a machine was down for 5 hours 15 minutes).
                // Keep reconnecting at intervals until a human fixes it, and it recovers the moment it is fixed
                Err(fatal) => {
                    LogCtx::default().error("bridge", &format!("remote link: {}", fatal.message()));
                    let _ = tx.send(FromRelay::Fatal(fatal)).await;
                }
            }
            if self.stopped.load(Ordering::SeqCst) {
                return;
            }
            if leaving() {
                LogCtx::default().info("bridge", "remote link: closed while this process is leaving — not reconnecting (its successor will)");
                return;
            }
            LogCtx::default().info(
                "bridge",
                &format!("remote link: reconnecting in {backoff}ms (workers keep running)"),
            );
            tokio::time::sleep(Duration::from_millis(backoff)).await;
            backoff = (backoff * 2).min(RECONNECT_MAX_MS);
        }
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }

    /// One connection. `Ok(true)` = got through the handshake (then dropped), `Ok(false)` = didn't connect.
    async fn connect_once(&self, tx: &tokio::sync::mpsc::Sender<FromRelay>) -> Result<bool, Fatal> {
        let target = format!("{}{}", self.url, link::path_for(&self.bridge_id));
        LogCtx::default().info(
            "bridge",
            &format!(
                "remote link: connecting to {target} as \"{}\"",
                self.bridge_id
            ),
        );
        let request = match link::build_request(&target, &self.api_token) {
            Ok(r) => r,
            Err(e) => {
                LogCtx::default().error("bridge", &format!("remote link: {e}"));
                return Ok(false);
            }
        };

        let (mut socket, _) = match tokio_tungstenite::connect_async(request).await {
            Ok(ok) => ok,
            Err(e) => {
                // Tell **refused** apart from **couldn't connect**. The latter is retried quietly
                if let tokio_tungstenite::tungstenite::Error::Http(resp) = &e
                    && let Some(fatal) = Fatal::of(resp.status().as_u16())
                {
                    return Err(fatal);
                }
                LogCtx::default().info("bridge", &format!("remote link: {e}"));
                return Ok(false);
            }
        };
        LogCtx::default().info(
            "bridge",
            &format!("remote link: linked as \"{}\"", self.bridge_id),
        );
        self.live.store(true, Ordering::SeqCst);

        use futures_util::SinkExt;
        use tokio_tungstenite::tungstenite::protocol::Message as M;
        let mut watch = IdleWatch::default();
        let again = self.unconfirmed.lock().unwrap_or_else(|e| e.into_inner()).take();
        if !again.is_empty() {
            LogCtx::default().info(
                "bridge",
                &format!("remote link: sending {} report(s) again that the last link did not confirm", again.len()),
            );
        }
        for frame in again {
            if !write_confirmed(&mut socket, &self.unconfirmed, frame).await {
                self.live.store(false, Ordering::SeqCst);
                return Ok(true);
            }
        }
        loop {
            // **Receive only via `beat`.** Waiting on `next()` directly hangs forever on half-open
            let raw = match wake(&mut socket, &mut watch, &self.up).await {
                // Sending proves nothing about the gateway: the watch is not touched (see `IdleWatch`)
                Wake::Up(frame) if must_arrive(&frame) => {
                    if !write_confirmed(&mut socket, &self.unconfirmed, frame).await {
                        break;
                    }
                    continue;
                }
                Wake::Up(frame) => {
                    if socket.send(M::Text(link::encode(&frame).into())).await.is_err() {
                        break;
                    }
                    continue;
                }
                Wake::Beat(Beat::Text(t)) => t,
                Wake::Beat(Beat::Alive) => continue,
                Wake::Beat(Beat::Pong(payload)) => {
                    self.unconfirmed.lock().unwrap_or_else(|e| e.into_inner()).ponged(&payload);
                    continue;
                }
                Wake::Beat(Beat::Ping) => {
                    if socket.send(M::Ping(Default::default())).await.is_err() {
                        break;
                    }
                    continue;
                }
                Wake::Beat(Beat::Gone(why)) => {
                    LogCtx::default().info("bridge", &format!("remote link: link closed ({why})"));
                    break;
                }
            };
            let Some(out) = link::decode(&raw).and_then(FromRelay::of) else {
                LogCtx::default().info(
                    "bridge",
                    &format!("remote link: dropped an unrecognised frame: {}", {
                        let head: String = raw.chars().take(120).collect();
                        head
                    }),
                );
                continue;
            };
            match &out {
                FromRelay::Ready { home, .. } => LogCtx::default().info(
                    "bridge",
                    &format!(
                        "remote link: ready (Slack token received; kept in memory only){}",
                        home.as_deref()
                            .map(|h| format!(" — home={h}"))
                            .unwrap_or_default()
                    ),
                ),
                FromRelay::Linked {
                    owner_user_id,
                    channel,
                    ..
                } => LogCtx::default().info(
                    "bridge",
                    &format!(
                        "remote link: Owner put this machine in charge — owner={owner_user_id} channel={channel}"
                    ),
                ),
                _ => {}
            }
            if tx.send(out).await.is_err() {
                return Ok(true); // the Bridge itself has ended
            }
        }
        self.live.store(false, Ordering::SeqCst);
        // This is where you'd be tempted to clean up agents by reflex. **Don't.**
        // A dropped link only means the flow from Slack stopped.
        Ok(true)
    }
}

/// The wait before the next reconnect. Reset to the short wait once a handshake succeeds.
pub fn next_backoff(current_ms: u64, handshake_succeeded: bool) -> u64 {
    if handshake_succeeded {
        RECONNECT_MIN_MS
    } else {
        (current_ms * 2).min(RECONNECT_MAX_MS)
    }
}

// ── Which mode to run in (mutually exclusive) ────────────────────────────

/// The Bridge has two entrances, and they **must never be open at once**.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    /// Direct — open Slack's Socket Mode ourselves.
    Direct {
        app_token: String,
        bot_token: String,
    },
    /// Via the gateway — don't touch Slack, dial the gateway. The bot token comes in the handshake.
    Relay {
        url: String,
        api_token: String,
        bridge_id: String,
    },
}

impl Mode {
    /// Which side of a link this Bridge is, from `.env`. **The role is written down, not guessed** —
    /// it used to be inferred from which keys happened to be present, and a half-finished `.env` then
    /// read as a different role rather than as an error.
    pub fn resolve(
        get: impl Fn(&str) -> Option<String>,
        access: &crate::bridge::state::Access,
    ) -> Result<Mode, String> {
        let v = |k: &str| {
            get(k)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        // **No automatic naming.** Don't fall back to the hostname or `default` — machines with
        // colliding names steal each other's Slack messages
        let id = v("AGENTGW_BRIDGE_ID");
        let role = v("AGENTGW_BRIDGE_ROLE").unwrap_or_default();
        match role.to_lowercase().as_str() {
            "machine" => {
                let Some(link) = access.gateway.as_ref().filter(|l| !l.link_url.is_empty()) else {
                    return Err(crate::t!(
                        "This machine doesn't know its gateway: access.json has no `gateway` record.                          Run `agentgw add-machine` for it on the gateway.",
                        "このマシンはゲートウェイを知りません(access.json に `gateway` がありません)。                         ゲートウェイで `agentgw add-machine` を実行してください。"
                    ));
                };
                let Some(api_token) = v("AGENTGW_LINK_TOKEN") else {
                    return Err(crate::t!(
                        ".env has no AGENTGW_LINK_TOKEN, so this machine has no key to present to the                          gateway. Run `agentgw add-machine` for it on the gateway.",
                        ".env に AGENTGW_LINK_TOKEN がありません。ゲートウェイに示す鍵が無い状態です。                         ゲートウェイで `agentgw add-machine` を実行してください。"
                    ));
                };
                let Some(bridge_id) = id else {
                    return Err(crate::t!(
                        "This machine has no name. Set AGENTGW_BRIDGE_ID in .env. It isn't chosen                          automatically: two machines with the same name would take each other's messages.",
                        "このマシンに名前がありません。.env に AGENTGW_BRIDGE_ID を書いてください。                         名前は自動では決めません。同じ名前のマシンが2つあると、互いのメッセージを取り合うためです。"
                    ));
                };
                Ok(Mode::Relay {
                    url: link.link_url.clone(),
                    api_token,
                    bridge_id,
                })
            }
            "gateway" => match (v("SLACK_APP_TOKEN"), v("SLACK_BOT_TOKEN")) {
                (Some(app_token), Some(bot_token)) => Ok(Mode::Direct {
                    app_token,
                    bot_token,
                }),
                _ => Err(crate::t!(
                    "This is the gateway, but .env has no Slack tokens. Run `agentgw install` and                      paste them.",
                    "ここはゲートウェイですが、.env に Slack のトークンがありません。`agentgw install` を                     実行して貼り付けてください。"
                )),
            },
            _ => Err(match role.is_empty() {
                true => crate::t!(
                    ".env doesn't say what this Bridge is: set AGENTGW_BRIDGE_ROLE to `gateway` or                      `machine`. `agentgw install` writes it.",
                    ".env にこの Bridge の役割がありません。AGENTGW_BRIDGE_ROLE に `gateway` か `machine` を                     書いてください(`agentgw install` が書きます)。"
                ),
                false => crate::t!(
                    "AGENTGW_BRIDGE_ROLE in .env is `{role}`, which is neither `gateway` nor `machine`.",
                    ".env の AGENTGW_BRIDGE_ROLE が `{role}` です。`gateway` か `machine` のどちらかです。"
                ),
            }),
        }
    }
}

/// The port machines link on. `AGENTGW_BRIDGE_PORT` when someone wanted a different one.
pub fn link_port(get: impl Fn(&str) -> Option<String>) -> String {
    get("AGENTGW_BRIDGE_PORT")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| gateway::DEFAULT_PORT.to_string())
}

/// The address a name has on this machine, asked of the OS. `None` when nothing answers.
///
/// Used at startup to turn the names in the links' dial URLs into addresses to open. Those names are
/// **ours** — the gateway's own LAN or tailnet name — so this resolver is the right one to ask.
pub fn address_of(name: &str) -> Option<String> {
    if name.is_empty() || name.parse::<std::net::IpAddr>().is_ok() {
        return None;
    }
    let ask = |program: &str, args: &[&str]| -> Option<String> {
        let out = std::process::Command::new(program).args(args).output().ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).to_string())
    };
    // No resolver crate for one lookup: `getent` where there is one, `host` elsewhere (macOS has it)
    let said = match ask("getent", &["hosts", name]) {
        // `192.0.2.20   build-box.lan` — the address comes first
        Some(out) => out.lines().next()?.split_whitespace().next().map(str::to_string),
        // `build-box.lan has address 192.0.2.20`
        None => ask("host", &["-W", "2", name])?
            .lines()
            .find_map(|l| l.rsplit_once("has address "))
            .map(|(_, ip)| ip.trim().to_string()),
    };
    said.filter(|a| !a.is_empty())
}

/// Every address the gateway accepts machines on: **loopback always**, plus whatever each link asks
/// for. **Derived, never stored** — a machine that goes away takes its address with it, so nothing
/// piles up and nothing has to be swept.
///
/// Loopback is not optional: it is where a front that terminates TLS forwards to, and where an ssh
/// tunnel comes out.
pub fn listen_addrs(
    port: &str,
    access: &crate::bridge::state::Access,
    resolve: impl Fn(&str) -> Option<String>,
) -> Vec<String> {
    // **No machines, nothing to accept.** A lone Bridge opens no port at all
    if access.machines.is_empty() {
        return Vec::new();
    }
    let mut out = vec![format!("127.0.0.1:{port}")];
    for link in access.machines.values() {
        if let Some(addr) = link.required_address(&resolve)
            && !out.contains(&addr)
        {
            out.push(addr);
        }
    }
    out
}

/// The listener that accepts machines. Default is `0.0.0.0` (accept on any interface).
///
/// This Bridge does not terminate TLS itself. If a front (Tailscale / SSH tunnel / reverse proxy) is
/// in place, it terminates; if not, it accepts **plain `ws://`**. This link hands the Slack
/// bot token to machines, so exposing it in plain text is exactly that much risk.
/// The call is operational — when [`Listen::is_exposed`] is true, one warning line is logged at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listen {
    /// Every address to accept on. **More than one on purpose**: loopback for whatever terminates TLS in
    /// front (tailscale serve), the LAN address for machines on the same network — without opening
    /// everything the way `0.0.0.0` does.
    pub addrs: Vec<std::net::SocketAddr>,
    /// The shared secret machines present. Generated by `add-child`.
    pub token: String,
}

impl Listen {
    /// The first address, for the lines that name one place (a machine's own inlet has exactly one).
    pub fn addr(&self) -> std::net::SocketAddr {
        self.addrs[0]
    }

    /// Whether any of them is beyond loopback. **Only decides whether to warn**; nothing is refused.
    pub fn is_exposed(&self) -> bool {
        self.addrs.iter().any(|a| !a.ip().is_loopback())
    }
}

/// This process's wiring — upstream (where it gets from) and downstream (who it hands to).
///
/// **The mode has two axes, not a product.** If upstream is a gateway (= we are a machine), there can be no downstream
/// (that would make three tiers). This check is where the "no multi-tier" ruling lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wiring {
    pub upstream: Mode,
    /// Our own name. A machine announces it; a gateway uses it as the target of `pwd <own id>`.
    pub self_id: Option<String>,
    /// Set when accepting machines. **Without it, the usual standalone Bridge**.
    pub children: Option<Listen>,
}

impl Wiring {
    /// `resolve_name` turns a name in a link's dial URL into an address. Those names are **ours**, so
    /// this machine's resolver is the right one to ask; it is passed in so tests need no DNS.
    pub fn resolve(
        get: impl Fn(&str) -> Option<String>,
        access: &crate::bridge::state::Access,
        resolve_name: impl Fn(&str) -> Option<String>,
    ) -> Result<Wiring, String> {
        let v = |k: &str| {
            get(k)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let upstream = Mode::resolve(&get, access)?;
        let self_id = v("AGENTGW_BRIDGE_ID");
        if !matches!(upstream, Mode::Direct { .. }) {
            return Ok(Wiring {
                upstream,
                self_id,
                children: None,
            });
        }
        let addrs = listen_addrs(&link_port(&get), access, resolve_name);
        // **Without machines it is the usual standalone Bridge** — nothing to accept, nothing to open
        if addrs.is_empty() {
            return Ok(Wiring {
                upstream,
                self_id,
                children: None,
            });
        }
        let Some(token) = v("AGENTGW_LINK_TOKEN") else {
            return Err(crate::t!(
                "This is the gateway, but .env has no AGENTGW_LINK_TOKEN. Machines can't connect                  without a secret key; `agentgw add-machine` creates one.",
                "ここはゲートウェイですが、.env に AGENTGW_LINK_TOKEN がありません。秘密鍵が無いと                 マシンはつながれません。`agentgw add-machine` を実行すると作られます。"
            ));
        };
        // A gateway with no name can't be the target of `pwd <own id>`. It is not decided automatically
        if self_id.is_none() {
            return Err(crate::t!(
                "To accept machines, this gateway needs a name: set AGENTGW_BRIDGE_ID in .env.                  `pwd <name>:<path>` uses it, so it isn't chosen automatically.",
                "マシンを受け入れるには、このゲートウェイに名前が必要です。.env に AGENTGW_BRIDGE_ID を                 書いてください。`pwd <名前>:<パス>` で使う名前なので、自動では決めません。"
            ));
        }
        Ok(Wiring {
            upstream,
            self_id,
            children: Some(Listen {
                addrs: parse_listens(&addrs.join(","))?,
                token,
            }),
        })
    }
}

/// Read `host:port`. **Accepts on any interface** (default `0.0.0.0`).
///
/// It used to allow only loopback. Since it doesn't terminate TLS itself, it was built to always go through
/// a front (Tailscale / SSH tunnel / reverse proxy). **Opened up on 2026-08-02 by user decision** —
/// whether to put a front in is an operational choice. When opened,
/// [`Listen::is_exposed`] is true and one warning line is logged at startup.
/// One or more `host:port`, comma separated. **Every one of them is opened.**
fn parse_listens(listen: &str) -> Result<Vec<std::net::SocketAddr>, String> {
    let addrs = listen
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(parse_listen)
        .collect::<Result<Vec<_>, String>>()?;
    if addrs.is_empty() {
        return Err(crate::t!(
            "there is no address to accept machines on",
            "マシンを受け付けるアドレスがありません"
        ));
    }
    Ok(addrs)
}

fn parse_listen(listen: &str) -> Result<std::net::SocketAddr, String> {
    let (host, port) = listen.rsplit_once(':').ok_or_else(|| {
        crate::t!(
            "an address to accept machines on must be host:port, not {listen}",
            "マシンを受け付けるアドレスは host:port の形です。今の値: {listen}"
        )
    })?;
    let host = host.trim_matches(['[', ']']);
    let port: u16 = port
        .parse()
        .map_err(|_| crate::t!("AGENTGW_LINK_LISTEN has an invalid port: {port}", "AGENTGW_LINK_LISTEN のポートが正しくありません: {port}"))?;
    let ip: std::net::IpAddr = if host == "localhost" {
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
    } else {
        host.parse()
            .map_err(|_| crate::t!("AGENTGW_LINK_LISTEN has an invalid host: {host}", "AGENTGW_LINK_LISTEN のホストが正しくありません: {host}"))?
    };
    Ok(std::net::SocketAddr::new(ip, port))
}

/// The machines the gateway **goes to pick up**. `AGENTGW_CHILD_URLS=desktop=wss://a,laptop=wss://b`.
///
/// **The default is the machine dialing** — set this only when the gateway is behind NAT and machines can't
/// reach it. **Not an automatic fallback** (once the gateway holds a machine's URL, the choice is made;
/// "wait first, then dial if that fails" would make an unreachable machine indistinguishable from an unconfigured one).
pub fn child_urls(raw: &str) -> Vec<(String, String)> {
    raw.split(',')
        .filter_map(|pair| {
            let (id, url) = pair.split_once('=')?;
            let (id, url) = (id.trim(), url.trim().trim_end_matches('/'));
            (!id.is_empty() && !url.is_empty()).then(|| (id.to_string(), url.to_string()))
        })
        .collect()
}

/// The role line of `status` — **always shown** (it's the first place to look when the config is wrong,
/// so staying silent on a machine leaves no clue). **The role is decided by `.env` alone** — it doesn't look at processes, so
/// it shows even when the Bridge isn't running (which is exactly when you want to read it).
/// If `Wiring::resolve` rejects the config, its reason is shown as is — the only place to learn why
/// a Bridge can't start without opening the logs.
pub fn role_line(
    env: &std::collections::HashMap<String, String>,
    access: &crate::bridge::state::Access,
) -> String {
    let wiring = match Wiring::resolve(|k| env.get(k).cloned(), access, address_of) {
        Ok(w) => w,
        Err(why) => {
            let why = why.lines().next().unwrap_or("");
            return crate::t!("Role: can't tell — {why}", "役割: 判定できません — {why}");
        }
    };
    let name = wiring
        .self_id
        .as_deref()
        .map(|n| crate::t!(" \"{n}\"", "「{n}」"))
        .unwrap_or_default();
    match (&wiring.upstream, &wiring.children) {
        (Mode::Direct { .. }, Some(l)) => {
            // Every address, not just the first: a gateway opens one per way in that a machine needs
            let addr = l.addrs.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", ");
            crate::t!(
                "Role: gateway{name} — talks to Slack, accepts machines on {addr}",
                "役割: ゲートウェイ{name} — Slack とやり取りし、マシンを {addr} で受け付け"
            )
        }
        (Mode::Direct { .. }, None) => crate::t!(
            "Role: gateway{name} — talks to Slack, no other machines",
            "役割: ゲートウェイ{name} — Slack とやり取りする(ほかのマシンなし)"
        ),
        (Mode::Relay { url, .. }, _) => crate::t!(
            "Role: machine{name} — connects to the gateway at {url}",
            "役割: マシン{name} — ゲートウェイ {url} につなぐ"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Of the refusal reasons, **only those that call for a change of behaviour** are fatal.

    #[test]
    fn only_a_refusal_we_cannot_talk_our_way_out_of_is_fatal() {
        assert_eq!(Fatal::of(401), Some(Fatal::BadToken));
        assert_eq!(Fatal::of(426), Some(Fatal::WrongVersion));
        assert_eq!(Fatal::of(400), Some(Fatal::BadBridgeId));
        // Just didn't connect / the peer is down = retry quietly
        for status in [404, 500, 502, 503, 301, 200] {
            assert_eq!(Fatal::of(status), None, "{status}");
        }
    }


    #[test]
    fn the_backoff_grows_then_resets_on_a_good_handshake() {
        let mut b = RECONNECT_MIN_MS;
        for expected in [2_000, 4_000, 8_000, 16_000, 30_000, 30_000] {
            b = next_backoff(b, false);
            assert_eq!(b, expected);
        }
        // Once a handshake has succeeded, the next wait starts short
        assert_eq!(next_backoff(b, true), RECONNECT_MIN_MS);
    }

    // ── Mode selection ──────────────────────────────────────────────────────

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let map: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k: &str| map.get(k).cloned()
    }

    use crate::bridge::state::{Access, Link};

    /// A gateway with these machines recorded.
    fn with_machines(pairs: &[(&str, Link)]) -> Access {
        Access {
            machines: pairs.iter().map(|(k, l)| (k.to_string(), l.clone())).collect(),
            ..Default::default()
        }
    }

    fn a_link(kind: &str, url: &str) -> Link {
        Link {
            kind: kind.into(),
            link_url: url.into(),
            ..Default::default()
        }
    }

    /// `hub.lan` is ours, and it is the only name this test's resolver knows.
    fn here(name: &str) -> Option<String> {
        (name == "hub.lan").then(|| "192.0.2.10".to_string())
    }

    #[test]
    fn the_gateway_is_the_one_holding_the_slack_tokens() {
        assert_eq!(
            Mode::resolve(
                env(&[
                    ("AGENTGW_BRIDGE_ROLE", "gateway"),
                    ("SLACK_APP_TOKEN", "xapp-1"),
                    ("SLACK_BOT_TOKEN", "xoxb-1")
                ]),
                &Access::default()
            )
            .unwrap(),
            Mode::Direct {
                app_token: "xapp-1".into(),
                bot_token: "xoxb-1".into()
            }
        );
        // Half the tokens is not a different role, it is a broken gateway
        let e = Mode::resolve(
            env(&[("AGENTGW_BRIDGE_ROLE", "gateway"), ("SLACK_APP_TOKEN", "xapp-1")]),
            &Access::default(),
        )
        .unwrap_err();
        assert!(e.contains("no Slack tokens"), "{e}");
    }

    /// **The role is written down, not guessed.** It used to be inferred from which keys happened to be
    /// present, so a half-finished `.env` read as a different role instead of as an error.
    #[test]
    fn a_bridge_that_does_not_say_what_it_is_refuses_to_start() {
        let e = Mode::resolve(env(&[("SLACK_APP_TOKEN", "xapp-1")]), &Access::default()).unwrap_err();
        assert!(e.contains("AGENTGW_BRIDGE_ROLE"), "{e}");
        // **`Gateway` still works** — only a real typo is refused, and it is quoted back as written
        assert!(
            Mode::resolve(
                env(&[
                    ("AGENTGW_BRIDGE_ROLE", "Gateway"),
                    ("SLACK_APP_TOKEN", "xapp-1"),
                    ("SLACK_BOT_TOKEN", "xoxb-1")
                ]),
                &Access::default()
            )
            .is_ok()
        );
        let typo = Mode::resolve(env(&[("AGENTGW_BRIDGE_ROLE", "Gatway")]), &Access::default())
            .unwrap_err();
        assert!(typo.contains("`Gatway`"), "{typo}");
    }

    #[test]
    fn a_machine_dials_the_gateway_its_record_names() {
        let access = Access {
            gateway: Some(a_link(Link::TAILSCALE, "wss://r")),
            ..Default::default()
        };
        assert_eq!(
            Mode::resolve(
                env(&[
                    ("AGENTGW_BRIDGE_ROLE", "machine"),
                    ("AGENTGW_LINK_TOKEN", "s"),
                    ("AGENTGW_BRIDGE_ID", "desktop"),
                ]),
                &access
            )
            .unwrap(),
            Mode::Relay {
                url: "wss://r".into(),
                api_token: "s".into(),
                bridge_id: "desktop".into()
            }
        );
        // No record = it doesn't know where its gateway is
        let lost = Mode::resolve(
            env(&[
                ("AGENTGW_BRIDGE_ROLE", "machine"),
                ("AGENTGW_LINK_TOKEN", "s"),
                ("AGENTGW_BRIDGE_ID", "desktop"),
            ]),
            &Access::default(),
        )
        .unwrap_err();
        assert!(lost.contains("doesn't know its gateway"), "{lost}");
    }

    /// **No automatic naming.** Falling back to `default` makes multiple machines all collide.
    #[test]
    fn a_machine_without_a_name_refuses_to_start() {
        let access = Access {
            gateway: Some(a_link(Link::TAILSCALE, "wss://r")),
            ..Default::default()
        };
        let e = Mode::resolve(
            env(&[("AGENTGW_BRIDGE_ROLE", "machine"), ("AGENTGW_LINK_TOKEN", "s")]),
            &access,
        )
        .unwrap_err();
        assert!(e.contains("AGENTGW_BRIDGE_ID"), "{e}");
        assert!(e.contains("take each other's messages"), "{e}");
    }

    /// An empty string is the same as absent. A .env left with just `SLACK_APP_TOKEN=` doesn't block startup.
    #[test]
    fn an_empty_value_counts_as_absent() {
        let access = Access {
            gateway: Some(a_link(Link::TAILSCALE, "wss://r")),
            ..Default::default()
        };
        assert!(matches!(
            Mode::resolve(
                env(&[
                    ("AGENTGW_BRIDGE_ROLE", "machine"),
                    ("SLACK_APP_TOKEN", "   "),
                    ("AGENTGW_LINK_TOKEN", "s"),
                    ("AGENTGW_BRIDGE_ID", "desktop"),
                ]),
                &access
            ),
            Ok(Mode::Relay { .. })
        ));
    }

    // ── Wiring (upstream × downstream) ──────────────────────────────────────

    fn parent(extra: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut v: Vec<(String, String)> = [
            ("AGENTGW_BRIDGE_ROLE", "gateway"),
            ("SLACK_APP_TOKEN", "xapp-1"),
            ("SLACK_BOT_TOKEN", "xoxb-1"),
            ("AGENTGW_BRIDGE_ID", "vps"),
        ]
        .iter()
        .map(|(k, x)| (k.to_string(), x.to_string()))
        .collect();
        v.extend(extra.iter().map(|(k, x)| (k.to_string(), x.to_string())));
        v
    }

    fn wire(pairs: &[(String, String)], access: &Access) -> Result<Wiring, String> {
        let owned: Vec<(String, String)> = pairs.to_vec();
        Wiring::resolve(
            move |k| {
                owned
                    .iter()
                    .find(|(key, _)| key == k)
                    .map(|(_, v)| v.clone())
            },
            access,
            here,
        )
    }

    /// With no machines recorded there is nothing to accept — **the usual standalone Bridge**, and no
    /// port opened at all. This is the main regression guard.
    #[test]
    fn a_bridge_with_no_machines_opens_nothing() {
        let w = wire(&parent(&[]), &Access::default()).unwrap();
        assert!(w.children.is_none());
        assert!(matches!(w.upstream, Mode::Direct { .. }));
    }

    /// **Loopback always, plus what each link asks for.** Derived from the records every start-up, so a
    /// machine that goes away takes its address with it.
    #[test]
    fn the_open_addresses_come_from_the_machines() {
        let access = with_machines(&[
            // A front terminates this one and hands it to our loopback: nothing extra to open
            ("fronted", a_link(Link::TAILSCALE, "wss://hub.example.ts.net")),
            ("lan", a_link(Link::LAN, "ws://hub.lan:8787")),
            // Its exit is our loopback too
            ("tunnelled", a_link(Link::TUNNEL, "ws://127.0.0.1:8799")),
        ]);
        let w = wire(&parent(&[("AGENTGW_LINK_TOKEN", "s3cret")]), &access).unwrap();
        let l = w.children.unwrap();
        let addrs: Vec<String> = l.addrs.iter().map(|a| a.to_string()).collect();
        assert_eq!(addrs, vec!["127.0.0.1:8787", "192.0.2.10:8787"]);
        assert_eq!(l.token, "s3cret");
        assert_eq!(w.self_id.as_deref(), Some("vps"));
        assert!(l.is_exposed());

        // Take the LAN machine away and its address goes with it
        let alone = with_machines(&[("fronted", a_link(Link::TAILSCALE, "wss://hub.example.ts.net"))]);
        let w = wire(&parent(&[("AGENTGW_LINK_TOKEN", "s3cret")]), &alone).unwrap();
        let l = w.children.unwrap();
        assert_eq!(l.addr().to_string(), "127.0.0.1:8787");
        assert!(!l.is_exposed());
    }

    /// A different port is asked for in one place, not spelled into every address.
    #[test]
    fn the_port_is_asked_for_once() {
        let access = with_machines(&[("lan", a_link(Link::LAN, "ws://hub.lan:8788"))]);
        let w = wire(
            &parent(&[("AGENTGW_LINK_TOKEN", "s3cret"), ("AGENTGW_BRIDGE_PORT", "8788")]),
            &access,
        )
        .unwrap();
        let addrs: Vec<String> = w.children.unwrap().addrs.iter().map(|a| a.to_string()).collect();
        assert_eq!(addrs, vec!["127.0.0.1:8788", "192.0.2.10:8788"]);
    }

    #[test]
    fn a_gateway_with_machines_but_no_key_refuses_to_start() {
        let access = with_machines(&[("lan", a_link(Link::LAN, "ws://hub.lan:8787"))]);
        let e = wire(&parent(&[]), &access).unwrap_err();
        assert!(e.contains("AGENTGW_LINK_TOKEN"), "{e}");
    }

    /// A gateway with no name can't be the target of `pwd <own id>`. **Not decided automatically.**
    #[test]
    fn a_parent_without_a_name_refuses_to_start() {
        let mut pairs = parent(&[("AGENTGW_LINK_TOKEN", "s3cret")]);
        pairs.retain(|(k, _)| k != "AGENTGW_BRIDGE_ID");
        let access = with_machines(&[("lan", a_link(Link::LAN, "ws://hub.lan:8787"))]);
        let e = wire(&pairs, &access).unwrap_err();
        assert!(e.contains("AGENTGW_BRIDGE_ID"), "{e}");
    }

    /// The table of machines to pick up. **Whitespace and a trailing / are stripped. Broken pairs are silently dropped**
    /// (safer to treat that machine as absent than to build a half-valid destination).
    #[test]
    fn the_child_url_table_is_read_pair_by_pair() {
        assert_eq!(
            child_urls("desktop=wss://a.example/ , laptop=wss://b.example"),
            vec![
                ("desktop".to_string(), "wss://a.example".to_string()),
                ("laptop".to_string(), "wss://b.example".to_string()),
            ]
        );
        assert!(child_urls("").is_empty());
        assert!(child_urls("desktop").is_empty());
        assert!(child_urls("=wss://a").is_empty());
        assert!(child_urls("desktop=").is_empty());
    }

    /// **A real-data check at the point where the routes merge**: JSON in the shape the Relay sends must become
    /// the same `InboundMsg` as a direct connection. If this breaks, messages stop arriving only via the Relay.
    #[test]
    fn an_event_the_relay_forwards_becomes_the_same_inbound_message() {
        let event = serde_json::json!({
            "type": "message",
            "ts": "1700000000.000100",
            "channel": "C1",
            "user": "U1",
            "text": "<@U_BOT> hello"
        });
        let msg = crate::chat::slack::inbound_from_relay("message", &event).expect("読めること");
        assert_eq!(msg.channel, "C1");
        assert_eq!(msg.user.as_deref(), Some("U1"));
        assert_eq!(msg.text, "<@U_BOT> hello");
        assert_eq!(msg.ts, "1700000000.000100");
    }

    #[test]
    fn an_event_the_relay_could_not_encode_is_dropped_not_guessed() {
        assert!(crate::chat::slack::inbound_from_relay("message", &serde_json::json!({})).is_none());
        assert!(
            crate::chat::slack::inbound_from_relay("app_mention", &serde_json::json!({"channel": "C1"}))
                .is_none()
        );
    }

    /// Only buttons of the form `perm:<action>:<reqId>` are picked up. Anything else isn't the Bridge's concern.
    #[test]
    fn a_forwarded_button_becomes_a_perm_click() {
        let click = crate::chat::slack::perm_click_from_relay(
            &serde_json::json!({"action_id": "perm:allow-channel:req-7"}),
            &serde_json::json!({"user": {"id": "U_OWNER"}}),
        )
        .expect("読めること");
        assert_eq!(click.req_id, "req-7");
        assert_eq!(click.action, "allow-channel");
        assert_eq!(click.by, "U_OWNER");
        assert_eq!(click.value, "");

        let click = crate::chat::slack::perm_click_from_relay(
            &serde_json::json!({"action_id": "perm:mkdir-yes:folder", "value": "v"}),
            &serde_json::json!({"container": {"message_ts": "9.9"}}),
        )
        .expect("a button with a value");
        assert_eq!((click.value.as_str(), click.message_ts.as_str()), ("v", "9.9"));

        for other in ["something_else", "perm", "perm:allow"] {
            assert!(
                crate::chat::slack::perm_click_from_relay(
                    &serde_json::json!({ "action_id": other }),
                    &serde_json::json!({})
                )
                .is_none(),
                "{other}"
            );
        }
    }

    /// **A cut-off report written to a link that is already dead comes again on the next link**, and
    /// once the gateway has read it (its Pong came back), never again. The first link here is what a
    /// laptop has right after it wakes: the report is written, and the link dies with it unread.
    #[tokio::test]
    async fn a_report_written_to_a_dead_link_is_sent_again_on_the_next() {
        use futures_util::StreamExt;
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
        use tokio_tungstenite::tungstenite::protocol::Message as M;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (up_tx, up_rx) = tokio::sync::mpsc::unbounded_channel();
        let report = LinkFrame::AgentReply {
            channel: "C2".into(),
            thread_ts: "9.1".into(),
            ts: String::new(),
            text: String::new(),
            needs_human: false,
            outcome: crate::bridge::turn::CUT_OFF_RESUMED.into(),
            posted_in_asker: false,
            kind: String::new(),
            covers: Vec::new(),
            files: Vec::new(),
        };
        up_tx.send(report).unwrap();
        let l = Arc::new(RelayLink::new(
            &format!("ws://{addr}"),
            "tok",
            "laptop",
            Arc::new(tokio::sync::Mutex::new(up_rx)),
            Arc::new(AtomicBool::new(false)),
        ));
        let (tx, _rx) = tokio::sync::mpsc::channel(64);
        let runner = {
            let l = l.clone();
            tokio::spawn(async move { l.run(tx).await })
        };
        let next_link = || async {
            let (stream, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept()).await.unwrap().unwrap();
            tokio_tungstenite::accept_hdr_async(stream, |_: &Request, mut resp: Response| {
                resp.headers_mut().insert("sec-websocket-protocol", link::LINK_SUBPROTOCOL.parse().unwrap());
                Ok(resp)
            })
            .await
            .unwrap()
        };
        // Read for `ms`: how many cut-off reports arrived (answering Pings as it reads)
        async fn reports_in<S>(ws: &mut tokio_tungstenite::WebSocketStream<S>, ms: u64) -> usize
        where
            S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
        {
            let mut n = 0;
            let until = tokio::time::Instant::now() + Duration::from_millis(ms);
            while let Ok(Some(Ok(m))) = tokio::time::timeout_at(until, ws.next()).await {
                if let M::Text(t) = m
                    && t.contains(crate::bridge::turn::CUT_OFF_RESUMED)
                {
                    n += 1;
                }
            }
            n
        }

        // 1st link: written, never read — the link dies with it
        let first = next_link().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(first);
        // 2nd link: it comes again, and this time it is read
        let mut second = next_link().await;
        assert_eq!(reports_in(&mut second, 1_500).await, 1, "sent again on the next link");
        drop(second);
        // 3rd link: the gateway read it, so it is not sent a third time
        let mut third = next_link().await;
        assert_eq!(reports_in(&mut third, 1_500).await, 0, "confirmed, so not sent again");
        l.stop();
        runner.abort();
    }

    /// The dial target is built including the path — the connection string's URL has no path.
    #[test]
    fn the_path_is_built_from_the_bridge_id() {
        let (_up, up_rx) = tokio::sync::mpsc::unbounded_channel();
        let l = RelayLink::new(
            "wss://relay.example/",
            "tok",
            "desktop",
            Arc::new(tokio::sync::Mutex::new(up_rx)),
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(l.url, "wss://relay.example");
        assert_eq!(
            format!("{}{}", l.url, link::path_for(&l.bridge_id)),
            "wss://relay.example/bridge/desktop"
        );
    }

    /// The first line of `status`. **Staying silent with the role misread is the worst**, so every shape
    /// and "can't tell" are pinned.
    #[test]
    fn role_line_names_the_role() {
        let env = |pairs: &[(&str, &str)]| -> std::collections::HashMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let line = |pairs: &[(&str, &str)], access: &Access| role_line(&env(pairs), access);

        let solo = line(
            &[
                ("AGENTGW_BRIDGE_ROLE", "gateway"),
                ("SLACK_APP_TOKEN", "xapp-1"),
                ("SLACK_BOT_TOKEN", "xoxb-1"),
            ],
            &Access::default(),
        );
        assert!(solo.starts_with("Role: gateway — talks to Slack, no other machines"), "{solo}");

        let parent = line(
            &[
                ("AGENTGW_BRIDGE_ROLE", "gateway"),
                ("SLACK_APP_TOKEN", "xapp-1"),
                ("SLACK_BOT_TOKEN", "xoxb-1"),
                ("AGENTGW_BRIDGE_ID", "mac"),
                ("AGENTGW_LINK_TOKEN", "k"),
            ],
            &with_machines(&[("lan", a_link(Link::LAN, "ws://hub.lan:8787"))]),
        );
        assert!(parent.contains("Role: gateway \"mac\""), "{parent}");
        // `role_line` asks the real resolver, which knows nothing of this test's names — loopback is
        // what is certain, and that it says every address rather than one is what matters here
        assert!(parent.contains("accepts machines on 127.0.0.1:8787"), "{parent}");

        let dialing = line(
            &[
                ("AGENTGW_BRIDGE_ROLE", "machine"),
                ("AGENTGW_LINK_TOKEN", "k"),
                ("AGENTGW_BRIDGE_ID", "laptop"),
            ],
            &Access {
                gateway: Some(a_link(Link::TAILSCALE, "wss://p.example")),
                ..Default::default()
            },
        );
        assert!(dialing.contains("Role: machine \"laptop\""), "{dialing}");
        assert!(dialing.contains("wss://p.example"), "{dialing}");

        // A config that can't start is exactly when status needs to give the reason (without opening the logs)
        let broken = line(&[], &Access::default());
        assert!(broken.starts_with("Role: can't tell"), "{broken}");
    }
}

#[cfg(test)]
mod gateway_ask_tests {
    use super::*;

    #[tokio::test]
    async fn an_answer_is_matched_to_its_request() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let ask = GatewayAsk::new(tx);
        let a2 = ask.clone();
        let waiter = tokio::spawn(async move {
            a2.ask(|id| LinkFrame::ListChannels { req_id: id, channel_id: None }).await
        });
        let Some(LinkFrame::ListChannels { req_id, .. }) = rx.recv().await else {
            panic!("no request went up")
        };
        ask.answer(&req_id, Ok(serde_json::json!({"channels": []})));
        assert_eq!(waiter.await.unwrap().unwrap()["channels"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn no_answer_is_an_error_naming_the_wait() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let e = GatewayAsk::new(tx)
            .ask_within(
                |id| LinkFrame::ListChannels { req_id: id, channel_id: None },
                Duration::from_millis(30),
            )
            .await;
        let e = e.unwrap_err();
        assert!(e.contains("did not answer"));
        // The gateway may still post and deliver it: claiming otherwise invites a second request
        assert!(!e.contains("nothing was posted") && e.contains("fetch_messages"), "{e}");
    }

    #[test]
    fn the_full_wait_is_15s() {
        assert_eq!(GATEWAY_ANSWER_WAIT, Duration::from_secs(15));
    }

    #[tokio::test]
    async fn an_answer_nobody_waits_for_is_dropped() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        GatewayAsk::new(tx).answer("nobody", Ok(serde_json::Value::Null));
    }
}
