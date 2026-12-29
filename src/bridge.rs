//! Bridge — the core that sits between Slack and the agent. This file holds only **the starting point of the assembly**:
//! the `Bridge` struct, [`Deps`] for receiving the outside world (Slack, the agent, the clock — [`crate::chat::Chat`], [`crate::agent::Agent`], [`crate::clock::Clock`]),
//! `run()` (wiring and the select loop), and start-up, shutdown and restart.
//!
//! Each feature's `impl Bridge` lives in its own child module:
//! [`inbound`](crate::bridge::inbound) (receiving and gates) / [`turn`](crate::bridge::turn) (hooks, turns, permissions, the silence watch, progress) /
//! [`worker`](crate::bridge::worker) (starting agents, the pool, recovery) / [`command`](crate::bridge::command) (parsing and running commands).
//! State and logs kept on disk are in [`state`],
//! the gateway side in [`gateway`], and the machine side of the connection in [`machine`].

pub mod command;
pub mod machine;
pub mod gateway;
pub mod inbound;
pub mod turn;
pub mod state;
pub mod worker;
pub mod asks;
pub mod activity;
pub mod marks;
pub mod mirror;
pub mod plan;
pub mod perm_screen;
pub mod thread_lang;
pub mod done_check;
mod done_mark;
pub mod owner_todos;
pub mod accounts;
pub mod limits;
pub mod check_run;
mod confirm;

use crate::agent::claude::HookIntake;
use crate::agent::claude::Claude;
use crate::bridge::command::CmdFx;
use crate::bridge::state as bridge;
use crate::chat::InboundMsg;
use crate::log::LogCtx;
use crate::chat::ThreadKey;
use crate::bridge::turn::{PermPending, Stall};
use crate::chat::slack;
use crate::mcp;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// The process signals the main loop listens to. The contract is SIGTERM / SIGINT = graceful
/// shutdown, SIGHUP = reread access / threads, SIGUSR1 = maintenance restart. One field per signal,
/// so the loop's `select!` can wait on all of them at once.
struct Signals {
    term: os_signal::Terminate,
    int: os_signal::Interrupt,
    hup: os_signal::Hangup,
    usr1: os_signal::User1,
}

impl Signals {
    fn new() -> std::io::Result<Self> {
        Ok(Signals {
            term: os_signal::terminate()?,
            int: os_signal::interrupt()?,
            hup: os_signal::hangup()?,
            usr1: os_signal::user1()?,
        })
    }
}

#[cfg(unix)]
mod os_signal {
    use tokio::signal::unix::{Signal, SignalKind, signal};

    /// One Unix signal.
    pub struct One(Signal);

    impl One {
        fn of(kind: SignalKind) -> std::io::Result<Self> {
            Ok(One(signal(kind)?))
        }
        pub async fn recv(&mut self) {
            self.0.recv().await;
        }
    }

    pub type Terminate = One;
    pub type Interrupt = One;
    pub type Hangup = One;
    pub type User1 = One;
    pub fn terminate() -> std::io::Result<One> {
        One::of(SignalKind::terminate())
    }
    pub fn interrupt() -> std::io::Result<One> {
        One::of(SignalKind::interrupt())
    }
    pub fn hangup() -> std::io::Result<One> {
        One::of(SignalKind::hangup())
    }
    pub fn user1() -> std::io::Result<One> {
        One::of(SignalKind::user_defined1())
    }
}

/// Windows has no signals to send a background process. Console close / system shutdown / Ctrl+C
/// still count, and the rest arrive as **request files** that `agentgw restart` / `shutdown` leave
/// in the state directory (`crate::service::windows`), looked for once a second.
#[cfg(windows)]
mod os_signal {
    use crate::service::windows::{Request, take};
    use crate::state_dir::StateDir;
    use tokio::signal::windows::{CtrlC, CtrlClose, CtrlShutdown, ctrl_c, ctrl_close, ctrl_shutdown};

    /// A request file, looked for every second.
    pub struct Polled {
        dir: StateDir,
        what: Request,
        tick: tokio::time::Interval,
    }
    impl Polled {
        /// A request left from before this process started is stale (a restart that timed out
        /// and was forced): dropped, or a fresh serve would act on it at once.
        fn of(what: Request) -> Self {
            let dir = StateDir::resolve();
            crate::service::windows::clear(&dir, what);
            Polled { dir, what, tick: tokio::time::interval(std::time::Duration::from_secs(1)) }
        }
        pub async fn recv(&mut self) {
            loop {
                self.tick.tick().await;
                if take(&self.dir, self.what) {
                    return;
                }
            }
        }
    }

    pub struct Terminate {
        close: CtrlClose,
        shutdown: CtrlShutdown,
        asked: Polled,
    }
    pub fn terminate() -> std::io::Result<Terminate> {
        Ok(Terminate { close: ctrl_close()?, shutdown: ctrl_shutdown()?, asked: Polled::of(Request::Shutdown) })
    }
    impl Terminate {
        pub async fn recv(&mut self) {
            tokio::select! {
                _ = self.close.recv() => {}
                _ = self.shutdown.recv() => {}
                _ = self.asked.recv() => {}
            }
        }
    }

    pub struct Interrupt(CtrlC);
    pub fn interrupt() -> std::io::Result<Interrupt> {
        Ok(Interrupt(ctrl_c()?))
    }
    impl Interrupt {
        pub async fn recv(&mut self) {
            self.0.recv().await;
        }
    }

    pub type Hangup = Polled;
    pub type User1 = Polled;
    pub fn hangup() -> std::io::Result<Polled> {
        Ok(Polled::of(Request::Reload))
    }
    pub fn user1() -> std::io::Result<Polled> {
        Ok(Polled::of(Request::Restart))
    }
}

/// How often progress messages are pushed to Slack. The board also throttles to once a second per thread on its own.
const FLUSH_INTERVAL: Duration = Duration::from_millis(500);
/// A flush-tick step that holds the loop this long is worth a line: at 500ms it has already eaten
/// a whole tick, and everything waiting on the loop (an inbound Slack message, a hook, a tool call)
/// waited with it.
const SLOW_STEP_MS: u64 = 500;

/// How long each start-up step took, for one log line: `412ms (login_kill=3ms restore_pools=120ms …)`.
/// Every step is listed, fast or not, so a slow start shows which step it was.
struct StepTimes {
    started: std::time::Instant,
    last: std::time::Instant,
    steps: Vec<(&'static str, u128)>,
}

impl StepTimes {
    fn start() -> Self {
        let now = std::time::Instant::now();
        Self { started: now, last: now, steps: Vec::new() }
    }

    /// The step that just ended: the time since the previous lap.
    fn lap(&mut self, name: &'static str) {
        let now = std::time::Instant::now();
        self.steps.push((name, now.duration_since(self.last).as_millis()));
        self.last = now;
    }

    fn total_ms(&self) -> u128 {
        self.last.duration_since(self.started).as_millis()
    }
}

impl std::fmt::Display for StepTimes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let steps: Vec<String> = self.steps.iter().map(|(n, ms)| format!("{n}={ms}ms")).collect();
        write!(f, "{}ms ({})", self.total_ms(), steps.join(" "))
    }
}


/// Posts a start / stop notice to `target`. **Failures are only logged**; they stop nothing.
async fn post_notice_to(chat: &dyn crate::chat::Chat, target: &bridge::NoticeTarget, text: &str, ctx: &LogCtx) {
    match target {
        bridge::NoticeTarget::Home(ch) => {
            slack::Api::brief_call(
                &format!("home notice post failed for {ch}"),
                chat.post_message_no_unfurl(&ch, text, None),
                ctx,
            )
            .await;
        }
        // Without a home channel, fall back to the Owner's DM.
        // Reopening a DM returns the same id, so open it on the spot and post
        bridge::NoticeTarget::OwnerDm(owner) => match chat.open_dm(&owner).await {
            Ok(ch) => {
                slack::Api::brief_call(
                    &format!("owner DM notice post failed for {owner}"),
                    chat.post_message_no_unfurl(&ch, text, None),
                    ctx,
                )
                .await;
            }
            Err(e) => ctx.error(
                "bridge",
                &format!("home notice skipped: could not open a DM with {owner}: {e}"),
            ),
        },
        bridge::NoticeTarget::None_ => ctx.info(
            "bridge",
            "home notice skipped: no home_channel and no owner — nothing to notify",
        ),
    }
}


/// The note left in threads with unanswered messages.
///
/// **Deliberately differs from the original wording**, which said "the remaining work resumes automatically
/// after the restart". A restart only takes down the Bridge; agents and the pool are not torn down
/// (the successor inherits them). Saying "resume" for something never stopped is doubly false — and there's
/// no auto-resume mechanism yet either (see the ponytail note on `maintenance_restart`). State only the facts.
fn restart_notice() -> String {
    crate::t!(
        "🙏 agentgw is restarting for a few seconds. Running agents aren't stopped, so their work continues.",
        "🙏 agentgw を数秒だけ再起動します。動いている Claude は止まらず、作業は続きます。"
    )
}

/// [`restart_notice`] in the language of the thread it goes to (the Owner's usual one when it is not
/// in a thread).
async fn restart_notice_for(channel: &str, thread: Option<&str>) -> String {
    match thread {
        Some(ts) => crate::bridge::thread_lang::scoped(channel, ts, async { restart_notice() }).await,
        None => crate::i18n::with(crate::bridge::thread_lang::usual(), restart_notice),
    }
}

/// All the mutable state the main loop holds. Each select arm just calls a method here.
pub struct Bridge {
    /// The outside world: Slack, the agent, the clock and the state directory.
    deps: Deps,
    access: bridge::Access,
    threads: bridge::Threads,
    /// cwd → the session nominated for the pool (pools.json). **A nomination, not the process itself**, so it
    /// survives across Bridges. When starting a pool agent, this decides `--resume` or new.
    pools: bridge::Pools,
    dedup: inbound::RecentDeliveries,
    /// Ledger of live agents and the pool.
    workers: worker::Workers,
    /// Waiting for delivery (the queue of threads whose agent isn't warm yet). Not a ledger, so it lives in the Bridge.
    /// **root_ts** → the texts waiting for delivery. Not a thread key (it's the queue that fills while the agent
    /// isn't warm yet, and lookups always happen within the same channel).
    pending: HashMap<String, Vec<InboundMsg>>,
    /// Deliveries running off the loop, by window. One per window: two at once would interleave in the
    /// agent's input box.
    delivering: HashMap<String, DeliveryInFlight>,
    /// Windows a delivery just failed to, and whether the person has been told. **One notice per spell
    /// of trouble, and no retry until the wait is over** — the tick would otherwise type the same
    /// message in every half second and say so in the thread every time.
    delivery_trouble: HashMap<String, DeliveryTrouble>,
    /// Bodies typed in but not yet proven to have gone in: message ts → the thread, and when to look.
    ///
    /// **Delivery no longer reads the screen for "was this submitted?"** — a busy TUI is simply slow to
    /// swallow keys, and calling that a failure made the queue type the same body in again. Receipt is
    /// proven by the `user_prompt` hook or by the transcript, and this is what keeps a body that never
    /// got in from disappearing without a word.
    /// Keyed by message ts: the thread, when to judge, and the window it was typed into.
    awaiting_receipt: HashMap<String, (ThreadKey, u64, String)>,
    /// For the bodies in `awaiting_receipt`: when to look at the input box next, and how many
    /// times Enter was pressed again (see [`Bridge::nudge_unsent`]).
    receipt_nudges: HashMap<String, (u64, u32)>,
    /// The exact text built for a message that has not been confirmed yet, by message ts.
    ///
    /// **Only the first hand-over has it.** A message built with a loop guard ("this bot has posted N
    /// times in a row") must reach the agent with that guard; a re-send after a restart has to rebuild a
    /// plain one, which is what the queued path always did.
    pending_envelopes: HashMap<String, String>,
    deliv_tx: mpsc::Sender<DeliveryDone>,
    /// Where a finished screen reading reports back (see [`DialogScan`]).
    dialog_tx: mpsc::Sender<DialogScan>,
    /// Where a finished probe reports back (see [`ProbeDone`]).
    probe_tx: mpsc::Sender<ProbeDone>,
    /// Where a progress message's first post reports its ts (see [`StickyPosted`]).
    sticky_tx: mpsc::Sender<StickyPosted>,
    lifecycle: bridge::Lifecycle,
    ledger: bridge::Ledger,
    sticky: slack::StickyBoard,
    /// The sticky of an asked thread, copied into the thread that asked (see [`crate::bridge::mirror`]).
    /// Shared with the tasks that post it, which write the new post's ts back.
    mirror: Arc<std::sync::Mutex<crate::bridge::mirror::MirrorBook>>,
    /// The task lists of asked agents, read off their task-list tools (see [`plan`]).
    plans: crate::bridge::plan::PlanBook,
    /// Tool permissions waiting for a person's click. reqId → the waiting agent and the prompt to delete.
    perm_pending: HashMap<String, PermPending>,
    /// Confirmations of MCP servers waiting for a person. reqId → the waiting hook and what was asked.
    confirm_pending: HashMap<String, confirm::ConfirmPending>,
    /// The MCP tool calls running in each thread, for a confirmation to say which one it is about.
    mcp_calls: HashMap<ThreadKey, Vec<confirm::McpCall>>,
    /// Permission prompts in asked threads the gateway was told about (thread_ts → the prompt), so the
    /// answer the gateway hands back (the Lead's, or the Owner's on its notice) finds what to press.
    lead_confs: HashMap<String, crate::bridge::turn::LeadConf>,
    /// Sessions whose agent was at work but had no window at the last cleanup round. Missing again
    /// at the next round = it died (`notice_lost_agents`); one round of grace keeps a single failed
    /// window listing from reading as a crash.
    lost_suspects: std::collections::HashSet<String>,
    /// When the quiet threads' screens may be looked at again (epoch ms).
    dialog_watch_at_ms: u64,
    /// When the threads the Owner started are next looked at for a long stop (epoch ms), and the
    /// stops already told, by thread: the time of the thread's last activity when it was told.
    owner_wait_at_ms: u64,
    owner_wait_told: HashMap<ThreadKey, u64>,
    /// Dialogs on an agent's screen offered to the thread as buttons. reqId -> which window.
    /// One entry per window: a newer prompt for the same window replaces the older one, so a
    /// stale prompt cannot answer a modal that has since changed.
    dialog_pending: HashMap<String, DialogPending>,
    /// When a row of a screen dialog was last pressed, by thread (epoch ms). A screen read that
    /// began before the press, or just after it while the screen has not redrawn yet, still shows
    /// the dialog: it is not offered again (2026-12-11, the same confirmation caught twice).
    dialog_pressed: HashMap<String, u64>,
    /// Sessions whose start-up screens are still being watched (`start_spawn_screen_watch`).
    /// **That watch answers the workspace-trust screen itself**, so while it runs the dialog scan
    /// leaves a still-starting window alone: offering the same screen to the thread raced the
    /// watch and told the asking thread a person was needed for a screen answered a second
    /// later. The watch's task removes its own entry, so this is shared with it.
    spawn_watching: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// `thread_key\0message_id` → narration fragments whose final hasn't arrived yet.
    narration: HashMap<String, String>,
    /// The hooks settings handed to every agent, rendered once at start-up and **written out on
    /// every spawn** (see `write_agent_files`): the temp area it lives in gets swept.
    hooks_settings: serde_json::Value,
    /// See `Config::shells_problem`
    shells_problem: Option<String>,
    mcp_port: u16,
    mcp_token: String,
    /// Our own Slack user id. Text commands are checked after stripping our own mention.
    /// None on a start where auth.test failed (commands with a mention just pass through).
    bot_user_id: Option<String>,
    /// When this Bridge started listening. Commands posted before then are too late.
    started_at_ms: u64,
    /// Where spawned sign-in / sign-out tasks send back their state changes.
    cmd_tx: mpsc::Sender<CmdFx>,
    /// Where to ask the gateway the things only it knows (`route`, `pwd <machine>`). `None` = this
    /// Bridge works on its own, with no gateway anywhere.
    ask_gateway: Option<mpsc::UnboundedSender<crate::bridge::gateway::link::LinkFrame>>,
    /// Set on a machine: the gateway it is linked to.
    link: Option<LinkStatus>,
    /// Set on the gateway: who is connected right now.
    machines_now: Option<Arc<dyn Fn() -> Vec<String> + Send + Sync>>,
    /// The Owner's Slack To-dos for posts marked `owner_todo` ([`owner_todos`]). `None` = off.
    owner_todos: Option<crate::bridge::owner_todos::OwnerTodosRef>,
    /// Where the state of a thread's issue is read for `done` ([`done_check`]). `None` = not read (tests).
    issues: Option<crate::bridge::done_check::IssueTrackerRef>,
    /// message id → the line the agent gets above a `done` that is on its way to it.
    done_notes: HashMap<String, String>,
    /// message id → a `done` whose issue is being looked up, with its thread. Saved with the queue on a
    /// restart, so the next process looks again.
    done_looking: HashMap<String, (String, InboundMsg)>,
    /// Puts the ✅ on a thread's first post and takes it off again ([`done_mark`]).
    done_marks: done_mark::DoneMarks,
    /// The sign-in / sign-out in progress ([`command::SignIn`]).
    sign_in: command::SignIn,
    /// Whether a restart has begun. A flag so the few hundred ms until exit(0) don't run twice
    restarting: bool,
    /// Rung by the restart once its slow steps are done (notices, letting tool calls finish): the
    /// loop then takes the last posts and goes ([`Bridge::step_down_now`]). Until then it keeps
    /// taking posts, so they get their 👀 at once.
    step_down: Arc<tokio::sync::Notify>,
    /// Posts the process before already acknowledged (👀) and left for this one to hand over. Their
    /// 👀 is not added again: one Slack call each held every post behind the hand-over at start-up
    /// (16 posts, 4.35s, 2026-12-07).
    acked_before: std::collections::HashSet<String>,
    /// 👀 still on its way to Slack, by message ts. Adding it is not waited for in the loop (one Slack
    /// call per post held every later post behind it: about one post a second, 2026-12-07); the
    /// switch to 🤖 waits for it instead, so the 👀 never lands after the 🤖
    acking: HashMap<String, tokio::sync::watch::Receiver<bool>>,
    /// Reset time of the usage limit (epoch ms). While now is below it, new deliveries are blocked.
    /// 0 = gate open. The periodic polling is what actually fills it.
    limited_until_ms: u64,
    /// Account choices and sign-ins ([`accounts`]).
    accounts: accounts::AccountState,
    /// The usage-limit watch: when `/usage` was last read, whether the limit is expected,
    /// and how far warnings have gone.
    usage_polled_at_ms: u64,
    /// The usage-limit notice each thread was given when its turn hit the limit: the reset time it
    /// named. Claude Code retries a turn at the limit about once a minute, and each retry fails
    /// again; the thread is told once per reset time, not once per retry.
    limit_told: HashMap<ThreadKey, u64>,
    /// When to ask Slack for the Owner's zone next (epoch ms; 0 = at the first tick). Shared with
    /// the asking task, which moves it closer when Slack did not answer.
    owner_zone_due_ms: std::sync::Arc<std::sync::atomic::AtomicU64>,
    usage_at_risk: bool,
    /// The highest warning (80 / 90) already given, per `/usage` row name. 0 = none in this window
    usage_warned: HashMap<String, u32>,
    /// The silence watch (`armWatchdog` / `showStall`). `thread_key` → [`Stall`].
    stall: HashMap<ThreadKey, Stall>,
    /// Why each thread counts as busy, and what Slack was last told. **The only writer** of the
    /// thread's status: everything that used to own a sender of its own now adds and removes a
    /// reason here instead.
    presence: std::sync::Arc<std::sync::Mutex<crate::bridge::turn::PresenceBook>>,
    /// One queue for every status call. Slack takes about 200ms, which the main loop cannot wait
    /// for; one queue (not one per holder, as before) is what keeps a thread's calls in order.
    presence_tx: mpsc::UnboundedSender<(ThreadKey, crate::chat::Presence)>,
    /// Whether this has a port for machines to connect to. Only used to decide whether `help` shows the machine commands
    /// (running it is `relay::CommandCtx::route`. Listing it on a machine without one leaves
    /// nobody to route to).
    fleet: bool,
    /// This machine's name as the gateway knows it (`pwd <name>`); the hostname if unset.
    machine_name: String,
    /// What each thread's agent is doing, for `thread_activity`. Written only here; the link
    /// handler reads it to answer the gateway.
    activity: crate::bridge::activity::ActivityRef,
    /// How many agents were live when the cleanup last said it is over the cap with all of them at
    /// work (0 = not over). Said again only when the count changes.
    over_cap_logged: usize,
    /// Agents whose record was read for the output style they run with: the words compared, and
    /// whether they matched. Read again when the style changes.
    style_checked: HashMap<String, (String, bool)>,
    /// What `activity.json` and `plans.json` were last written with, so a tick writes only a change.
    books_saved: (String, String),
}

/// The outside world. Only `Bridge::run()` wires the real ones; tests fill it with fakes
/// and hand it to `Bridge::new`.
#[derive(Clone)]
pub struct Deps {
    pub slack: crate::chat::ChatRef,
    pub agent: crate::agent::AgentRef,
    pub clock: crate::clock::ClockRef,
    pub dir: crate::state_dir::StateDir,
}

/// Values fixed at start-up (the result of the wiring).
struct Config {
    /// The hooks settings handed to every agent, rendered once at start-up and **written out on
    /// every spawn** (see `write_agent_files`): the temp area it lives in gets swept.
    hooks_settings: serde_json::Value,
    /// Windows: the agents have no shell that starts here (`agent::shells`). Said in the online notice
    shells_problem: Option<String>,
    mcp_port: u16,
    mcp_token: String,
    bot_user_id: Option<String>,
    /// When this Bridge started listening. Commands posted before it are stale.
    started_at_ms: u64,
    fleet: bool,
    machine_name: String,
    cmd_tx: mpsc::Sender<CmdFx>,
    deliv_tx: mpsc::Sender<DeliveryDone>,
    /// Where a finished screen reading reports back (see [`DialogScan`]).
    dialog_tx: mpsc::Sender<DialogScan>,
    /// Where a finished probe reports back (see [`ProbeDone`]).
    probe_tx: mpsc::Sender<ProbeDone>,
    /// Where a progress message's first post reports its ts (see [`StickyPosted`]).
    sticky_tx: mpsc::Sender<StickyPosted>,
    ask_gateway: Option<mpsc::UnboundedSender<crate::bridge::gateway::link::LinkFrame>>,
    /// Set on a machine: the gateway it is linked to (`status` says so).
    link: Option<LinkStatus>,
    /// Set on the gateway: the machines connected right now, read when `status` is asked.
    machines_now: Option<Arc<dyn Fn() -> Vec<String> + Send + Sync>>,
    /// Shared with the link handler, which answers the gateway's `thread_activity` reads from it.
    activity: crate::bridge::activity::ActivityRef,
}

/// What a delivery task reports back. **The one way news of a finished delivery enters the loop.**
///
/// Delivery sleeps — up to 1.2 s of it, pressing Enter until the input box empties — so it happens off
/// the loop. Everything that used to follow the call (the shimmer, the queue, the error frame) now
/// happens here instead, in [`Bridge::on_delivery_done`].
pub struct DeliveryDone {
    /// tmux window the text was handed to.
    pub window: String,
    pub key: ThreadKey,
    /// The message that was handed over, so the queue can drop exactly it.
    pub msg_ts: String,
    pub result: Result<(), String>,
}

/// What the modal watch found on the agents' screens. **The one way a screen reading enters the loop.**
///
/// Reading a screen is a process spawn each (0.17-0.43s on a busy machine), so the reading happens
/// off the loop and only the decision — retire a stale prompt, offer a new modal — runs on it, in
/// [`Bridge::decide_dialogs`].
pub struct DialogScan {
    /// When the round was decided on, for the quiet-window check.
    pub now: u64,
    /// The agents looked at: their thread and session.
    pub candidates: Vec<(ThreadKey, String)>,
    /// session_id → what its screen held.
    pub screens: HashMap<String, Option<crate::agent::Dialog>>,
}

/// What a probe that ran off the loop came back with. **The one way a probe's answer enters the loop.**
///
/// Both probes start a `claude`, which takes seconds; on the loop that was seconds in which nothing
/// else moved. The deciding stays on the loop, in [`Bridge::on_usage_probe`] and
/// [`Bridge::on_sign_in_probe`].
pub enum ProbeDone {
    /// `/usage` output, or why it could not be read.
    Usage(Result<String, crate::agent::ProbeErr>),
    /// Whether this machine's agent is signed in. `None` = the question could not be answered.
    SignIn(Option<bool>),
    /// The gateway's account choices for every channel (`ReadAccounts`), or why they could not be read.
    Accounts(Result<serde_json::Value, String>),
    /// `/usage` of an account other than `default`.
    AccountUsage(String, Result<String, crate::agent::ProbeErr>),
    /// `claude auth status` of an account.
    AccountSignIn(String, Option<crate::agent::AuthStatus>),
}

/// Where a progress message's **first** post reports its ts. `None` = it did not land.
///
/// The post happens off the loop like every other Slack call, but its answer has to be kept, so it
/// comes back here and [`Bridge::on_sticky_posted`] writes it down.
pub struct StickyPosted {
    pub key: ThreadKey,
    pub ts: Option<String>,
}

/// A dialog offered to a thread as buttons, waiting for someone to press one.
///
/// **Nothing is blocked on it.** The message that ran into the dialog stays queued and the tick
/// keeps trying, so answering the dialog is all that is needed -- the retry carries it in.
pub(crate) struct DialogPending {
    pub channel: String,
    pub thread_ts: String,
    /// The window holding the modal; the answer is typed there.
    pub window: String,
    /// ts of the posted prompt, for rewriting it once it is answered.
    pub prompt_ts: String,
    /// What was asked. Kept so the answered post can show the question and the rows again
    /// instead of replacing them with a tick nobody can read a week later.
    pub dialog: crate::agent::Dialog,
    /// The question tool's questions, when the prompt is its form; empty for a screen dialog.
    pub questions: Vec<crate::agent::Question>,
    /// When the prompt went up (epoch ms): a screen dialog nobody answers is given up on.
    pub posted_ms: u64,
}

/// A window that would not take a delivery.
#[derive(Clone)]
pub(crate) struct DeliveryTrouble {
    /// Nothing is tried again before this.
    pub retry_after_ms: u64,
    /// The thread has been told once; saying it again on every retry is noise, not news.
    pub told: bool,
    /// When this spell of trouble began — the first refusal.
    pub since_ms: u64,
    /// The first notice offered a dialog's buttons: the asking thread already heard "a person is needed".
    pub dialog: bool,
    /// The thread that asked for this one (another channel's agent) has been told it is not through yet.
    pub asker_told: bool,
}

/// One delivery in flight, keyed by window. **Set in one place, cleared in one place.**
pub(crate) struct DeliveryInFlight {
    #[allow(dead_code)] // kept for the log line when a delivery has to be given up
    pub key: ThreadKey,
    pub msg_ts: String,
    /// For the watchdog: a report that never comes must not silence the thread for good.
    pub since_ms: u64,
    /// Set by the delivery task itself (`true` = typed in) **before** it reports to the loop. A restart
    /// stops reading reports, so this is how it tells a message already handed to the agent from one
    /// that never was: saved as undelivered, the first kind reached the agent twice (2026-12-07).
    pub outcome: Arc<std::sync::OnceLock<bool>>,
}

/// How this machine reaches its gateway, for `status`.
#[derive(Clone)]
pub struct LinkStatus {
    /// The gateway's own name. `None` until the first handshake says it.
    pub gateway: Option<String>,
    /// Where the link runs: the address we dial, or the one we wait on.
    pub address: String,
    /// Whether it is up right now. The link keeps it current.
    pub up: Arc<std::sync::atomic::AtomicBool>,
}

/// The Owner's To-dos, following the settings as they are at the time (`agentgw todos` changes them while
/// this runs). Starts the daily look at whether it still works.
fn owner_todos_from_settings(deps: &Deps) -> crate::bridge::owner_todos::OwnerTodosRef {
    use crate::bridge::owner_todos::{OwnerTodos, SETTING, Saved, setting};
    let now = setting(&deps.dir, SETTING).unwrap_or_else(|| "off".into());
    LogCtx::default().info("bridge", &format!("owner_todo: {SETTING}={now}"));
    let todos = Arc::new(OwnerTodos::following(deps.dir.clone(), Arc::new(Saved::new(&deps.dir)), deps.slack.clone()));
    let daily = todos.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        loop {
            daily.check().await;
            tokio::time::sleep(std::time::Duration::from_secs(24 * 3600)).await;
        }
    });
    todos
}

impl Bridge {
    /// Loads the state files from `deps.dir`; everything else starts empty.
    fn new(deps: Deps, config: Config) -> Bridge {
        // The ledger lives inside threads.json (the entry's `inflight`), so build it after reading
        let threads = bridge::Threads::load(&deps.dir);
        // What each thread's agent was doing and the asked agents' plans, as the last run left them:
        // a restart must not make an agent that already stopped read as never seen
        let plans = crate::bridge::plan::PlanBook::load(&deps.dir);
        let books_saved = {
            let mut book = config.activity.lock().unwrap();
            *book = crate::bridge::activity::ActivityBook::load(&deps.dir);
            (book.saved_form(deps.clock.now_ms()), plans.saved_form())
        };
        // One queue for every status call, started before `deps` moves into the struct.
        let presence_tx = {
            let (tx, mut rx) = mpsc::unbounded_channel::<(ThreadKey, crate::chat::Presence)>();
            let api = deps.slack.clone();
            tokio::spawn(async move {
                while let Some((key, presence)) = rx.recv().await {
                    let (channel, root) = key.split();
                    api.presence(&channel, root.as_deref().unwrap_or(&channel), presence)
                        .await;
                }
            });
            tx
        };
        Bridge {
            ledger: bridge::Ledger::load(&threads),
            threads,
            pools: bridge::Pools::load(&deps.dir),
            access: bridge::Access::load(&deps.dir),
            lead_confs: crate::bridge::turn::LeadConf::load(&deps.dir),
            deps,
            dedup: inbound::RecentDeliveries::new(),
            workers: worker::Workers::default(),
            pending: HashMap::new(),
            delivering: HashMap::new(),
            awaiting_receipt: HashMap::new(),
            receipt_nudges: HashMap::new(),
            pending_envelopes: HashMap::new(),
            delivery_trouble: HashMap::new(),
            deliv_tx: config.deliv_tx,
            dialog_tx: config.dialog_tx,
            probe_tx: config.probe_tx,
            sticky_tx: config.sticky_tx,
            lifecycle: bridge::Lifecycle::new(),
            sticky: slack::StickyBoard::default(),
            mirror: Default::default(),
            plans,
            perm_pending: HashMap::new(),
            confirm_pending: HashMap::new(),
            mcp_calls: HashMap::new(),
            lost_suspects: Default::default(),
            dialog_watch_at_ms: 0,
            owner_wait_at_ms: 0,
            owner_wait_told: HashMap::new(),
            dialog_pending: HashMap::new(),
            dialog_pressed: HashMap::new(),
            spawn_watching: Default::default(),
            narration: HashMap::new(),
            hooks_settings: config.hooks_settings,
            shells_problem: config.shells_problem,
            mcp_port: config.mcp_port,
            mcp_token: config.mcp_token,
            bot_user_id: config.bot_user_id,
            started_at_ms: config.started_at_ms,
            cmd_tx: config.cmd_tx,
            ask_gateway: config.ask_gateway,
            link: config.link,
            machines_now: config.machines_now,
            owner_todos: None,
            issues: None,
            done_notes: HashMap::new(),
            done_looking: HashMap::new(),
            done_marks: Default::default(),
            sign_in: command::SignIn::default(),
            restarting: false,
            step_down: Arc::new(tokio::sync::Notify::new()),
            acked_before: Default::default(),
            acking: HashMap::new(),
            limited_until_ms: 0,
            accounts: Default::default(),
            usage_polled_at_ms: 0,
            limit_told: HashMap::new(),
            owner_zone_due_ms: Default::default(),
            usage_at_risk: false,
            usage_warned: HashMap::new(),
            stall: HashMap::new(),
            presence: Default::default(),
            presence_tx,
            fleet: config.fleet,
            machine_name: config.machine_name,
            activity: config.activity,
            over_cap_logged: 0,
            style_checked: HashMap::new(),
            books_saved,
        }
    }

    #[cfg(test)]
    fn for_test(deps: Deps) -> (Bridge, mpsc::Receiver<CmdFx>) {
        Self::for_test_with_deliveries(deps).0
    }

    /// The same, plus the delivery reports. **The receiver has to be held**: dropped, every report a
    /// delivery task sends goes nowhere and the latch is never cleared.
    #[cfg(test)]
    fn for_test_with_deliveries(
        deps: Deps,
    ) -> ((Bridge, mpsc::Receiver<CmdFx>), mpsc::Receiver<DeliveryDone>) {
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (deliv_tx, deliv_rx) = mpsc::channel(64);
        let config = Config {
            hooks_settings: serde_json::Value::Null,
            shells_problem: None,
            mcp_port: 0,
            mcp_token: String::new(),
            bot_user_id: Some("U_BOT".into()),
            started_at_ms: deps.clock.now_ms(),
            fleet: false,
            machine_name: "test-machine".into(),
            cmd_tx,
            deliv_tx,
            // Tests drive a whole round through `dialog_tick` / `usage_tick`, so nothing ever
            // comes back this way
            dialog_tx: mpsc::channel(1).0,
            probe_tx: mpsc::channel(1).0,
            sticky_tx: mpsc::channel(8).0,
            ask_gateway: None,
            link: None,
            machines_now: None,
            activity: Default::default(),
        };
        ((Bridge::new(deps, config), cmd_rx), deliv_rx)
    }

    /// Posts one start / stop notice to home. **Failures are only logged**;
    /// they stop neither start-up nor restart. No DM fallback yet (but no silence either).
    /// Start-up work that has to be done before the first post is handled. Returns the time each step
    /// took, and the permission prompts the previous process left (folded later, see
    /// [`Self::start_up_after_posts`]).
    ///
    /// **Posts wait for all of this** — they sit in the channel until the loop starts. Each step is here
    /// because a post handled before it would go wrong: a new thread would start an agent next to a
    /// pool agent not yet picked up, a request owed from before would be answered out of order, or a
    /// record about to be forgotten would be used. Anything that only talks to Slack about the past
    /// goes to `start_up_after_posts`.
    async fn start_up_before_posts(&mut self) -> (StepTimes, Vec<(String, String, String, bool)>) {
        let ctx = LogCtx::default();
        let mut t = StepTimes::start();
        // Sweep login sessions the previous Bridge left before going down
        self.deps.agent.login_kill_all();
        t.lap("login_kill");
        // The Owner stays in access.json across restarts. restart goes down without tearing down the pool,
        // so first pick up survivors (restore_pools) and start only the missing slots. Slots with a nominated
        // session come up with `--resume`, not a new ID
        if !self.access.owner.is_empty() {
            self.restore_pools(&ctx).await;
            t.lap("restore_pools");
            self.start_missing_pool_workers(&ctx);
            t.lap("start_missing_pool_workers");
        }
        // Temp files a crashed predecessor left next to the state files
        crate::state_dir::sweep_write_leftovers(self.deps.dir.path());
        t.lap("sweep_write_leftovers");
        for name in crate::accounts::mark_never_signed_in(self.deps.dir.path(), &self.access.owner) {
            ctx.info("bridge", &format!("accounts: {name} was never signed in here (a login that failed left its folder)"));
        }
        // Threads whose agent's history is gone: nothing left to resume, so nothing to remember
        self.forget_unresumable_threads(&ctx);
        t.lap("forget_unresumable_threads");
        let stale_prompts = self.stale_perm_prompts();
        self.adopt_dialog_prompts(&ctx);
        t.lap("adopt_dialog_prompts");
        // Pick up threads the previous process was waiting to answer. Those whose agent's window was
        // lost (a machine reboot) are woken once with what they were given, or told the work was cut off
        self.restore_pending(&ctx);
        t.lap("restore_pending");
        #[cfg(not(test))]
        {
            let (dir, agent, book) = (self.deps.dir.clone(), self.deps.agent.clone(), self.activity.clone());
            tokio::task::spawn_blocking(move || {
                marks::backfill(&dir, &agent, &book);
                marks::backfill_talk(&dir, &agent, &book);
            });
        }
        // Re-deliver requests that never got handed over (start an agent to hand them to if there is none)
        self.resume_pending_from_disk().await;
        t.lap("resume_pending_from_disk");
        // Conversations still running on another folder than their account's now (a switch or a
        // first sign-in the previous process didn't finish) start again there once quiet
        self.queue_moved_conversations(None, None);
        self.retire_moved_pools().await;
        t.lap("retire_moved_pools");
        (t, stale_prompts)
    }

    /// The rest of start-up, started by the loop once it is taking posts: only Slack is told about the
    /// past here. The records change at once; the posts to Slack run **off the loop**, so a post that
    /// comes in meanwhile is not held up by them. The returned task logs the time when done.
    fn start_up_after_posts(&mut self, stale_prompts: Vec<(String, String, String, bool)>) -> tokio::task::JoinHandle<()> {
        // Fold the permission prompts the previous process left waiting — their buttons answer nobody
        let fold = self.fold_perm_prompts(stale_prompts);
        // Tell home once about the start — unless the predecessor went down for an `update` whose
        // progress message already tells it (a warning about the shells is still worth a post)
        let quiet = take_quiet_start(&self.deps.dir, self.deps.clock.now_ms()) && self.shells_problem.is_none();
        let notice = (!quiet).then(|| self.online_text());
        let target = bridge::NoticeTarget::of(self.access.home_channel.as_deref(), &self.access.owner);
        let slack = self.deps.slack.clone();
        tokio::spawn(async move {
            let ctx = LogCtx::default();
            let mut t = StepTimes::start();
            fold.await;
            t.lap("fold_perm_prompts");
            match notice {
                None => ctx.info("bridge", "started after an update — no online notice (update notices are quiet)"),
                Some(text) => post_notice_to(slack.as_ref(), &target, &text, &ctx).await,
            }
            t.lap("announce_online");
            ctx.info("bridge", &format!("start-up: the rest done after {t}"));
        })
    }

    /// The "online" notice: this machine, its build and its pools, and a shell problem if any.
    fn online_text(&self) -> String {
        let pools: Vec<String> = self.access.pool_targets(&Host::home(), &self.machine_name);
        // The machine's own name — the one `route`, `status` and `pwd <machine>` all use
        let text = online_notice(&self.machine_name, crate::build_label::LABEL, &pools, 0);
        match &self.shells_problem {
            Some(problem) => format!("{text}\n⚠️ {problem}"),
            None => text,
        }
    }

    async fn post_notice(&self, text: &str, ctx: &LogCtx) {
        let target = bridge::NoticeTarget::of(self.access.home_channel.as_deref(), &self.access.owner);
        post_notice_to(self.deps.slack.as_ref(), &target, text, ctx).await;
    }

    /// `restart` (simplified). The job is to **take down** this
    /// Bridge — the supervisor starts it again, and the successor closes the checklist.
    ///
    /// `req` = the requester's thread `(channel, root_ts)`. Some for Slack's `restart`, None for an operator's
    /// SIGUSR1 (there's nobody to answer, so no checklist, no thinking status, no marker
    /// — the same branch as `req ? … : undefined`).
    ///
    /// ponytail: no plugin updating (Rust is a single binary — replacing it is the install script's job).
    /// Unanswered messages are "announced and left behind" — there's no auto-resume yet, so the Owner re-sends to continue
    async fn maintenance_restart(&mut self, source: &str, req: Option<(&str, &str)>, ctx: &LogCtx) {
        // A select arm runs to completion, so a second one can't get in with the current code, but keep this as an ordering promise
        if self.restarting {
            ctx.info(
                "bridge",
                &format!("maintenance restart ignored — already in flight ({source})"),
            );
            return;
        }
        // Check programs running here stop with this process (the next one checks again)
        crate::bridge::check_run::stop_all();
        self.restarting = true;
        machine::LEAVING.store(true, std::sync::atomic::Ordering::SeqCst);
        ctx.info(
            "bridge",
            &format!("maintenance restart triggered ({source})"),
        );
        // The file was just replaced: macOS may refuse to start the new one
        if is_update_restart(source) {
            crate::service::Service::guard_restart(Some(std::process::id()));
        }
        // (d) An `update` the gateway is carrying through already says so in its one progress message:
        // going quietly here (and leaving a note so the successor's start is quiet too) keeps a
        // rollout from posting a stop and a start for every machine
        let offline = if quiet_updates() && is_update_restart(source) {
            match write_quiet_start(&self.deps.dir, self.deps.clock.now_ms()) {
                Ok(()) => ctx.info("bridge", &format!("restart for {source}: no offline notice (update notices are quiet)")),
                Err(e) => ctx.error("bridge", &format!("could not leave the quiet-start note (the next start will post online): {e}")),
            }
            None
        } else {
            Some(offline_notice(&self.machine_name, crate::build_label::LABEL, "restart"))
        };
        // **The slow steps run off the loop**, and the loop keeps taking posts meanwhile: each gets
        // its 👀 and is kept for the successor. They used to run here, with the loop stopped — two
        // seconds on 2026-12-07 (one notice per thread owed a reply, one after another), up to 20 more
        // waiting on tool calls — and every post sent in that time waited for the successor
        let slack = self.deps.slack.clone();
        let dir = self.deps.dir.clone();
        let owed = self.ledger.pending_keys();
        let home = bridge::NoticeTarget::of(self.access.home_channel.as_deref(), &self.access.owner);
        let req = req.map(|(c, t)| (c.to_string(), t.to_string()));
        let bell = self.step_down.clone();
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let req = req.as_ref().map(|(c, t)| (c.as_str(), t.as_str()));
            if let Some((channel, root_ts)) = req {
                slack::Api::brief_call(
                    "restart: thinking status set failed",
                    slack.set_presence(channel, root_ts, crate::chat::Presence::Working),
                    &ctx,
                )
                .await;
            }
            // (a) Post one progress checklist and note its ts (it's edited from then on). **A failed post
            // doesn't stop the restart** — the list is decoration
            let progress_ts = match req {
                Some((channel, root_ts)) => {
                    let first = RestartPhase::Received.render(None);
                    slack::Api::brief_call(
                        &format!("slack-events: restart progress post failed for {channel}:{root_ts}"),
                        slack.post_message_no_unfurl(channel, &first, Some(root_ts)),
                        &ctx,
                    )
                    .await
                }
                None => None,
            };
            // (b) Tell threads still owed a reply — all at once, not one after another
            let notices = owed.into_iter().map(|key| {
                let (slack, ctx) = (slack.clone(), ctx.clone());
                async move {
                    let (channel, thread) = key.split();
                    // In the thread's language (it was always English, in Japanese threads too)
                    let notice = restart_notice_for(&channel, thread.as_deref()).await;
                    slack::Api::brief_call(
                        &format!("restart notice failed key={key}"),
                        slack.post_message_no_unfurl(&channel, &notice, thread.as_deref()),
                        &ctx,
                    )
                    .await;
                }
            });
            futures_util::future::join_all(notices).await;
            // (c) The handoff to the successor. Without it the checklist freezes at "◌ …".
            //     Not written when there's no requester — leaving a marker with nowhere to send ✅
            // makes a later, unrelated start pick it up and post a bogus "done" (invariant)
            if let Some((channel, root_ts)) = req {
                let marker = serde_json::json!({
                    "channel": channel,
                    "thread_ts": root_ts,
                    "progress_ts": progress_ts,
                });
                match dir.write_json_atomic("restart-marker.json", &marker) {
                    Ok(()) => ctx.info("bridge", &format!(
                            "wrote restart marker (requester carrier for the ✅ reply) \
                             (requester {channel}:{root_ts})"
                        )),
                    Err(e) => ctx.error("bridge", &format!(
                            "could not write restart marker (the ✅ back-online reply may be skipped): {e}"
                        )),
                }
            }
            // (d) Tell home once that we're going down (the successor posts the online notice)
            if let Some(offline) = offline {
                post_notice_to(slack.as_ref(), &home, &offline, &ctx).await;
            }
            // (e) Mark up to "stop the Bridge" as done before going down. The list freezes for the few seconds until the successor connects
            if let (Some((channel, _)), Some(ts)) = (req, &progress_ts) {
                let switching = RestartPhase::Switching.render(None);
                slack::Api::brief_call(
                    &format!("restart: progress checklist update failed for {channel}:{ts}"),
                    slack.update_message(channel, ts, &switching),
                    &ctx,
                )
                .await;
            }
            // (f) The pool is **not torn down**. Tearing it down makes the successor start fresh sessions,
            //     piling a throwaway pool session into claude's history on every restart.
            //     The successor relies on the pools.json nominations to pick up survivors with `restore_pools`
            //     (only dead slots are started with the same session_id via `--resume`)
            // (g) Nothing to clear here. This used to take the status down for **the thread that asked
            //     for the restart**, which left every other thread showing "Claude is working…" — and
            //     when the restart came from the shell there was no such thread at all. The successor
            //     puts the reason back (`restore_pending`) and takes it down when the answer lands.
            // (h) Let the agents' tool calls under way finish: one cut off here may have done its work or
            //     not, and the agent cannot tell (an ask was lost this way, 2026-12-07). New calls are told
            //     plainly that nothing was done. The loop keeps running, so a call waiting on it finishes
            // (Not in tests: the gate is one for the whole process, and closing it would refuse the
            // tool calls of every other test running alongside)
            #[cfg(not(test))]
            let left = crate::mcp::drain(std::time::Duration::from_secs(20)).await;
            #[cfg(test)]
            let left = 0;
            if left > 0 {
                ctx.info("bridge", &format!("maintenance restart: {left} tool call(s) still running after 20s — going anyway"));
            }
            // The answer of the last call is written to its connection after the call returns
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            bell.notify_one();
        });
    }

    /// The last step of a restart, on the loop: stop taking posts, save, go.
    ///
    /// The note of when this process stopped taking posts is written **here**, not when the restart
    /// began: the successor reads back from Slack what was posted after it. A post sent a moment
    /// before is still on its way, so the last [`LAST_POSTS_WAIT`] is spent taking only those; one sent
    /// after the note is left for the successor to read back, and taking it here too would hand it over twice.
    async fn step_down_now(&mut self, msg_rx: &mut mpsc::Receiver<InboundMsg>) {
        let ctx = LogCtx::default();
        let cut_ms = self.deps.clock.now_ms();
        if let Err(e) = write_stepped_down(&self.deps.dir, cut_ms) {
            ctx.error("bridge", &format!("could not note when this process stopped taking posts (posts sent during the restart come a minute late): {e}"));
        }
        ctx.info(
            "bridge",
            "maintenance restart: stepping down now (the supervisor brings the successor up)",
        );
        self.take_last_posts(msg_rx, cut_ms, LAST_POSTS_WAIT).await;
        // A message being typed in now is waited for, so it is not saved to be typed in again
        let running = self.await_deliveries(std::time::Duration::from_secs(5)).await;
        if running > 0 {
            ctx.info("bridge", &format!("maintenance restart: {running} delivery(ies) still running after 5s — saving them as undelivered"));
        }
        // Threads on their way to being ended are ended now: the successor knows nothing of them. The
        // goodbye and the ✅ are sent off the loop, so they get a moment to go out
        if self.finish_drains().await {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        // The 👀 still on their way are waited for: the successor takes a post with our reaction as taken
        self.await_acks(std::time::Duration::from_secs(3)).await;
        // Save changes since the last tick before going down — agents survive, so if the successor
        // can't pick up the unanswered messages, those threads fall outside the watch
        self.save_ledger();
        self.save_books();
        self.flush_pending_to_disk(&ctx);
        std::process::exit(0);
    }

    /// For `wait`, take the posts still arriving that were sent before `cut_ms`; leave the rest (the
    /// successor reads them back from Slack). Returns how many were left.
    async fn take_last_posts(&mut self, msg_rx: &mut mpsc::Receiver<InboundMsg>, cut_ms: u64, wait: Duration) -> usize {
        let until = tokio::time::Instant::now() + wait;
        let mut left = 0;
        while let Ok(Some(msg)) = tokio::time::timeout_at(until, msg_rx.recv()).await {
            if posted_before(&msg.ts, cut_ms) {
                thread_lang::scoped_inbound(&msg, self.on_inbound(&msg)).await;
            } else {
                left += 1;
            }
        }
        if left > 0 {
            LogCtx::default().info("bridge", &format!("maintenance restart: left {left} post(s) sent after it stopped taking posts for the next process to read back"));
        }
        left
    }

    /// Adopts the mutated access and saves it. From then on gate / resolve_repo_path read this
    /// (adopted even if saving fails — disagreeing with the current answer would be more confusing).
    fn adopt_access(&mut self, access: bridge::Access, ctx: &LogCtx) {
        if let Err(e) = access.save(&self.deps.dir) {
            ctx.error("bridge", &format!("access.json save failed: {e}"));
        }
        self.use_access(access, ctx);
    }

    /// Use this access from now on, **without writing it**.
    fn use_access(&mut self, access: bridge::Access, ctx: &LogCtx) {
        self.access = access;
        // When settings change, adjust the pool **right away**. Waiting for the next death or restart
        // leaves `warm off` sitting there without releasing anything
        self.start_missing_pool_workers(ctx);
    }

    /// One direct reply from the Bridge. The caller doesn't wait — Slack's answer happens outside the ledger.
    fn post(&self, channel: &str, thread_ts: &str, text: String, key: &ThreadKey) {
        let (api, channel, thread_ts, key) = (
            self.deps.slack.clone(),
            channel.to_string(),
            thread_ts.to_string(),
            key.clone(),
        );
        tokio::spawn(async move {
            api.post_now(&channel, &thread_ts, text, &key).await;
        });
    }

    /// SIGTERM / SIGINT — **really stop**. No successor comes.
    /// Unlike restart (SIGUSR1 / Slack's `restart`), no agent is left running:
    /// a claude + tmux window with no Bridge becomes an orphan nobody cleans up.
    ///
    /// Note that slack-morphism grabs TERM_SIGNALS itself once Socket Mode is up
    /// (tokio_clients_manager.rs:151-161 — it just logs at debug and doesn't end the process).
    /// signal-hook's registry allows several receivers per signal, so it coexists with this arm.
    async fn shutdown(&mut self, reason: &str) -> ! {
        machine::LEAVING.store(true, std::sync::atomic::Ordering::SeqCst);
        crate::bridge::check_run::stop_all();
        let ctx = LogCtx::default();
        ctx.info(
            "bridge",
            &format!("shutting down ({reason}) pid={}", std::process::id()),
        );
        eprintln!("slack bridge: shutting down ({reason})");
        // **Save first, before anything that can block.** Agents go down with us, so requests left in the
        // queue can only be rescued here — and this is the only step whose loss is silent and permanent.
        // It used to run after a `hostname` fork and a Slack round trip, both inside the 5-second budget
        self.flush_pending_to_disk(&ctx);
        self.save_ledger();
        self.save_books();
        // Always go down (5 seconds), even if something below gets stuck.
        // Teardown waits out tmux's SIGTERM grace, so this is the only upper bound
        tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            std::process::exit(0);
        });
        // Post offline **before tearing down**. Teardown takes seconds, so leaving it for later
        // gets the notice eaten by the hard exit above
        let offline = offline_notice(&self.machine_name, crate::build_label::LABEL, reason);
        self.post_notice(&offline, &ctx).await;
        self.teardown_all_workers("shutdown", "", &ctx).await;
        ctx.info("bridge", &format!("shutdown complete ({reason})"));
        std::process::exit(0);
    }

    /// SIGHUP. access.json / threads.json are **authoritative in memory**, so
    /// this is the only way to take in hand edits.
    /// How much of a conversation goes in one frame. 256KB: twenty-odd frames for the largest
    /// transcript measured on a real machine (5MB), and small enough that a dropped link costs
    /// one of them rather than the lot.
    const CHUNK: usize = 256 * 1024;

    /// Send the conversation after a thread that has moved to `to`.
    ///
    /// **The agent is already down** when this runs, so nothing is writing to the file. Reading it
    /// while a turn was still going would carry half a sentence.
    ///
    /// The copy here is left alone. It is no longer anyone's conversation — the row is gone, so
    /// nothing will resume it — but deleting it would make a failed move unrecoverable, and it costs
    /// only disk.
    async fn send_thread_after(&self, channel: &str, thread_ts: &str, to: &str, path: &str) {
        let ctx = LogCtx::default();
        let Some(up) = self.ask_gateway.clone() else {
            return;
        };
        let Some(entry) = self.threads.get(thread_ts).cloned() else {
            return;
        };
        let Some(sid) = entry.agent_id.clone() else {
            return; // never had an agent, so there is no conversation to send
        };
        // **The row, not the transcript.** The transcript's last `cwd` is where the conversation was
        // *written*, and a conversation that has already been moved once was written on the machine
        // before this one — so on a second move it names that machine's folder and the agent is told
        // it came from where it is standing (measured 2026-09-23, moving back from the gateway).
        let here = entry
            .repo_path
            .clone()
            .or_else(|| self.deps.agent.session_cwd(None, &sid))
            .unwrap_or_default();
        let text = self
            .deps
            .agent
            .read_session(&sid)
            .unwrap_or_else(|| String::new());
        let row = serde_json::to_value(&entry).ok();
        // An empty conversation still sends one frame: the row has to travel even when the agent
        // never wrote anything
        let slices: Vec<&str> = if text.is_empty() {
            vec![""]
        } else {
            split_on_lines(&text, Self::CHUNK)
        };
        let total = slices.len();
        for (i, data) in slices.into_iter().enumerate() {
            let _ = up.send(crate::bridge::gateway::link::LinkFrame::ThreadChunk {
                to: to.to_string(),
                channel: channel.to_string(),
                thread_ts: thread_ts.to_string(),
                session_id: sid.clone(),
                path: path.to_string(),
                from_machine: self.machine_name.clone(),
                from_path: here.clone(),
                entry: (i == 0).then(|| row.clone()).flatten(),
                seq: i as u32,
                last: i + 1 == total,
                data: data.to_string(),
            });
        }
        ctx.info(
            "bridge",
            &format!(
                "thread {thread_ts} sent to {to}: session={sid} {}B in {total} frame(s)",
                text.len()
            ),
        );
    }

    /// Take one slice of a conversation being moved here, and put it in place on the last.
    ///
    /// **Nothing is visible until the last slice lands.** The pieces go to a file beside the one
    /// they are becoming, so a move cut off half-way leaves a leftover rather than a conversation
    /// that stops mid-sentence and would be resumed as if it were whole.
    async fn take_thread_chunk(&mut self, part: ArrivingThread) {
        let ctx = LogCtx::default();
        let Some(dir) = crate::agent::claude::Transcript::project_dir(&part.path) else {
            ctx.error("bridge", "no home directory — cannot take a moved conversation");
            return;
        };
        let (whole, partial) = (
            dir.join(format!("{}.jsonl", part.session_id)),
            dir.join(format!("{}.jsonl.arriving", part.session_id)),
        );
        // **A conversation already here under that name is not ours to overwrite.** Session ids are
        // single-use, so one that exists means something has gone wrong upstream, not a retry
        if part.seq == 0 && whole.exists() {
            ctx.error(
                "bridge",
                &format!("a conversation named {} is already here — the move is refused", part.session_id),
            );
            return;
        }
        if let Err(e) = std::fs::create_dir_all(&dir) {
            ctx.error("bridge", &format!("could not make {}: {e}", dir.display()));
            return;
        }
        let opened = std::fs::OpenOptions::new()
            .create(true)
            .append(part.seq > 0)
            .truncate(part.seq == 0)
            .write(true)
            .open(&partial);
        match opened.and_then(|mut f| std::io::Write::write_all(&mut f, part.data.as_bytes())) {
            Ok(()) => {}
            Err(e) => {
                ctx.error("bridge", &format!("could not write {}: {e}", partial.display()));
                return;
            }
        }
        if !part.last {
            return;
        }
        if let Err(e) = std::fs::rename(&partial, &whole) {
            ctx.error("bridge", &format!("could not put {} in place: {e}", whole.display()));
            return;
        }
        // The row last: until it exists this machine does not answer the thread, and by the time it
        // does the conversation is whole
        let mut entry: crate::bridge::state::ThreadEntry = part
            .entry
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        entry.agent_id = Some(part.session_id.clone());
        entry.channel_id = Some(part.channel.clone());
        entry.repo_path = Some(part.path.clone());
        // **The owner is here now, whatever the row that arrived says.** The sender's row names the
        // machine it was on, and on the gateway it lands on top of the owner just written for this
        // move — after a restart the forwarding table read that older name and sent the thread back
        // to the machine that had already let go of it, where every message was dropped as addressed
        // to nobody (a real thread went silent this way, 2026-09-26)
        entry.bridge = Some(self.machine_name.clone());
        entry.moved_from = Some(crate::bridge::state::MovedFrom {
            machine: part.from_machine.clone(),
            path: part.from_path.clone(),
        });
        self.threads.upsert(&part.thread_ts, entry);
        if let Err(e) = self.threads.save() {
            ctx.error("bridge", &format!("threads.json save failed: {e}"));
        }
        ctx.info(
            "bridge",
            &format!(
                "thread {} arrived from {} ({} → {}): session={}",
                part.thread_ts, part.from_machine, part.from_path, part.path, part.session_id
            ),
        );
    }

    /// Let go of a thread the gateway has given to another machine.
    ///
    /// **The agent goes, and the row keeps only where the thread went.** Nothing will arrive for it
    /// here again, and a row still holding the agent would make this machine answer a conversation
    /// that is being answered somewhere else. The conversation is not lost — it carries on there.
    ///
    /// **The destination stays because on a gateway the row is also the forwarding table.** The
    /// gateway writes the new machine into this same row, and a restart reads it back from here;
    /// dropping the row sent the thread home to the gateway after the next restart, where every
    /// follow-up was dropped as unaddressed and `exit` never reached the machine running it.
    async fn give_up_thread(&mut self, channel: &str, thread_ts: &str, to: &str, path: &str) {
        let key = ThreadKey::new(channel, thread_ts);
        let ctx = LogCtx {
            thread_key: Some(key.clone()),
            ..Default::default()
        };
        let sid = self.threads.get(thread_ts).and_then(|e| e.agent_id.clone());
        ctx.info(
            "bridge",
            &format!(
                "thread {thread_ts} handed to {to} — ending session={}",
                sid.as_deref().unwrap_or("none")
            ),
        );
        // A request from another channel's agent is not dropped by the move: it becomes owed, and
        // goes with the row, so the agent where the thread lands still answers it
        let asked = self.ledger.from_agent_ids(&key);
        if !asked.is_empty()
            && let Some(e) = self.threads.entries.get_mut(thread_ts)
        {
            e.ask_owed.extend(asked);
        }
        // **Down first, then read.** A turn still running would be writing to the very file about to
        // be sent, and half a sentence would arrive
        self.terminate(&key, sid.as_deref(), None).await;
        if !to.is_empty() {
            self.send_thread_after(channel, thread_ts, to, path).await;
        }
        match to.is_empty() {
            true => {
                self.threads.entries.remove(thread_ts);
            }
            false => {
                // Where it was asked from stays too: the gateway checks follow-ups and sends replies
                // back from this record, and it must outlive a restart
                let kept = self.threads.get(thread_ts).cloned().unwrap_or_default();
                let left = crate::bridge::state::ThreadEntry {
                    bridge: Some(to.to_string()),
                    asked_from: kept.asked_from,
                    ask_owed: kept.ask_owed,
                    ..Default::default()
                };
                self.threads.entries.insert(thread_ts.to_string(), left);
            }
        }
        if let Err(e) = self.threads.save() {
            ctx.error("bridge", &format!("threads.json save failed: {e}"));
        }
        self.awaiting_receipt.retain(|_, (k, ..)| k != &key);
    }

    /// The channel is gone from Slack: end every thread it had here, agent and row. Nothing is sent
    /// anywhere — there is no channel left to carry the conversation on.
    async fn forget_channel(&mut self, channel: &str) {
        let threads: Vec<String> = self
            .threads
            .entries
            .iter()
            .filter(|(_, e)| e.channel_id.as_deref() == Some(channel))
            .map(|(ts, _)| ts.clone())
            .collect();
        for ts in &threads {
            self.give_up_thread(channel, ts, "", "").await;
        }
        LogCtx::default().info(
            "bridge",
            &format!("channel {channel} gone: {} thread(s) dropped", threads.len()),
        );
    }

    /// Write down which machine a thread belongs to, for the gateway to read back after a restart.
    ///
    /// Nothing else about the row is touched, and a row that says something else already is left
    /// alone — the gateway only asks about threads it has not written down yet, and an answer that
    /// arrived late must not undo a move made since.
    fn note_thread_routes(&mut self, note: crate::bridge::gateway::RouteNote) {
        use crate::bridge::gateway::RouteNote;
        match note {
            RouteNote::Thread { thread_ts, machine } => self.remember_thread_route(&thread_ts, &machine),
            RouteNote::Renamed { from, to } => self.rename_thread_routes(&from, &to),
            RouteNote::Asked { channel, thread_ts, asked_from } => {
                self.threads.set_asked(&thread_ts, &channel, asked_from);
                if let Err(e) = self.threads.save() {
                    LogCtx::default().error("bridge", &format!("threads.json save failed: {e}"));
                }
            }
        }
    }

    /// A machine was renamed: every thread it had goes to the new name. **The rest of each row stays**.
    fn rename_thread_routes(&mut self, from: &str, to: &str) {
        let n = self.threads.rename_bridge(from, to);
        LogCtx::default().info("bridge", &format!("rename: {n} thread(s) moved from {from} to {to}"));
        if n > 0
            && let Err(e) = self.threads.save()
        {
            LogCtx::default().error("bridge", &format!("threads.json save failed: {e}"));
        }
    }

    fn remember_thread_route(&mut self, thread_ts: &str, machine: &str) {
        if self.threads.get(thread_ts).and_then(|e| e.bridge.as_deref()) == Some(machine) {
            return;
        }
        self.threads.set_bridge(thread_ts, machine);
        if let Err(e) = self.threads.save() {
            LogCtx::default().error("bridge", &format!("threads.json save failed: {e}"));
        }
    }

    /// **Reads only.** It used to save what it had just read, and on a gateway that is a second
    /// writer racing the fleet: it read, the fleet wrote, and the save put the older copy back —
    /// a machine's reported version, or a rollout's progress, undone a moment after it was written
    /// (seen on a real gateway: `update` told a machine twice, and finished twice).
    fn reload_from_disk(&mut self) {
        let ctx = LogCtx::default();
        let access = bridge::Access::load(&self.deps.dir);
        self.use_access(access, &ctx);
        self.threads = bridge::Threads::load(&self.deps.dir);
        // Every change to the marks is saved as it is made, so the file is never behind
        self.note_activity(|b, _| b.marks = marks::Marks::load(&self.deps.dir));
        ctx.info(
            "bridge",
            "access.json + threads.json + thread-marks.json reloaded from disk (SIGHUP)",
        );
    }

    /// access.json alone, as the fleet side or the gateway wrote it.
    fn reload_access_from_disk(&mut self) {
        let ctx = LogCtx::default();
        let access = bridge::Access::load(&self.deps.dir);
        self.use_access(access, &ctx);
        ctx.info("bridge", "access.json reloaded from disk");
    }

    /// Wires things up and runs the select loop. The signal contract is
    /// SIGTERM/SIGINT=graceful shutdown / SIGUSR1=maintenance restart / SIGHUP=reload.
    pub async fn run() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dir = crate::state_dir::StateDir::resolve();
        // Windows: a supervisor from an older build cannot see a stuck `serve`. Run the new
        // supervisor's loop here in its place, before anything starts (see `under_old_supervisor`)
        if crate::service::windows::under_old_supervisor(&dir) {
            std::process::exit(crate::service::windows::supervise_in_place(&dir));
        }
        // **First**: a new build that keeps failing to start goes back to the old one (see
        // `setup::update::TRIAL_FILE`). Counted before anything else can fail
        match crate::setup::update::start_trial(&dir, crate::build_label::LABEL) {
            crate::setup::update::TrialStart::WentBack(t) => {
                LogCtx::default().error(
                    "bridge",
                    &format!(
                        "update: {} failed to start {} times — went back to {}; exiting so it starts",
                        t.build,
                        crate::setup::update::TRIAL_STARTS,
                        t.from
                    ),
                );
                std::process::exit(1);
            }
            crate::setup::update::TrialStart::OnTrial => {
                let d = dir.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(crate::setup::update::TRIAL_SETTLED).await;
                    crate::setup::update::settle_trial(&d, crate::build_label::LABEL);
                    LogCtx::default().info("bridge", &format!("update: {} stayed up — kept", crate::build_label::LABEL));
                });
            }
            crate::setup::update::TrialStart::None => {}
        }
        // **Before anything reads it.** An older `.env` is folded into the shape below first
        crate::setup::migrate_env(&dir);
        // **Secrets stay in here, out of the process environment** (see `SECRET_ENV_KEYS`): the
        // agents' shells inherit it through tmux. One that came in from outside is taken and removed
        let mut secrets: HashMap<String, String> = HashMap::new();
        for (k, v) in std::env::vars() {
            if crate::state_dir::is_secret_env(&k) {
                // Safe: single-threaded section at start-up, before any spawn
                unsafe { std::env::remove_var(&k) };
                secrets.insert(k, v);
            }
        }
        for (k, v) in dir.load_env()? {
            if crate::state_dir::is_secret_env(&k) {
                secrets.insert(k, v);
            } else {
                // Safe: single-threaded section at start-up, before any spawn
                unsafe { std::env::set_var(k, v) };
            }
        }
        // And out of the tmux server an older build started with them in its environment
        let mut forget: Vec<&str> = crate::state_dir::SECRET_ENV_KEYS.to_vec();
        forget.extend(secrets.keys().map(String::as_str));
        forget.sort_unstable();
        forget.dedup();
        crate::agent::tmux::Tmux::real().forget_env(&forget);
        // The Owner's zone as Slack last said it, until it is asked again (with the usage watch)
        crate::bridge::turn::load_owner_zone(&dir);
        // Upstream (direct or via the gateway) and downstream (accepting machines). **A config with both doesn't start**
        // (silently connecting both makes Slack start load-balancing, bringing split-brain straight back)
        let wiring = machine::Wiring::resolve(
            |k| secrets.get(k).cloned().or_else(|| std::env::var(k).ok()),
            &bridge::Access::load(&dir),
            machine::address_of,
        )?;
        let mode = wiring.upstream.clone();
        crate::service::Service::keep_workers_on_restart();
        LogCtx::default().info(
            "bridge",
            &format!("starting — state dir {}", dir.path().display()),
        );
        watch_liveness();

        let (msg_tx, mut msg_rx) = mpsc::channel(64);
        let (click_tx, mut click_rx) = mpsc::channel(16);
        // Take it **before** starting to listen. Taken after, live commands that arrived during the few hundred ms of
        // connecting and auth.test look like "posted before start-up" and are silently dropped
        let started_at_ms = Host::now_ms();

        let link_address = match &wiring.upstream {
            machine::Mode::Relay { url, .. } => url.clone(),
            _ => String::new(),
        };
        let machine_name = match wiring.self_id.clone() {
            Some(id) if !id.is_empty() => id,
            _ => Host::name().await,
        };
        // What this Bridge sends up to the gateway: answers (`ProjectSet`) and the commands only the
        // gateway can run (`route`, `pwd <machine>`). On the gateway itself it loops back into its own
        // fleet, so both sides go through the same handler
        let (up_tx, up_rx) = mpsc::unbounded_channel();
        let up_is_linked = !matches!(wiring.upstream, machine::Mode::Direct { .. });
        // No Owner on the gateway: make sure there is a setup code to become one with (an install from
        // before setup codes has none). Shown by `agentgw status`, never in Slack or the logs
        if !up_is_linked && bridge::Access::load(&dir).owner.is_empty() {
            match crate::owner_code::ensure(&dir) {
                Ok(_) => LogCtx::default().info("bridge", "no Owner yet — waiting for the setup code (`agentgw status` shows it)"),
                Err(e) => LogCtx::default().error("bridge", &format!("no Owner yet, and the setup code could not be saved: {e}")),
            }
        }
        // Whether the link to the gateway is up right now; the link itself keeps it current
        let link_up = Arc::new(std::sync::atomic::AtomicBool::new(false));
        // Proof of work for the supervisor and `status`, and the watchdog on the main loop (`alive`)
        crate::alive::spawn_writer(dir.clone(), up_is_linked.then(|| link_up.clone()));
        crate::alive::spawn_watchdog();
        let uplink: machine::Uplink = Arc::new(tokio::sync::Mutex::new(up_rx));
        // Tool calls that need the gateway's answer. Only where there is a gateway to ask: this Bridge
        // is one (it accepts machines) or is linked to one
        let gateway_ask = (wiring.children.is_some() || up_is_linked)
            .then(|| machine::GatewayAsk::new(up_tx.clone()));
        // What each thread's agent is doing: the main loop writes it, the link handler reads it
        let activity = crate::bridge::activity::ActivityRef::default();
        // Built here, not in `Deps` below: the link task needs it too, to see whether a busy agent's
        // window is still there when `thread_activity` asks (it holds no state, so sharing is free)
        let agent: crate::agent::AgentRef = Arc::new(Claude::real());
        // Via Relay the bot token **comes in the handshake**, so the Api can only be built after it.
        // This is the only ordering difference from a direct connection.
        let (bot_token, link_home, gateway_name, relay_rx) = match &mode {
            machine::Mode::Direct { bot_token, .. } => {
                // The gateway (or a Bridge on its own) reads the text for its agents' system prompt
                // itself; machines take it from the handshake below
                crate::system_prompt::load_source(&dir);
                crate::output_style::load_source(&dir);
                (bot_token.clone(), None, None, None)
            }
            machine::Mode::Relay {
                url,
                api_token,
                bridge_id,
            } => {
                let (tx, mut rx) = mpsc::channel(64);
                let l = Arc::new(machine::RelayLink::new(url, api_token, bridge_id, uplink.clone(), link_up.clone()));
                tokio::spawn({
                    let l = l.clone();
                    async move { l.run(tx).await }
                });
                // Nothing can be written to Slack until the first Ready. **Wait**
                let (token, home, gateway) = loop {
                    match rx.recv().await {
                        Some(machine::FromRelay::Ready { bot_token, home, gateway, quiet_updates, owner, system_prompt, output_style }) => {
                            set_quiet_updates(quiet_updates);
                            crate::system_prompt::adopt(&dir, system_prompt);
                            crate::output_style::adopt(&dir, output_style);
                            // Before the Bridge is built, so it starts with the gateway's Owner
                            adopt_owner(&dir, owner);
                            break (bot_token, home, gateway);
                        }
                        // **Don't exit when the handshake is refused.** Exiting makes the supervisor restart at once,
                        // and that hammering trips systemd's start rate limit (default 5 in 10 seconds),
                        // leaving the unit `failed` — a momentary 401 during a deploy
                        // keeps a machine down for good (2026-08-03, a machine stopped for 5 hours 15 minutes).
                        // `RelayLink::run` keeps reconnecting with pauses in between, so just wait here
                        Some(machine::FromRelay::Fatal(f)) => {
                            LogCtx::default().error(
                                "bridge",
                                &format!("remote link: {} — retrying until it is fixed", f.message()),
                            );
                            // Refused as too old before anything started: nothing here to wind down,
                            // so step down and let the service manager start the new binary
                            if f == machine::Fatal::WrongVersion && machine::update_after_refusal().await {
                                LogCtx::default().info("bridge", "remote link: updated — restarting into the new binary");
                                std::process::exit(0);
                            }
                            continue;
                        }
                        Some(_) => continue, // anything arriving before acceptance is dropped
                        None => return Err("relay link ended before the handshake".into()),
                    }
                };
                (token, home, gateway, Some(rx))
            }
        };
        // Apply the home carried in the first handshake here. `Access::load` rereads it after this,
        // so the start-up notice (online) goes to the same channel as the gateway's from the start
        adopt_home(&dir, link_home);
        if !matches!(mode, machine::Mode::Direct { .. }) {
            drop_gateway_records(&dir);
        }

        // Every call goes through the one place a quiet scheduled run's output stops
        let api: crate::chat::ChatRef = crate::chat::quiet::Quiet::wrap(Arc::new(slack::Api::new(&bot_token)?));
        let (hook_tx, mut hook_rx) = mpsc::unbounded_channel();
        let (dispo_tx, mut dispo_rx) = mpsc::channel(64);
        let (hook_port, hook_token) = HookIntake::serve(&dir, hook_tx.clone()).await?;
        let (mcp_port, mcp_token) = mcp::Mcp::serve(
            &dir,
            Arc::new(turn::ToolExec {
                slack: api.clone(),
                state_dir: dir.path().to_path_buf(),
                dispo: dispo_tx,
                ask: gateway_ask.clone(),
            }),
            hook_tx,
        )
        .await?;
        let (cmd_tx, mut cmd_rx) = mpsc::channel(16);
        // Deliveries run off the loop and report back here. 64 is plenty: one per window in flight
        let (deliv_tx, mut deliv_rx) = mpsc::channel::<DeliveryDone>(64);
        // One round of screen readings at a time is plenty: the watch fires every 10s
        let (dialog_tx, mut dialog_rx) = mpsc::channel::<DialogScan>(4);
        let (probe_tx, mut probe_rx) = mpsc::channel::<ProbeDone>(4);
        let (sticky_tx, mut sticky_rx) = mpsc::channel::<StickyPosted>(64);
        let (reload_tx, mut reload_rx) = mpsc::channel(4);
        // The gateway asking for a thread's machine to be written down. **Only this loop writes
        // threads.json**, so the gateway hands the pair over instead of saving the file itself.
        let (remember_tx, mut remember_rx) = mpsc::channel::<crate::bridge::gateway::RouteNote>(64);
        // Threads this machine has been relieved of (the gateway gave them to someone else).
        let (left_tx, mut left_rx) = mpsc::channel::<(String, String, String, String)>(16);
        // Conversations on their way here. One slice per message; the last one puts it in place
        let (arriving_tx, mut arriving_rx) = mpsc::channel::<ArrivingThread>(64);
        // The gateway addressing **its own** Bridge. It serves channels like any machine, so a frame
        // meant for it has to arrive the same way one sent down a link does.
        let (down_tx, down_rx) = mpsc::channel::<machine::FromRelay>(64);
        // The signal that the link to the gateway was re-established (only machines use it)
        let (relink_tx, mut relink_rx) = mpsc::channel(4);
        // A new binary is in place (`update`): restart into it the way `restart` does
        let (updated_tx, mut updated_rx) = mpsc::channel::<String>(4);
        PROCESS_START.get_or_init(std::time::Instant::now);
        consume_restart_marker(&dir, api.as_ref()).await;

        // When accepting machines, Slack events go here **before being folded**. Once it's decided whose they are,
        // only our own share goes back to msg_tx / click_tx (= local delivery goes through the same conversion as a direct connection)
        let fleet = wiring.children.map(|listen| {
            // If exposed beyond loopback, leave one line. **Not refused** (decided 2026-08-02), but
            // a Bridge running without the TLS in front can't be noticed if the log shows no trace either
            if listen.is_exposed() {
                LogCtx::default().info(
                    "bridge",
                    &format!(
                        "children port {} is outside the loopback — \
                         put TLS in front (tailscale serve / reverse proxy) or the bot token \
                         crosses the network in the clear",
                        listen
                            .addrs
                            .iter()
                            .filter(|a| !a.ip().is_loopback())
                            .map(|a| a.to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                );
            }
            // How an `update` is told in home. The gateway's choice; machines take it from the handshake
            let notices = dir.load_env().unwrap_or_default().into_iter().find(|(k, _)| k == UPDATE_NOTICES_KEY).map(|(_, v)| v);
            set_quiet_updates(quiet_updates_of(notices.as_deref()));
            let fleet = Arc::new(crate::bridge::gateway::Fleet {
                links: crate::bridge::gateway::LinkServer::new(),
                token: listen.token,
                self_id: wiring.self_id.clone().unwrap_or_default(),
                bot_token: bot_token.clone(),
                api: api.clone(),
                dir: dir.clone(),
                cooldown: Default::default(),
                homes: Default::default(),
                presence: tokio::sync::Mutex::new(crate::bridge::gateway::Presence::starting_at(crate::clock::now_ms())),
                owner_sent: Default::default(),
                prompt_watch: Default::default(),
                style_watch: Default::default(),
                bot_user_id: Default::default(),
                msg_tx: msg_tx.clone(),
                click_tx: click_tx.clone(),
                reload: reload_tx.clone(),
                // Seeded from disk so a restart keeps sending each thread where it was going
                thread_routes: tokio::sync::Mutex::new(
                    crate::bridge::state::Threads::load(&dir).bridges(),
                ),
                remember: remember_tx.clone(),
                to_self: down_tx.clone(),
                live_here: Some({
                    let (dir, agent) = (dir.clone(), agent.clone());
                    std::sync::Arc::new(move || live_here(&dir, Some(&agent)))
                }),
                threads_here: Some({
                    let (dir, agent, activity) = (dir.clone(), agent.clone(), activity.clone());
                    std::sync::Arc::new(move || threads_here(&dir, Some(&agent), &activity, crate::clock::now_ms()))
                }),
                home: Default::default(),
                tunnels: Default::default(),
                // A post can come twice in the minutes after start-up: read back from Slack, and
                // sent again by Slack (`slack::catch_up`)
                recent_posts: std::sync::Mutex::new(gateway::RecentPosts::open_until(
                    crate::clock::now_ms() + gateway::RecentPosts::WINDOW_MS,
                )),
                renaming: Default::default(),
                asks: tokio::sync::Mutex::new(crate::bridge::state::Threads::load(&dir).asked()),
                reads: Default::default(),
                late_perm_answers: Default::default(),
                channel_rows: Default::default(),
                closed_with: Default::default(),
                departed: Default::default(),
                waiting: Default::default(),
                away: std::sync::Mutex::new(crate::bridge::gateway::away::AwayBook::load(&dir)),
                offline_told: Default::default(),
                // Kept in a file, so a restart hands over what was held and does not restart the count
                held: std::sync::Mutex::new(crate::bridge::gateway::held::HeldBook::load(&dir)),
                ask_capable: Default::default(),
                schedule_capable: Default::default(),
                catch_up: crate::bridge::gateway::CatchUp::settling(crate::bridge::gateway::CATCH_UP_SETTLE_MS),
                resending: Default::default(),
                joins: Default::default(),
                admin_waits: Default::default(),
                perms: std::sync::Mutex::new(crate::bridge::gateway::perms::load_open(&dir)),
                stalls: Default::default(),
                nudges: Default::default(),
                watched: Default::default(),
                schedules: Default::default(),
                boards: std::sync::Mutex::new(crate::bridge::gateway::board::load(&dir)),
            });
            // One listener per address: loopback for whatever terminates TLS in front, the LAN address
            // for machines on the same network
            for addr in listen.addrs.clone() {
                tokio::spawn(crate::bridge::gateway::serve_children(fleet.clone(), addr));
            }
            tokio::spawn(fleet.clone().watch_presence());
            tokio::spawn(fleet.clone().drive_updates());
            tokio::spawn(fleet.clone().sweep_gone_channels());
            tokio::spawn(fleet.clone().drive_lead_perms());
            tokio::spawn(fleet.clone().drive_stalls());
            tokio::spawn(fleet.clone().drive_sweep());
            tokio::spawn(fleet.clone().drive_schedules());
            tokio::spawn(fleet.clone().drive_boards());
            tokio::spawn(fleet.clone().drive_topics());
            tokio::spawn(fleet.clone().drive_home());
            tokio::spawn(fleet.clone().keep_home_current());
            tokio::spawn(fleet.clone().drive_files());
            // Stops owed to the gateway's own threads from before a restart (a machine's go out when
            // it reports in)
            tokio::spawn({
                let fleet = fleet.clone();
                async move { fleet.resend_stops().await }
            });
            {
                // Frames the gateway addresses to itself, handled exactly as a machine handles the
                // ones that come down its link
                let sinks = RelaySinks {
                    msg_tx: msg_tx.clone(),
                    click_tx: click_tx.clone(),
                    dir: dir.clone(),
                    reload: reload_tx.clone(),
                    relink: relink_tx.clone(),
                    up: up_tx.clone(),
                    machine: wiring.self_id.clone().unwrap_or_default(),
                    gateway_url: String::new(),
                    left: left_tx.clone(),
                    arriving: arriving_tx.clone(),
                    updated: updated_tx.clone(),
                    asker: gateway_ask.clone(),
                    activity: activity.clone(),
                    agent: Some(agent.clone()),
                };
                let mut down_rx = down_rx;
                tokio::spawn(async move {
                    while let Some(item) = down_rx.recv().await {
                        pump_relay(item, &sinks).await;
                    }
                });
            }
            {
                // The gateway's own channels: its Bridge asks through the same channel a machine uses
                let (fleet, up) = (fleet.clone(), uplink.clone());
                let me = wiring.self_id.clone().unwrap_or_default();
                tokio::spawn(async move {
                    // **Take the frame, then let go of the lock.** Written as one `while let`, the guard
                    // lives through the body — so the lock was held across Slack I/O and access.json
                    // writes, serializing every machine behind the slowest frame, and any future lock of
                    // the uplink inside the handler would deadlock
                    loop {
                        let frame = {
                            let mut rx = up.lock().await;
                            rx.recv().await
                        };
                        let Some(frame) = frame else { break };
                        fleet.on_machine_frame(&me, frame).await;
                    }
                });
            }
            fleet
        });
        // Only when the gateway is behind NAT do we go out to fetch the machine
        if let Some(fleet) = &fleet
            && let Ok(raw) = std::env::var("AGENTGW_CHILD_URLS")
        {
            let targets = machine::child_urls(&raw);
            if !targets.is_empty() {
                LogCtx::default().info(
                    "relay",
                    &format!(
                        "dialling {} child(ren) from AGENTGW_CHILD_URLS: {}",
                        targets.len(),
                        targets
                            .iter()
                            .map(|(id, _)| id.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                );
                fleet.dial_children(targets);
            }
        }
        // For machines a direct connection can't reach, the gateway opens an ssh tunnel. **Which ones
        // is in their records** — the same place that says which addresses to open, so the two can't
        // disagree. **Held as a child process of agentgw**: it only needs to be up while we are
        if let Some(fleet) = &fleet {
            // The exit is our loopback, whatever the machine dials at its own end
            let port = machine::link_port(|k| std::env::var(k).ok());
            for (child, link) in bridge::Access::load(&dir).machines {
                let Some(target) = link.ssh_target.filter(|t| !t.trim().is_empty()) else {
                    continue;
                };
                tokio::spawn(gateway::keep_tunnel(
                    fleet.clone(),
                    child,
                    target,
                    format!("127.0.0.1:{port}"),
                ));
            }
        }
        let fleet_tx = fleet.as_ref().map(|fleet| {
            let (tx, mut rx) = mpsc::channel::<slack::FleetEvent>(64);
            let fleet = fleet.clone();
            tokio::spawn(async move {
                while let Some(item) = rx.recv().await {
                    fleet.on_fleet_event(item).await;
                }
            });
            tx
        });

        match (mode, relay_rx) {
            (machine::Mode::Direct { app_token, bot_token }, _) => {
                // Restarted: read back what was posted while no process was connected to Slack
                // (a predecessor older than the stepped-down note left only the quiet-start one, which
                // it wrote a moment later, while going down for an update)
                let now = crate::clock::now_ms();
                let catch_up_since = take_stepped_down(&dir, now).or_else(|| peek_quiet_start(&dir, now));
                tokio::spawn(async move {
                    // **Returning is a failure too.** `listen` ends with `Ok(())` when the socket closes for
                    // good, so an `if let Err` here caught nothing: the Bridge stayed up with an empty inbox
                    // and looked, from Slack, exactly like a hang. Going down hands it to the service manager
                    let why = match slack::Api::listen(&app_token, &bot_token, msg_tx, click_tx, fleet_tx, catch_up_since).await {
                        Err(e) => format!("socket mode stopped: {e}"),
                        Ok(()) => "socket mode closed and will not reopen".to_string(),
                    };
                    LogCtx::default().error("slack", &why);
                    eprintln!("slack bridge: {why}");
                    std::process::exit(1);
                });
            }
            // Via the gateway. **Fed into the same two channels**, so not one line downstream changes
            (machine::Mode::Relay { .. }, Some(mut rx)) => {
                let sinks = RelaySinks {
                    msg_tx,
                    click_tx,
                    dir: dir.clone(),
                    reload: reload_tx.clone(),
                    relink: relink_tx.clone(),
                    up: up_tx.clone(),
                    machine: machine_name.clone(),
                    gateway_url: link_address.clone(),
                    left: left_tx.clone(),
                    arriving: arriving_tx.clone(),
                    updated: updated_tx.clone(),
                    asker: gateway_ask.clone(),
                    activity: activity.clone(),
                    agent: Some(agent.clone()),
                };
                tokio::spawn(async move {
                    while let Some(item) = rx.recv().await {
                        pump_relay(item, &sinks).await;
                    }
                });
            }
            (machine::Mode::Relay { .. }, None) => {
                unreachable!("a machine behind a gateway always has a receiver")
            }
        }

        if bridge::Access::load(&dir).owner.is_empty() {
            LogCtx::default().info("bridge", "no owner in access.json — serving nobody");
        }
        // Asked once at start-up. A failure doesn't stop start-up — command checks just only match the form without a mention
        // **Asked again until Slack answers** (up to a minute): without the bot's id every post that
        // calls it by @mention is dropped for as long as this process runs (2026-12-07: started while
        // the name server was down, it dropped them for 90 minutes)
        let mut asked = api.auth_test().await;
        for _ in 0..AUTH_TEST_RETRIES {
            if asked.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            asked = api.auth_test().await;
        }
        let (bot_user_id, _bot_name) = match asked {
            Ok((id, name)) => {
                LogCtx::default().info(
                    "bridge",
                    &format!("bot user id {id} ({})", name.as_deref().unwrap_or("?")),
                );
                (Some(id), name)
            }
            Err(e) => {
                LogCtx::default().error("bridge", &format!(
                        "auth.test failed: {e} — commands written with an @mention won't be recognized"
                    ));
                (None, None)
            }
        };
        // Each thread's language, kept across restarts (shared with the gateway in this process)
        thread_lang::open(Some(dir.path().to_path_buf()), api.clone(), bot_user_id.clone());
        // Fleet command checks need the same id (`@bot route …`)
        if let Some(fleet) = &fleet {
            *fleet.bot_user_id.lock().await = bot_user_id.clone();
        }
        // Windows: which shells start here (see `agent::shells`) — shapes the agents' settings
        #[cfg(windows)]
        let shells = {
            let s = crate::agent::shells::probe();
            LogCtx::default().info("bridge", &format!("shells: {}", s.summary()));
            // For `status`, which runs in another session and cannot see what starts in this one
            let _ = std::fs::write(dir.join("shells.txt"), s.summary());
            Some(s)
        };
        #[cfg(not(windows))]
        let shells: Option<crate::agent::shells::Shells> = None;
        let mut hooks_settings = HookIntake::settings_json(hook_port, &hook_token, shells.as_ref());
        // agentgw's state folder is part of the agent's work — the files people post (`inbox/`), the
        // logs, Claude's memory — so it is one of the agent's working directories. Reading there
        // opened Claude Code's "read outside the working directories" confirmation (2026-12-06, a
        // screenshot). The sign-in files in it still ask, and the hook gives those to the Owner.
        hooks_settings["permissions"] = crate::bridge::perm_screen::state_dir_permissions(dir.path());
        let mut b = Bridge::new(
            Deps {
                slack: api.clone(),
                agent: agent.clone(),
                clock: Arc::new(crate::clock::SystemClock),
                dir,
            },
            Config {
                hooks_settings,
                shells_problem: shells.as_ref().and_then(|s| s.problem()),
                mcp_port,
                mcp_token,
                bot_user_id,
                started_at_ms,
                fleet: fleet.is_some(),
                machine_name: machine_name.clone(),
                deliv_tx,
                dialog_tx,
                probe_tx,
                sticky_tx,
                cmd_tx,
                ask_gateway: (fleet.is_some() || up_is_linked).then(|| up_tx.clone()),
                link: up_is_linked.then(|| LinkStatus {
                    gateway: gateway_name.clone(),
                    address: link_address.clone(),
                    up: link_up.clone(),
                }),
                machines_now: fleet.as_ref().map(|fleet| {
                    let fleet = fleet.clone();
                    Arc::new(move || fleet.links.connected()) as Arc<dyn Fn() -> Vec<String> + Send + Sync>
                }),
                activity: activity.clone(),
            },
        );
        b.accounts.ask = gateway_ask.clone();
        // **Only a machine reports.** The gateway's own access already holds its folders, and among them
        // the copies it keeps of other machines' — reporting those would claim them as its own
        if up_is_linked
            && let Some(up) = &b.ask_gateway
        {
            report_folders(&b.deps.dir, up, &Host::name().await, Some(&link_address));
            // It runs scheduled tasks' check programs (after its version, which clears what it said before)
            let _ = up.send(crate::bridge::gateway::link::LinkFrame::ChecksCapable {});
        }
        // The bot's Home follows what happens here
        if let Some(up) = &b.ask_gateway {
            tokio::spawn(tell_threads(b.deps.dir.clone(), agent.clone(), activity.clone(), up.clone()));
        }
        // The issue a thread carries, looked at when a person writes `done`: a machine asks its gateway
        b.issues = match (up_is_linked, gateway_ask.clone()) {
            (true, Some(ask)) => Some(Arc::new(done_check::ViaGateway(ask))),
            _ => Some(Arc::new(done_check::Linear { dir: b.deps.dir.clone() })),
        };
        // The Owner's To-dos (off until `agentgw todos` turns them on). Only where the Owner's token is
        // kept: the gateway, or a Bridge on its own — never a machine linked to one
        if !up_is_linked {
            b.owner_todos = Some(owner_todos_from_settings(&b.deps));
        }
        let (times, stale_prompts) = b.start_up_before_posts().await;
        LogCtx::default().info("bridge", &format!("start-up: taking posts after {times}"));
        // What can wait runs once the loop below is taking posts (`start_up_after_posts`)
        let mut after_posts = Some(stale_prompts);
        // tokio's signal is in features = ["full"] (no new dependency).
        // slack-morphism grabs TERM_SIGNALS first via signal-hook, but the registry
        // allows several receivers per signal, so both get it
        let mut signals = Signals::new()?;
        let mut flush = tokio::time::interval(FLUSH_INTERVAL);
        /// One step of the flush tick, timed. Over [`SLOW_STEP_MS`] it adds its name to `$slow`.
        /// `$slow` is passed in because a macro body cannot see the caller's locals.
        macro_rules! timed {
            ($slow:ident, $name:literal, $call:expr) => {{
                let started = std::time::Instant::now();
                $call;
                let ms = started.elapsed().as_millis();
                if ms >= u128::from(SLOW_STEP_MS) {
                    $slow.push(format!(concat!($name, "={}ms"), ms));
                }
            }};
        }

        let step_down = b.step_down.clone();
        loop {
            tokio::select! {
                // **Each step speaks the language of the thread it is about** (`thread_lang`)
                Some(msg) = msg_rx.recv() => thread_lang::scoped_inbound(&msg, b.on_inbound(&msg)).await,
                // The rest of start-up, once: after the posts that came in while starting are taken.
                // It only talks to Slack about the past, off the loop, so no post waits for it
                _ = std::future::ready(()), if after_posts.is_some() && msg_rx.is_empty() => {
                    let stale = after_posts.take().unwrap_or_default();
                    // Runs on its own and logs when done; the loop goes straight back to posts
                    drop(b.start_up_after_posts(stale));
                }
                Some(ev) = hook_rx.recv() => {
                    let key = b.key_of_session(&ev.session_id);
                    thread_lang::scoped_key(key.as_ref(), b.on_hook(ev)).await
                }
                // If this clogs, agents freeze on every MCP tool call — always take it
                Some(d) = dispo_rx.recv() => {
                    let key = d.thread_ts.as_deref().map(|t| ThreadKey::new(&d.channel_id, t));
                    thread_lang::scoped_key(key.as_ref(), b.on_disposition(d)).await
                }
                Some(fx) = cmd_rx.recv() => {
                    let key = fx.thread_key();
                    thread_lang::scoped_key(key.as_ref(), b.on_cmd_fx(fx)).await
                }
                // A delivery finished off the loop. Everything that used to follow the call happens here
                Some(d) = deliv_rx.recv() => {
                    let key = d.key.clone();
                    thread_lang::scoped_key(Some(&key), b.on_delivery_done(d)).await
                }
                // A round of screen readings came back from off the loop
                Some(scan) = dialog_rx.recv() => b.decide_dialogs(scan).await,
                // A probe that ran off the loop came back
                // A progress message's first post came back with its ts
                Some(done) = sticky_rx.recv() => {
                    let key = done.key.clone();
                    thread_lang::scoped_key(Some(&key), b.on_sticky_posted(done)).await
                }
                Some(p) = probe_rx.recv() => match p {
                    ProbeDone::Usage(out) => b.on_usage_probe(out).await,
                    ProbeDone::SignIn(v) => b.on_sign_in_probe(v).await,
                    ProbeDone::Accounts(v) => b.on_accounts_read(v),
                    ProbeDone::AccountUsage(name, out) => b.on_usage_probe_of(&name, out).await,
                    ProbeDone::AccountSignIn(name, a) => b.on_account_sign_in(name, a).await,
                },
                Some(c) = click_rx.recv() => {
                    let key = b.key_of_click(&c);
                    thread_lang::scoped_key(key.as_ref(), b.on_perm_click(c)).await
                }
                _ = flush.tick() => {
                    crate::alive::loop_turned();
                    // **Every branch of this loop is one task.** While a step here runs, inbound
                    // messages, hooks and dispositions all wait — and most steps log nothing when
                    // they succeed, so a slow one is invisible. Any step over the budget names
                    // itself (measured: deliveries arriving tens of seconds late with the Bridge
                    // apparently idle)
                    let mut slow: Vec<String> = Vec::new();
                    let tick = std::time::Instant::now();
                    timed!(slow, "transcripts", b.scan_transcripts());
                    timed!(slow, "stall", b.stall_tick());
                    timed!(slow, "drains", b.run_drains().await);
                    timed!(slow, "stickies", b.flush_stickies().await);
                    timed!(slow, "mirrors", b.flush_mirrors());
                    timed!(slow, "perm-expiry", b.expire_perm_prompts().await);
                    timed!(slow, "confirmations", b.sweep_confirms().await);
                    timed!(slow, "dialogs", b.dialog_kick());
                    timed!(slow, "retries", b.retry_pending(&LogCtx::default()));
                    timed!(slow, "unreceived", b.warn_unreceived(&LogCtx::default()));
                    timed!(slow, "stuck-deliveries", b.give_up_stuck_deliveries(&LogCtx::default()));
                    timed!(slow, "stale-pools", b.give_up_stale_pools(&LogCtx::default()).await);
                    timed!(slow, "sweep-pools", b.sweep_pools(&LogCtx::default()));
                    timed!(slow, "worker-cleanup", b.cleanup_workers().await);
                    timed!(slow, "usage", b.usage_kick());
                    timed!(slow, "owner-zone", b.owner_zone_kick());
                    timed!(slow, "sign-in", b.sign_in_kick());
                    timed!(slow, "accounts", b.accounts_kick());
                    timed!(slow, "account-usage", b.account_usage_kick());
                    timed!(slow, "account-sign-in", b.account_sign_in_kick());
                    timed!(slow, "held", b.release_held().await);
                    timed!(slow, "switched", b.stop_switched().await);
                    if !slow.is_empty() {
                        LogCtx::default().info(
                            "bridge",
                            &format!(
                                "flush tick held the loop for {}ms — {}",
                                tick.elapsed().as_millis(),
                                slow.join(" ")
                            ),
                        );
                    }
                }
                _ = signals.term.recv() => b.shutdown("signal:SIGTERM").await,
                _ = signals.int.recv() => b.shutdown("signal:SIGINT").await,
                _ = signals.hup.recv() => b.reload_from_disk(),
                // The fleet side wrote access.json (route / set-home / owner). Only that file: every
                // sender writes access.json alone, and threads.json (2.7MB) took 0.2s a read, nine
                // times in two seconds of a rollout, with posts waiting behind it. Signals already
                // queued are read by this one reload
                Some(()) = reload_rx.recv() => {
                    while reload_rx.try_recv().is_ok() {}
                    b.reload_access_from_disk();
                }
                // The gateway decided which machine a thread belongs to. Writing it is this loop's
                // job alone — see `Threads::set_bridge`
                Some(note) = remember_rx.recv() => b.note_thread_routes(note),
                // This thread is another machine's now: let go of it before it answers twice
                Some((channel, thread_ts, to, path)) = left_rx.recv() => match thread_ts.is_empty() {
                    true => b.forget_channel(&channel).await,
                    false => b.give_up_thread(&channel, &thread_ts, &to, &path).await,
                },
                // A slice of a conversation being moved here
                Some(part) = arriving_rx.recv() => b.take_thread_chunk(part).await,
                // The link to the gateway was re-established. **Nothing is posted**: this process never
                // stopped, so "online" would tell nobody anything new — it used to post one from every
                // machine each time the gateway restarted. When the gateway had told home the link was
                // lost, the gateway itself says it is back (`Presence::on_connect`)
                Some(()) = relink_rx.recv() => LogCtx::default().info("bridge", "link to the gateway re-established (no notice)"),
                // A restart request from the operator. Joins the same path as Slack's `restart`,
                // skipping the checklist, status and marker since there's no requester thread
                _ = signals.usr1.recv() => b.maintenance_restart("SIGUSR1", None, &LogCtx::default()).await,
                // A restart's slow steps are done: take the last posts, save and go
                _ = step_down.notified() => b.step_down_now(&mut msg_rx).await,
                // `update` put a new binary where this one was started from. The same restart as
                // `restart`: agents keep running, and the service manager starts the new file
                Some(why) = updated_rx.recv() => b.maintenance_restart(&why, None, &LogCtx::default()).await,
                else => break,
            }
        }
        Ok(())
    }
}

/// **Consumes** the marker the previous process left when going down with `restart` (read, then delete).
/// Left in place, the next start would post an unexplained "✅ restart complete".
/// This implementation has no auto-resume of interrupted threads, so the resume line closes with 0 entries.
async fn consume_restart_marker(dir: &crate::state_dir::StateDir, api: &dyn crate::chat::Chat) {
    let ctx = LogCtx::default();
    let path = dir.restart_marker();
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return;
    };
    if let Err(e) = std::fs::remove_file(&path) {
        ctx.error(
            "bridge",
            &format!(
                "could not remove the restart marker (a later start may post a false ✅): {e}"
            ),
        );
    }
    let m: serde_json::Value = serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null);
    let (Some(channel), Some(ts)) = (m["channel"].as_str(), m["progress_ts"].as_str()) else {
        ctx.info(
            "bridge",
            "restart marker consumed — no progress checklist to finish",
        );
        return;
    };
    let done = RestartPhase::Done.render(None);
    match api.update_message(channel, ts, &done).await {
        Ok(()) => ctx.info(
            "bridge",
            &format!("restart: checklist completed for {channel}:{ts} (marker consumed)"),
        ),
        Err(e) => ctx.error(
            "bridge",
            &format!("restart: could not finish the progress checklist for {channel}:{ts}: {e}"),
        ),
    }
}

/// What to ask outside commands about this machine.
pub struct Host;

impl Host {
    /// Gets the host name for home notices with a single `hostname` (same approach as `now_wallclock`).
    /// It's decoration, so failures don't bring anything down — `unknown` is used.
    pub async fn name() -> String {
        let out = tokio::process::Command::new("hostname").output().await;
        match out {
            Ok(o) if o.status.success() => {
                let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
                if s.is_empty() {
                    "unknown".to_string()
                } else {
                    s
                }
            }
            _ => "unknown".to_string(),
        }
    }

    /// Where agents for channels / DMs with no route stand. **pwd and spawn read this same value**
    /// (usage probes, the cwd fallback for context/resume, and the login session's `-c` all come here too).
    /// `workerHomeOf` = `access.workerHome ?? homedir()` — it must not change with where the Bridge
    /// was started from. Falls back to the current directory only when HOME can't be read.
    ///
    /// ponytail: `access.workerHome` isn't typed yet (it's round-tripped as an unknown field).
    /// Once setup starts writing it, read it here first
    pub fn home() -> String {
        match crate::state_dir::home_env() {
            Some(h) if !h.is_empty() => h,
            _ => std::env::current_dir()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| ".".to_string()),
        }
    }

    /// Wall-clock epoch ms for the wiring in `run()`. Bridge methods read `deps.clock` instead.
    pub fn now_ms() -> u64 {
        crate::clock::now_ms()
    }
}

/// Feeds what comes from Relay into **the same two channels** as direct mode.
///
/// This is where "via Relay" and "direct" meet. Events are turned back into slack-morphism types and then
/// into `InboundMsg` — the point is **not duplicating the conversion logic**: a second copy would sooner or later
/// make the gates decide differently for direct and Relay.
///
/// One slice of a conversation being moved onto this machine.
pub struct ArrivingThread {
    pub channel: String,
    pub thread_ts: String,
    pub session_id: String,
    /// Where it will live here.
    pub path: String,
    pub from_machine: String,
    pub from_path: String,
    /// The thread's row, on the first slice only.
    pub entry: Option<serde_json::Value>,
    pub seq: u32,
    pub last: bool,
    pub data: String,
}

/// Cut `text` into pieces of at most `max` bytes, **never mid-line**.
///
/// A transcript is one JSON object per line. Splitting inside one would leave the receiver holding
/// two halves that only mean anything joined in the right order — true here, but it stops being true
/// the moment a slice is ever retried or reordered, and the cost of not allowing it is this function.
fn split_on_lines(text: &str, max: usize) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while rest.len() > max {
        // Back off to the last line break inside the budget; a single line longer than the budget
        // has to go whole, since cutting it would corrupt it
        // On a character boundary: the budget is in bytes, and slicing inside a multi-byte
        // character (any Japanese conversation) panics and ends the process
        let cut = match rest[..rest.floor_char_boundary(max)].rfind('\n') {
            Some(at) => at + 1,
            None => rest.find('\n').map(|at| at + 1).unwrap_or(rest.len()),
        };
        let (head, tail) = rest.split_at(cut);
        out.push(head);
        rest = tail;
    }
    out.push(rest);
    out
}

/// `reload` is the "access.json was written, reread it" signal. **Writing without it leaves a running
/// Bridge looking at the old value (no Owner), dropping everything that arrives as `no-owner`** — since it's dropped
/// at the door, even the command that fixes the Owner can't get in, and only a restart gets out (happened on a real machine 2026-08-02).
///
/// ponytail: the signal and the payload are separate channels, so for one round where both arrive at the same moment
/// the order can flip (only when the handshake and the payload arrive together). If it matters, wait for an ack over a oneshot
/// Applies the home carried in the handshake to our current value. **true if it changed** (the caller sends the
/// reread signal).
///
/// **The start-up "wait for the first `Ready`" goes through here too.** The wait loop took only the bot token and
/// dropped home, so the home the gateway sends once in `attach()` was read by nobody, and a
/// freshly started machine posted its notices to its own old home (or, unset → the Owner's DM)
/// (2026-08-02 on a real machine: a machine's online notice went to a different channel than the gateway's home).
/// Take the gateway's Owner as this machine's. `true` if it changed (the caller reloads). A machine
/// never decides an Owner itself, so whatever the gateway says wins; `None` leaves it as it is.
fn adopt_owner(dir: &crate::state_dir::StateDir, owner: Option<String>) -> bool {
    let Some(owner) = owner.filter(|o| !o.is_empty()) else { return false };
    let mut access = bridge::Access::load(dir);
    if access.owner == owner {
        return false;
    }
    access.owner.clone_from(&owner);
    if let Err(e) = access.save(dir) {
        LogCtx::default().error("bridge", &format!("could not save the owner: {e}"));
        return false;
    }
    LogCtx::default().info("bridge", &format!("remote link: owner is now {owner} (from the gateway)"));
    true
}

fn adopt_home(dir: &crate::state_dir::StateDir, home: Option<String>) -> bool {
    let Some(home) = home else { return false };
    let mut access = bridge::Access::load(dir);
    if access.home_channel.as_deref() == Some(home.as_str()) {
        return false;
    }
    access.home_channel = Some(home.clone());
    if let Err(e) = access.save(dir) {
        LogCtx::default().error("bridge", &format!("could not save the home channel: {e}"));
        return false;
    }
    LogCtx::default().info(
        "bridge",
        &format!("remote link: home channel is now {home}"),
    );
    true
}

/// Where [`pump_relay`] hands things on, and who this machine is (for the words it answers with).
struct RelaySinks {
    msg_tx: mpsc::Sender<InboundMsg>,
    click_tx: mpsc::Sender<slack::PermClick>,
    dir: crate::state_dir::StateDir,
    reload: mpsc::Sender<()>,
    relink: mpsc::Sender<()>,
    up: mpsc::UnboundedSender<crate::bridge::gateway::link::LinkFrame>,
    machine: String,
    /// Where this machine dials the gateway — which says which of its interfaces the link goes out of.
    gateway_url: String,
    /// Threads the gateway handed to someone else: `(channel, thread_ts, to, path)`.
    /// The main loop sends the conversation after them and tears each one down.
    /// An empty `thread_ts` means **every** thread in the channel, which is gone from Slack.
    left: mpsc::Sender<(String, String, String, String)>,
    /// Slices of a conversation arriving from the machine that had the thread.
    arriving: mpsc::Sender<ArrivingThread>,
    /// A new binary is in place: the main loop restarts into it (the reason goes in the log).
    updated: mpsc::Sender<String>,
    /// Tool calls waiting for the gateway's answer.
    asker: Option<machine::GatewayAsk>,
    /// What each thread's agent is doing (`thread_activity`), read when the gateway asks.
    activity: crate::bridge::activity::ActivityRef,
    /// To check a busy agent's window is still there before answering `thread_activity`.
    agent: Option<crate::agent::AgentRef>,
}

/// Tell the gateway where this machine works for each of its channels. The folders are **this machine's
/// record** (it reads them when it starts an agent); the gateway keeps a copy only so `route` can show
/// them. Sent at start-up and on every reconnect, so the copy is right even for folders set before it
/// started keeping one.
fn report_folders(
    dir: &crate::state_dir::StateDir,
    up: &mpsc::UnboundedSender<crate::bridge::gateway::link::LinkFrame>,
    hostname: &str,
    gateway_url: Option<&str>,
) {
    let _ = up.send(crate::bridge::gateway::link::LinkFrame::MachineHome {
        path: Host::home(),
    });
    // Where this machine can be reached, on the interface it dials the gateway from. Only it can see
    // that — its own tailnet, its own name, and which of its interfaces the route goes out of
    let local_ip = gateway_url
        .and_then(crate::setup::add_machine::host_port_of)
        .and_then(|(host, port)| crate::setup::add_machine::local_ip_toward(&host, port));
    let (host, ip) = crate::setup::add_machine::reachable_at(
        crate::setup::ssh::tailscale_json().as_deref(),
        hostname,
        crate::setup::ssh::fqdn().as_deref(),
        local_ip.as_deref(),
    );
    // **The gateway can't see which URL we dialled**, and that is what decides the address it has to
    // keep open for us — so say it here, beside where we are
    let _ = up.send(crate::bridge::gateway::link::LinkFrame::MachineHost {
        host,
        ip,
        url: gateway_url.unwrap_or_default().to_string(),
    });
    let _ = up.send(version_frame());
    // macOS: check once whether a second account could be signed in here without touching the
    // first, so the answer is in the gateway's log before the Owner tries
    if cfg!(target_os = "macos") {
        let (up, probe) = (up.clone(), dir.path().join(".agentgw-keychain-probe-start"));
        tokio::spawn(async move {
            let _ = std::fs::remove_dir_all(&probe);
            let split = if std::fs::create_dir_all(&probe).is_ok() {
                let ordinary = crate::agent::claude::Claude::auth_status_in(None).await;
                let empty = crate::agent::claude::Claude::auth_status_in(Some(&probe.to_string_lossy())).await;
                crate::bridge::accounts::keychain_split_of(ordinary.as_ref(), empty.as_ref())
            } else {
                crate::bridge::accounts::KeychainSplit::Unknown
            };
            let _ = std::fs::remove_dir_all(&probe);
            LogCtx::default().info("bridge", &format!("keychain: keeps accounts apart: {split:?}"));
            let _ = up.send(crate::bridge::gateway::link::LinkFrame::KeychainSplit { split: format!("{split:?}") });
        });
    }
    for (channel, route) in bridge::Access::load(dir).routes {
        let Some(path) = route.repo_path.filter(|p| !p.is_empty()) else {
            continue;
        };
        let _ = up.send(crate::bridge::gateway::link::LinkFrame::ProjectSet {
            channel,
            thread_ts: String::new(),
            result: Ok(path),
            thread_only: false,
            missing: None,
            created: false,
        });
    }
}

/// Fetch a build the gateway holds and put it in place of this binary. `Ok(None)` = already on it;
/// `Ok(Some(label))` = in place, restart into it. An error names the build it was for.
async fn take_build(
    dir: &crate::state_dir::StateDir,
    id: &str,
    meta: &serde_json::Value,
    sha256: &str,
) -> Result<Option<String>, (String, String)> {
    let named = meta["build"].as_str().unwrap_or("?").to_string();
    // A process on its way out would be cut off mid-download, and its successor would not know
    if machine::leaving() {
        return Err((named, "this machine is restarting; it takes the build once it is back".into()));
    }
    let build = crate::setup::update::build_for_this_machine(meta).map_err(|why| (named, why))?;
    if build == crate::build_label::LABEL {
        return Ok(None);
    }
    let fail = |why: String| (build.clone(), why);
    // **Never down to an older version**: whatever the gateway hands out, the version only goes up
    // (or stays, for another build of it)
    let theirs = crate::build_label::version_of_label(&build);
    if crate::setup::update::older(theirs, env!("CARGO_PKG_VERSION")) {
        return Err(fail(format!(
            "{build} is an older version than this machine's {}",
            env!("CARGO_PKG_VERSION")
        )));
    }
    let env: HashMap<String, String> = dir.load_env().unwrap_or_default().into_iter().collect();
    let (base, token) = crate::files::base_of(&env, &bridge::Access::load(dir))
        .ok_or_else(|| fail("cannot tell where the gateway is".into()))?;
    let target = crate::setup::update::running_binary().map_err(fail)?;
    // Next to the target, so the rename stays on one filesystem
    let new = target.with_file_name("agentgw.new");
    LogCtx::default().info(
        "bridge",
        &format!("update: {} → {build} (from the gateway)", crate::build_label::LABEL),
    );
    if let Err(why) = crate::files::download(&base, &token, id, &new).await {
        let _ = std::fs::remove_file(&new);
        return Err(fail(format!("download failed: {why}")));
    }
    let (sum, b) = (sha256.to_string(), build.clone());
    tokio::task::spawn_blocking(move || crate::setup::update::replace_with(&new, &sum, &b))
        .await
        .map_err(|e| fail(e.to_string()))?
        .map_err(fail)?;
    Ok(Some(build))
}

/// What this machine runs, as it tells the gateway: the version, the build, and what it runs on.
fn version_frame() -> crate::bridge::gateway::link::LinkFrame {
    crate::bridge::gateway::link::LinkFrame::MachineVersion {
        version: env!("CARGO_PKG_VERSION").to_string(),
        build: crate::build_label::LABEL.to_string(),
        triple: crate::setup::update::this_triple().unwrap_or_default().to_string(),
        asks: true,
        schedules: true,
        up_secs: Some(PROCESS_START.get_or_init(std::time::Instant::now).elapsed().as_secs()),
    }
}

/// When this process started (set first thing in `Bridge::run`), for [`version_frame`]'s `up_secs`.
static PROCESS_START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// How often the async runtime proves it is still running, and how long without that proof the process
/// takes as hung.
const LIVENESS_BEAT: std::time::Duration = std::time::Duration::from_secs(5);
const LIVENESS_LIMIT: std::time::Duration = std::time::Duration::from_secs(90);

/// **A hung process ends itself, so the service brings a new one up.** A task stuck for good on a lock
/// can stop the whole runtime: no socket is read, no timer fires, nothing is logged, and the process
/// stays up looking healthy to its supervisor. Three machines sat like that for 20 minutes
/// (2026-12-06) until each was restarted by hand. A task on the runtime marks the time every few
/// seconds; a plain thread outside it checks the mark and exits the process when it is stale. The
/// agents live on in tmux and the next process picks them up, as on any restart.
fn watch_liveness() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST_BEAT_MS: AtomicU64 = AtomicU64::new(0);
    fn now_ms() -> u64 {
        PROCESS_START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
    }
    LAST_BEAT_MS.store(now_ms(), Ordering::SeqCst);
    tokio::spawn(async {
        let mut tick = tokio::time::interval(LIVENESS_BEAT);
        loop {
            tick.tick().await;
            LAST_BEAT_MS.store(now_ms(), Ordering::SeqCst);
        }
    });
    let spawned = std::thread::Builder::new().name("liveness".into()).spawn(|| loop {
        std::thread::sleep(LIVENESS_BEAT);
        let quiet = now_ms().saturating_sub(LAST_BEAT_MS.load(Ordering::SeqCst));
        if hung(quiet) {
            LogCtx::default().error(
                "bridge",
                &format!("the runtime has not run for {}s — exiting so the service starts a new process", quiet / 1000),
            );
            std::process::exit(70);
        }
    });
    if let Err(e) = spawned {
        LogCtx::default().error("bridge", &format!("could not start the liveness watch: {e}"));
    }
}

/// Whether `quiet_ms` without a beat means the runtime is hung.
fn hung(quiet_ms: u64) -> bool {
    quiet_ms >= LIVENESS_LIMIT.as_millis() as u64
}

/// **Who handles which channel is the gateway's record.** A machine that was the gateway once keeps its
/// old assignments in access.json, and then names the wrong machine for a channel it now handles itself.
/// Dropped at start-up; a route left with nothing in it goes too.
fn drop_gateway_records(dir: &crate::state_dir::StateDir) {
    let mut access = bridge::Access::load(dir);
    let before = access.routes.len();
    let mut changed = false;
    for route in access.routes.values_mut() {
        changed |= route.bridge.take().is_some();
    }
    access.routes.retain(|_, r| {
        r.repo_path.is_some() || r.label.is_some() || r.warm.is_some() || r.allowed_tools.is_some() || !r.extra.is_empty()
    });
    changed |= access.routes.len() != before;
    if !changed {
        return;
    }
    match access.save(dir) {
        Ok(()) => LogCtx::default().info(
            "bridge",
            &format!(
                "dropped the gateway's own records from access.json ({before} → {} channel(s) kept)",
                access.routes.len()
            ),
        ),
        Err(e) => LogCtx::default().error("bridge", &format!("could not save access.json: {e}")),
    }
}

/// How many conversations run in each channel on this machine, for the gateway's list
/// (`accounts::live_counts`). **One window listing for all of them**: asking per conversation ran
/// `tmux list-windows` once for each of the 1000+ the book holds.
fn live_here(dir: &crate::state_dir::StateDir, agent: Option<&crate::agent::AgentRef>) -> serde_json::Value {
    let threads = bridge::Threads::load(dir);
    let names: std::collections::HashSet<String> =
        agent.map(|a| a.windows().into_iter().map(|w| w.name).collect()).unwrap_or_default();
    let alive = |sid: &str| names.contains(&crate::agent::SessionId::from(sid.to_string()).window_name());
    crate::bridge::gateway::accounts::live_counts(&threads, &alive)
}

/// Tell the gateway how the threads here stand each time that changes, so that the bot's Home shows it.
pub(crate) async fn tell_threads(
    dir: crate::state_dir::StateDir,
    agent: crate::agent::AgentRef,
    activity: crate::bridge::activity::ActivityRef,
    up: mpsc::UnboundedSender<crate::bridge::gateway::link::LinkFrame>,
) {
    /// How soon a change is noticed.
    const LOOK: std::time::Duration = std::time::Duration::from_millis(500);
    /// Read anyway after this many looks: an agent's window that went away changes nothing on record.
    const READ_ANYWAY: u32 = 60;
    let file = dir.join("threads.json");
    let (mut seen, mut told, mut looks) = (None, None, 0);
    loop {
        tokio::time::sleep(LOOK).await;
        let standings = activity.lock().map(|b| b.standings()).unwrap_or_default();
        let now = (std::fs::metadata(&file).ok().and_then(|m| m.modified().ok()), standings);
        looks += 1;
        if seen == Some(now) && looks < READ_ANYWAY {
            continue;
        }
        (seen, looks) = (Some(now), 0);
        let (d, a, book) = (dir.clone(), agent.clone(), activity.clone());
        let Ok(threads) = tokio::task::spawn_blocking(move || threads_here(&d, Some(&a), &book, crate::clock::now_ms())).await else { continue };
        if told.as_ref() == Some(&threads) {
            continue;
        }
        if up.send(crate::bridge::gateway::link::LinkFrame::ThreadsNow { threads: threads.clone() }).is_err() {
            return;
        }
        told = Some(threads);
    }
}

/// How every thread this machine runs stands, for the bot's Home (`gateway::home::Row`).
pub(crate) fn threads_here(
    dir: &crate::state_dir::StateDir,
    agent: Option<&crate::agent::AgentRef>,
    activity: &crate::bridge::activity::ActivityRef,
    now: u64,
) -> serde_json::Value {
    let threads = bridge::Threads::load(dir);
    // Asked before the windows are listed: a tmux that does not answer is not a set of dead agents
    let names: Option<std::collections::HashSet<String>> = agent.and_then(|a| {
        let names = a.windows().into_iter().map(|w| w.name).collect();
        a.windows_known().then_some(names)
    });
    let Ok(book) = activity.lock() else { return serde_json::json!({"rows": []}) };
    let mut rows: Vec<crate::bridge::gateway::home::Row> = threads
        .entries
        .iter()
        // A row that is only the gateway's note of who has the thread carries no agent of ours
        .filter(|(_, e)| e.agent_id.is_some())
        // A scheduled run that posted nothing has no Slack thread to open
        .filter(|(_, e)| !e.channel_id.as_deref().is_some_and(crate::chat::is_quiet))
        .filter_map(|(ts, e)| {
            let key = ThreadKey::new(e.channel_id.as_deref()?, ts);
            let alive = e.agent_id.as_deref().zip(names.as_ref()).is_none_or(|(sid, names)| {
                names.contains(&crate::agent::SessionId::from(sid.to_string()).window_name())
            });
            let (state, since) = book.standing(&key, alive, e.dialog_prompt.is_some(), now);
            let mark = book.marks.get(&key);
            let written = |ts: &str| Some(crate::bridge::gateway::board::ts_ms(ts));
            // `done` and `exit` are a person's words too, and those of them that ended the thread have no post on record
            let talked = [written(ts), e.last_ts.as_deref().and_then(written), book.marks.talked_at(&key), mark.done, mark.ended, e.dialog_prompt.as_ref().and_then(|d| d.posted_ms)];
            Some(crate::bridge::gateway::home::Row {
                channel: e.channel_id.clone()?,
                ts: ts.clone(),
                title: e.title.clone().or_else(|| e.topic.clone()).or_else(|| e.last_text.clone()).unwrap_or_default(),
                last_ts: e.last_ts.clone(),
                state,
                asked_by: e.asked_from.as_ref().map(|a| (a.channel.clone(), a.thread_ts.clone())),
                by_run: e.opened_by_run.is_some(),
                asked: mark.asked,
                still: state == crate::bridge::gateway::home::State::Working && book.still(&key, now),
                since: since.unwrap_or_else(|| crate::bridge::gateway::board::ts_ms(e.last_ts.as_deref().unwrap_or(ts))),
                talked: talked.into_iter().flatten().max(),
            })
        })
        .collect();
    for (key, kept) in book.marks.kept() {
        let (channel, ts) = key.split();
        let Some(ts) = ts.filter(|ts| !threads.entries.contains_key(ts)) else { continue };
        let (state, Some(since)) = book.standing(&key, false, false, now) else { continue };
        rows.push(crate::bridge::gateway::home::Row { channel, ts, title: kept.title.clone(), last_ts: None, state, asked_by: kept.asked_by.clone(), by_run: false, asked: None, still: false, since, talked: book.marks.talked_at(&key).max(Some(since)) });
    }
    serde_json::json!({"rows": rows})
}

async fn pump_relay(item: machine::FromRelay, sinks: &RelaySinks) {
    let RelaySinks {
        msg_tx,
        click_tx,
        dir,
        reload,
        relink,
        up,
        machine,
        gateway_url,
        left,
        arriving,
        updated,
        asker,
        activity,
        agent,
    } = sinks;
    match item {
        machine::FromRelay::Event { name, event } => {
            if let Some(msg) = slack::inbound_from_relay(&name, &event)
                && msg_tx.send(msg).await.is_err()
            {
                return;
            }
        }
        machine::FromRelay::Action { action, body } => {
            if let Some(click) = slack::perm_click_from_relay(&action, &body)
                && click_tx.send(click).await.is_err()
            {
                return;
            }
        }
        // Comes with every handshake. Apply the home Relay holds to our current value
        // (a machine that missed a `set-home` catches up on reconnect)
        machine::FromRelay::Ready { home, quiet_updates, owner, system_prompt, output_style, .. } => {
            set_quiet_updates(quiet_updates);
            crate::system_prompt::adopt(dir, system_prompt);
            crate::output_style::adopt(dir, output_style);
            if adopt_owner(dir, owner) | adopt_home(dir, home) {
                let _ = reload.send(()).await;
            }
            // The gateway may have restarted without our folders; say where we work
            report_folders(dir, up, machine, Some(gateway_url));
            // It runs scheduled tasks' check programs (after its version, which clears what it said before)
            let _ = up.send(crate::bridge::gateway::link::LinkFrame::ChecksCapable {});
            // **The first one at start-up doesn't come through here** (the wait loop before construction eats it). Only
            // reconnects get here, so post online each time
            let _ = relink.send(()).await;
        }
        // The gateway's Owner: sent when a channel is put on this machine, and to every machine when the
        // Owner changes (`channel` is empty then). A machine never decides one itself
        // The gateway's text changed while we stayed linked: agents started from now on take it
        machine::FromRelay::SystemPrompt { text } => crate::system_prompt::adopt(dir, text),
        machine::FromRelay::OutputStyle { text } => crate::output_style::adopt(dir, text),
        machine::FromRelay::Linked { owner_user_id, .. } => {
            if adopt_owner(dir, Some(owner_user_id)) {
                let _ = reload.send(()).await;
            }
        }
        // The gateway decided where notices go. Every machine writes to the same place
        machine::FromRelay::Home { channel } => {
            if adopt_home(dir, Some(channel)) {
                let _ = reload.send(()).await;
            }
        }
        // This thread belongs to another machine now. **Tear the agent down and drop the row** —
        // left alone it would answer the thread from here as well, two agents over one conversation
        machine::FromRelay::ThreadLeft {
            channel,
            thread_ts,
            to,
            path,
        } => {
            let _ = left.send((channel, thread_ts, to, path)).await;
        }
        // Slack says the channel is gone. **Its folder goes first** — the handshake replays every folder
        // this machine has, and a row left here would hand the channel back to the gateway on the next
        // one. On the gateway the fleet has already dropped the row from the same file, so there is
        // nothing to save. Then the threads: an empty `thread_ts` asks the main loop for all of them
        machine::FromRelay::ChannelGone { channel } => {
            let mut access = bridge::Access::load(dir);
            if access.routes.remove(&channel).is_some() {
                match access.save(dir) {
                    Ok(()) => {
                        let _ = reload.send(()).await;
                    }
                    Err(e) => LogCtx::default().error("bridge", &format!("could not save access.json: {e}")),
                }
            }
            LogCtx::default().info("bridge", &format!("channel {channel} is gone from Slack — forgetting it"));
            let _ = left.send((channel, String::new(), String::new(), String::new())).await;
        }
        // A conversation arriving from the machine that had this thread. Kept aside until the last
        // slice lands — see `Bridge::take_thread_chunk`
        machine::FromRelay::ThreadChunk {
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
        } => {
            let _ = arriving
                .send(ArrivingThread {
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
                })
                .await;
        }
        // `pwd <this machine>:<path>`. Only this machine can see its folders, so the gateway waits for this
        // answer before handing the channel over — a folder that isn't there changes nothing
        machine::FromRelay::SetProject {
            channel,
            thread_ts,
            path,
            thread_only,
            create,
        } => {
            let abs = bridge::absolute_project_path(&path, &Host::home());
            let folder = bridge::ensure_folder(&abs, machine, create);
            // Not offered again once the Owner said yes: then it's a real failure, and says why
            let missing = (folder.is_err() && !create).then(|| abs.clone());
            let result = if let Err(why) = folder {
                Err(why)
            } else if thread_only {
                // One thread is moving here, not the channel. **Leave the channel's folder alone** —
                // it decides where this channel's *other* threads start, and they are not moving
                Ok(abs)
            } else {
                let op = bridge::AccessOp::SetRepo {
                    channel: channel.clone(),
                    path: abs.clone(),
                };
                match bridge::Access::load(dir).apply(op) {
                    Ok((next, ..)) => match next.save(dir) {
                        Ok(()) => {
                            let _ = reload.send(()).await;
                            Ok(abs)
                        }
                        Err(e) => Err(crate::t!(
                            "Could not save the setting on this machine: {e}",
                            "このマシンで設定を保存できませんでした: {e}"
                        )),
                    },
                    Err(e) => Err(e),
                }
            };
            LogCtx::default().info(
                "bridge",
                &format!("remote link: project for {channel} — {result:?}"),
            );
            let _ = up.send(crate::bridge::gateway::link::LinkFrame::ProjectSet {
                channel,
                thread_ts,
                result,
                thread_only,
                missing,
                created: create,
            });
        }
        // Asks between channels. Wired up in the steps that use them
        machine::FromRelay::AskAnswer { req_id, result } => match asker {
            Some(a) => a.answer(&req_id, result),
            None => LogCtx::default().debug("bridge", &format!("ask answer {req_id}: nobody waiting")),
        },
        // From an agent in another channel: into the same inbox as Slack's messages
        machine::FromRelay::AgentMessage(d) => {
            if msg_tx.send(d.into()).await.is_err() {
                return;
            }
        }
        // The gateway asks for a channel's project notes (`list_channels`): only this machine sees the folder
        machine::FromRelay::ReadProject { req_id, channel } => {
            let (folder, _) = bridge::Access::load(dir).repo_path(&channel, &Host::home());
            let text = crate::bridge::asks::read_project(std::path::Path::new(&folder));
            let _ = up.send(crate::bridge::gateway::link::LinkFrame::ProjectRead { req_id, text });
        }
        // An answer to a permission prompt the gateway holds: into the main loop with the button
        // presses, under an action no Slack button carries (`perm_click_from_relay` refuses it)
        machine::FromRelay::PermDecision { req_id, conf_id, channel, thread_ts, allow, lead, by, reason, pick } => {
            let click = slack::PermClick {
                req_id: conf_id,
                action: if allow { slack::GW_ALLOW } else { slack::GW_DENY }.to_string(),
                by,
                state: serde_json::json!({"req_id": req_id, "lead": lead, "reason": reason, "channel": channel, "thread_ts": thread_ts, "pick": pick}),
                value: String::new(),
                message_ts: String::new(),
            };
            if click_tx.send(click).await.is_err() {
                return;
            }
        }
        // `schedule_runs`: the gateway asks for an excerpt of a scheduled run's conversation record
        machine::FromRelay::ReadTranscript { req_id, session_id } => {
            let activity = match crate::agent::claude::transcript_excerpt(&session_id) {
                Ok(v) => v,
                Err(e) => serde_json::json!({"error": e}),
            };
            let _ = up.send(crate::bridge::gateway::link::LinkFrame::ActivityRead { req_id, activity });
        }
        // A scheduled task's check program: run apart, so a slow program holds up nothing else
        machine::FromRelay::RunCheck { req_id, folder, command, timeout_seconds } => {
            let up = up.clone();
            tokio::spawn(async move {
                let raw = crate::bridge::check_run::run(&folder, &command, timeout_seconds).await;
                let activity = serde_json::to_value(&raw).unwrap_or_default();
                let _ = up.send(crate::bridge::gateway::link::LinkFrame::ActivityRead { req_id, activity });
            });
        }
        // The list of which account each channel uses: the gateway asks what runs here
        // The bot's Home: the gateway asks how every thread here stands
        machine::FromRelay::ReadThreads { req_id } => {
            let (up, dir, agent, activity) = (up.clone(), dir.clone(), agent.clone(), activity.clone());
            tokio::task::spawn_blocking(move || {
                let activity = threads_here(&dir, agent.as_ref(), &activity, crate::clock::now_ms());
                let _ = up.send(crate::bridge::gateway::link::LinkFrame::ActivityRead { req_id, activity });
            });
        }
        machine::FromRelay::ReadLive { req_id } => {
            let activity = live_here(dir, agent.as_ref());
            let _ = up.send(crate::bridge::gateway::link::LinkFrame::ActivityRead { req_id, activity });
        }
        // `thread_activity`: the gateway asks what one of this machine's threads is doing
        machine::FromRelay::ReadActivity { req_id, channel, thread_ts } => {
            let key = crate::chat::ThreadKey::new(&channel, &thread_ts);
            let sid = bridge::Threads::load(dir)
                .get(&thread_ts)
                .filter(|e| e.channel_id.as_deref().is_none_or(|c| c == channel))
                .and_then(|e| e.agent_id.clone());
            let has_agent = sid.is_some();
            // **A busy agent's window is checked, not assumed**: a crashed agent sends no more hooks,
            // so the book alone kept answering "running" long after it was gone
            let alive = || match (&agent, &sid) {
                (Some(agent), Some(sid)) => {
                    let name = crate::agent::SessionId::from(sid.clone()).window_name();
                    // Not found while tmux is not answering is not gone
                    agent.pid_of(None, &name).is_some() || !agent.windows_known()
                }
                _ => true,
            };
            let now = crate::clock::now_ms();
            let activity = match activity.lock() {
                Ok(book) => book.snapshot_checked(&key, has_agent, alive, now),
                Err(_) => serde_json::json!({"state": "unknown", "summary": "could not read this machine's record"}),
            };
            let _ = up.send(crate::bridge::gateway::link::LinkFrame::ActivityRead { req_id, activity });
        }
        // Getting here means the link has been given up. **Don't touch the agents** — running ones
        // keep running. New Slack messages just stop coming until a person fixes the config and restarts
        machine::FromRelay::Fatal(f) => {
            LogCtx::default().error("bridge", &format!("remote link: {} — no new messages will arrive (running workers keep going)", f.message()));
            if f == machine::Fatal::WrongVersion && machine::update_after_refusal().await {
                let _ = updated.send("update after the gateway refused this version".into()).await;
            }
        }
        // The gateway's `update`: replace this binary, then restart into it. **Off this task** — the
        // download takes a while, and Slack events keep flowing meanwhile
        machine::FromRelay::Update { version, build } => {
            let (up, updated, dir) = (up.clone(), updated.clone(), dir.clone());
            tokio::spawn(async move {
                let me = env!("CARGO_PKG_VERSION");
                // Already there (a repeated ask): say so, and the gateway counts it done. **By the
                // label when the release says one** — a local build of the same version is not there
                let here = if build.is_empty() {
                    crate::setup::update::version_of(&version) == me
                } else {
                    build == crate::build_label::LABEL
                };
                if here {
                    let _ = up.send(version_frame());
                    let _ = up.send(crate::bridge::gateway::link::LinkFrame::ChecksCapable {});
                    return;
                }
                let tag = crate::setup::update::tag_of(&version);
                LogCtx::default().info("bridge", &format!("update: {me} → {tag}"));
                match crate::setup::update::self_replace(&tag, &build).await {
                    Ok(()) => {
                        // A release that says no build cannot be told apart once it runs: no trial
                        if !build.is_empty() {
                            crate::setup::update::begin_trial(&dir, &build);
                        }
                        let _ = updated.send(format!("update to {tag}")).await;
                    }
                    Err(why) => {
                        LogCtx::default().error("bridge", &format!("update to {tag} failed: {why}"));
                        let _ = up.send(crate::bridge::gateway::link::LinkFrame::UpdateFailed {
                            version,
                            why,
                        });
                    }
                }
            });
        }
        // The gateway's `rename-machine`: it has already pointed its records at the new name. Write it
        // down and restart into it — the name is read once, at start-up. Agents keep running
        // A file waiting at the gateway. **Off this task**: fetching, hashing and running the new
        // binary take a while, and Slack events keep flowing meanwhile. The gateway's own builds
        // come this way too (`send_frame` to itself)
        machine::FromRelay::FileReady {
            id,
            from,
            kind,
            meta,
            sha256,
            ..
        } => {
            let (up, updated, dir) = (up.clone(), updated.clone(), dir.clone());
            tokio::spawn(async move {
                if kind != crate::files::BUILD {
                    LogCtx::default().info(
                        "bridge",
                        &format!("files: {id} from {from} is a {kind:?}, which this machine does not take"),
                    );
                    return;
                }
                match take_build(&dir, &id, &meta, &sha256).await {
                    Ok(Some(build)) => {
                        crate::setup::update::begin_trial(&dir, &build);
                        let _ = updated.send(format!("update to {build} (from {from})")).await;
                    }
                    // Already on it: say so, and the gateway counts it done
                    Ok(None) => {
                        let _ = up.send(version_frame());
                        let _ = up.send(crate::bridge::gateway::link::LinkFrame::ChecksCapable {});
                    }
                    Err((build, why)) => {
                        LogCtx::default().error("bridge", &format!("update to {build} failed: {why}"));
                        let _ = up.send(crate::bridge::gateway::link::LinkFrame::UpdateFailed {
                            version: build,
                            why,
                        });
                    }
                }
            });
        }
        machine::FromRelay::Rename { to } => match take_new_name(dir, &to) {
            Ok(()) => {
                LogCtx::default().info("bridge", &format!("rename: this machine is {to} now"));
                let _ = updated.send(format!("rename to {to}")).await;
            }
            Err(why) => {
                LogCtx::default().error("bridge", &format!("rename to {to} failed: {why}"));
                let _ = up.send(crate::bridge::gateway::link::LinkFrame::RenameFailed { why });
            }
        },
    }
}

/// Write this machine's new name into `.env`, leaving every other line as it was.
fn take_new_name(dir: &crate::state_dir::StateDir, to: &str) -> Result<(), String> {
    if !crate::bridge::state::is_machine_name(to) {
        return Err(format!("`{to}` is not a machine name"));
    }
    let path = dir.join(".env");
    let before = std::fs::read_to_string(&path).map_err(|e| format!("could not read .env: {e}"))?;
    let after = crate::state_dir::set_env_keys(&before, &[("AGENTGW_BRIDGE_ID", to.to_string())]);
    crate::state_dir::write_atomic_mode(&path, &after, Some(0o600)).map_err(|e| format!("could not write .env: {e}"))
}


// ── The `restart` progress checklist ────────────────────
// Posted **once** in the Owner's thread and edited in place as the restart advances.
// The constraint shaping it: a restart spans two Bridge processes. The old one advances the first few steps and
// goes down (there are a few seconds with nothing connected to Slack, and launchd restarts it with the latest code),
// then the **successor** finishes the rest (it learns which message to edit from the restart marker). So
// both draw the same fixed checklist from one value, "how far it got" — the display doesn't jump.
//
// **Deliberate difference**: the version notes (`stop Bridge (vX)` / `…back (vX)`) are dropped —
// this implementation has no version-reporting machinery at all.

/// A restart phase. `Done`/`Failed` are terminal, not lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartPhase {
    /// Accepted the Owner's restart (the first post)
    Received,
    /// The **old** Bridge stops (launchd starts it again)
    Switching,
    /// The **successor** Bridge reconnected to Slack
    Online,
    /// Restart complete (all lines done)
    Done,
    /// Restart aborted (the line in progress becomes failed)
    Failed,
}

impl RestartPhase {
    /// The wording of one checklist line.
    fn step_label(self) -> String {
        match self {
            RestartPhase::Received => crate::t!("Restart requested", "再起動を受け付けました"),
            RestartPhase::Switching => crate::t!("Stopping agentgw", "agentgw を止めています"),
            RestartPhase::Online => crate::t!("agentgw is back online", "agentgw がオンラインに戻りました"),
            RestartPhase::Done | RestartPhase::Failed => String::new(),
        }
    }

    /// Draws the whole checklist at a given progress point:
    ///   - lines up to `completed_through` → `•` (done)
    ///   - the next line → `◌ …` (in progress), or `💥` if there's a `failed_reason`
    ///   - after that → `◌` (not started)
    ///   - when done, `✅ restart complete` at the end; on failure `💥 restart failed — <reason>`
    ///
    /// `RestartPhase::Done` makes every line done; `Failed` makes **the first line** failed.
    pub fn render(&self, failed_reason: Option<&str>) -> String {
        let completed_through = *self;
        let failed = completed_through == RestartPhase::Failed || failed_reason.is_some();
        // The **number** of done lines. A mid-way failure is expressed as "the last done phase + failed_reason"
        // (the line after it becomes 💥); `Failed` itself is the degenerate case of failing before doing anything.
        let done_count = match completed_through {
            RestartPhase::Done => RESTART_STEPS.len(),
            RestartPhase::Failed => 0,
            p => RESTART_STEPS
                .iter()
                .position(|k| *k == p)
                .map_or(0, |i| i + 1),
        };
        let active = (completed_through != RestartPhase::Done).then_some(done_count);

        // One line is `<glyph> <label>` — no indent
        let mut lines: Vec<String> = RESTART_STEPS
            .iter()
            .enumerate()
            .map(|(i, step)| {
                let label = step.step_label();
                if i < done_count {
                    format!("• {label}")
                } else if active == Some(i) {
                    if failed {
                        format!("💥 {label}")
                    } else {
                        format!("◌ {label}…")
                    }
                } else {
                    format!("◌ {label}")
                }
            })
            .collect();
        if completed_through == RestartPhase::Done {
            lines.push(crate::t!("✅ Restart complete", "✅ 再起動が完了しました"));
        } else if failed {
            let why = failed_reason.map(|r| format!(" — {r}")).unwrap_or_default();
            lines.push(crate::t!("💥 Restart failed{why}", "💥 再起動に失敗しました{why}"));
        }
        lines.join("\n")
    }
}

/// The fixed set of lines, in order. `completed_through` points to **the last fully done line**,
/// and the one after it is in progress. Both Bridges share this table, so the message doesn't jump.
/// "Update the Bridge" and "Resume interrupted threads" from the original table are **left out**:
/// Rust is a single binary with no update feature (replacing it is the install script's job) and no auto-resume,
/// so both were decoration that went "done without doing anything" every time.
const RESTART_STEPS: [RestartPhase; 3] = [
    RestartPhase::Received,
    RestartPhase::Switching,
    RestartPhase::Online,
];

/// The summary attached to the start-up notice in home.
fn startup_notice(pools: &[String], pending_count: u32) -> String {
    let n = pools.len();
    let mut lines = vec![crate::t!("• Started {n} warm agent(s)", "• 待機用のエージェントを {n} 個起動")];
    lines.extend(pools.iter().map(|cwd| format!("  • {cwd}")));
    if pending_count > 0 {
        lines.push(crate::t!(
            "• Resumed {pending_count} unfinished thread(s)",
            "• 途中だったスレッドを {pending_count} 件再開"
        ));
    }
    lines.join("\n")
}

/// The start-up notice in home.
fn online_notice(label: &str, version: &str, pools: &[String], pending_count: u32) -> String {
    let summary = startup_notice(pools, pending_count);
    crate::t!(
        "🟢 *agentgw on {label}* is online - v{version}\n{summary}",
        "🟢 *{label} の agentgw* が動き始めました - v{version}\n{summary}"
    )
}

/// The `.env` key that says how an `update` is told in home: `quiet` (the default) or `verbose`.
pub const UPDATE_NOTICES_KEY: &str = "AGENTGW_UPDATE_NOTICES";

/// Whether an `update` is told in its one progress message alone. Anything but `verbose` is quiet.
pub fn quiet_updates_of(value: Option<&str>) -> bool {
    !value.is_some_and(|v| v.trim().eq_ignore_ascii_case("verbose"))
}

/// The gateway's choice, in this process: the gateway reads it from its `.env`, a machine takes it
/// from each handshake (`LinkFrame::Ready`).
static QUIET_UPDATES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn quiet_updates() -> bool {
    QUIET_UPDATES.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn set_quiet_updates(quiet: bool) {
    QUIET_UPDATES.store(quiet, std::sync::atomic::Ordering::Relaxed);
}

/// A restart into a binary an `update` put in place (both the release and the local way say
/// `update to …`). The one after the gateway refused an old version is not part of a rollout.
fn is_update_restart(source: &str) -> bool {
    source.starts_with("update to ")
}

/// The note a process going down for an `update` leaves, so its successor starts without a notice.
const QUIET_START_FILE: &str = "quiet-start";
/// A note older than this is not from the restart that just happened (the process stopped some
/// other way in between), so it is not obeyed.
const QUIET_START_MAX_AGE_MS: u64 = 10 * 60 * 1000;

fn write_quiet_start(dir: &crate::state_dir::StateDir, now_ms: u64) -> std::io::Result<()> {
    dir.write_atomic(QUIET_START_FILE, &now_ms.to_string())
}

/// Read and delete the note. True = start quietly.
fn take_quiet_start(dir: &crate::state_dir::StateDir, now_ms: u64) -> bool {
    let path = dir.join(QUIET_START_FILE);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return false;
    };
    let _ = std::fs::remove_file(&path);
    raw.trim()
        .parse::<u64>()
        .is_ok_and(|at| now_ms.saturating_sub(at) <= QUIET_START_MAX_AGE_MS)
}

/// When the process going down for a restart stopped taking posts (ms), so its successor can read
/// back from Slack what was posted after it.
const STEPPED_DOWN_FILE: &str = "stepped-down";

fn write_stepped_down(dir: &crate::state_dir::StateDir, now_ms: u64) -> std::io::Result<()> {
    dir.write_atomic(STEPPED_DOWN_FILE, &now_ms.to_string())
}

/// How long a process going down still takes the posts sent before it stopped taking posts: Slack
/// hands a post over a few hundred ms after it is sent.
/// How many times start-up asks Slack again who the bot is, 3s apart.
const AUTH_TEST_RETRIES: usize = 20;

const LAST_POSTS_WAIT: Duration = Duration::from_millis(1_000);

/// Whether a post (its Slack ts, seconds) was sent before `cut_ms`. Something without a readable ts
/// (not a post of its own) counts as before: it is taken here, as it always was.
fn posted_before(ts: &str, cut_ms: u64) -> bool {
    ts.parse::<f64>().map_or(true, |s| ((s * 1000.0) as u64) < cut_ms)
}

/// Read and delete the note. A note from long ago is not from the restart that just happened (the
/// process stopped some other way in between): nothing is read back for it.
fn take_stepped_down(dir: &crate::state_dir::StateDir, now_ms: u64) -> Option<u64> {
    let path = dir.join(STEPPED_DOWN_FILE);
    let raw = std::fs::read_to_string(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    raw.trim().parse::<u64>().ok().filter(|at| now_ms.saturating_sub(*at) <= QUIET_START_MAX_AGE_MS)
}

/// When the quiet-start note was left, without taking it (start-up takes it later).
fn peek_quiet_start(dir: &crate::state_dir::StateDir, now_ms: u64) -> Option<u64> {
    let raw = std::fs::read_to_string(dir.join(QUIET_START_FILE)).ok()?;
    raw.trim().parse::<u64>().ok().filter(|at| now_ms.saturating_sub(*at) <= QUIET_START_MAX_AGE_MS)
}

/// The stop notice in home. `reason` is the internal name for why it stopped, so turn it into human words before showing.
fn offline_notice(label: &str, version: &str, reason: &str) -> String {
    let why = if reason.starts_with("signal:") {
        crate::t!("stopped by the system", "システムに止められたため")
    } else {
        match reason {
            "restart" => crate::t!("restarting", "再起動のため"),
            "logout" => crate::t!("signed out", "サインアウトしたため"),
            other => other.to_string(),
        }
    };
    crate::t!(
        "🔴 *{label}* is going offline ({why}) — agentgw v{version}",
        "🔴 *{label}* がオフラインになります({why})— agentgw v{version}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A beat every 5 seconds: a few missed beats are a busy moment, 90 seconds without one is a hang.
    #[test]
    fn ninety_seconds_without_a_beat_is_a_hang() {
        assert!(!hung(0));
        assert!(!hung(30_000));
        assert!(!hung(89_999));
        assert!(hung(90_000));
        assert!(hung(20 * 60_000));
        assert!(LIVENESS_BEAT * 10 < LIVENESS_LIMIT);
    }

    /// `verbose` is the one word that turns the per-machine notices back on; anything else is quiet.
    #[test]
    fn update_notices_are_quiet_unless_verbose() {
        assert!(quiet_updates_of(None));
        assert!(quiet_updates_of(Some("quiet")));
        assert!(quiet_updates_of(Some("anything")));
        assert!(!quiet_updates_of(Some("verbose")));
        assert!(!quiet_updates_of(Some(" Verbose ")));
    }

    /// Both ways an `update` restarts say `update to`; the restart after a refused version is not a rollout's.
    #[test]
    fn only_a_rollouts_restart_counts_as_an_update() {
        assert!(is_update_restart("update to v0.76.0"));
        assert!(is_update_restart("update to 0.76.0+abc1234 (from dock)"));
        assert!(!is_update_restart("update after the gateway refused this version"));
        assert!(!is_update_restart("SIGUSR1"));
        assert!(!is_update_restart("slack restart command"));
    }

    /// The note of when the old process stopped taking posts is read once, and a stale one is not used.
    #[test]
    fn the_stepped_down_note_is_taken_once_and_only_when_fresh() {
        let dir = crate::state_dir::StateDir::at(std::env::temp_dir().join(format!("agentgw-stepped-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(dir.path());
        std::fs::create_dir_all(dir.path()).unwrap();
        assert_eq!(take_stepped_down(&dir, 1_000), None, "no note: nothing to read back");
        write_stepped_down(&dir, 1_000).unwrap();
        assert_eq!(take_stepped_down(&dir, 3_000), Some(1_000));
        assert_eq!(take_stepped_down(&dir, 3_000), None, "taken once");
        write_stepped_down(&dir, 1_000).unwrap();
        assert_eq!(take_stepped_down(&dir, 1_000 + QUIET_START_MAX_AGE_MS + 1), None, "too old");
        write_quiet_start(&dir, 2_000).unwrap();
        assert_eq!(peek_quiet_start(&dir, 3_000), Some(2_000), "an older predecessor's note stands in");
        assert!(take_quiet_start(&dir, 3_000), "and is still there for start-up to take");
    }

    /// The quiet-start note is read once, and a stale one is not obeyed.
    #[test]
    fn the_quiet_start_note_is_taken_once_and_only_when_fresh() {
        let dir = crate::state_dir::StateDir::at(
            std::env::temp_dir().join(format!("sc-quietstart-{}", std::process::id())),
        );
        let _ = std::fs::remove_dir_all(dir.path());
        std::fs::create_dir_all(dir.path()).unwrap();
        assert!(!take_quiet_start(&dir, 1_000), "no note, a normal start");
        write_quiet_start(&dir, 1_000).unwrap();
        assert!(take_quiet_start(&dir, 5_000));
        assert!(!take_quiet_start(&dir, 5_000), "taken once");
        write_quiet_start(&dir, 1_000).unwrap();
        assert!(!take_quiet_start(&dir, 1_000 + QUIET_START_MAX_AGE_MS + 1), "too old");
        assert!(!dir.join(QUIET_START_FILE).exists(), "a stale note is removed too");
        let _ = std::fs::remove_dir_all(dir.path());
    }

    /// The stop notice names the machine as every other notice does, not the computer's host name.
    #[test]
    fn the_offline_notice_names_the_machine() {
        assert_eq!(
            offline_notice("nucbox", "0.76.0+abc", "restart"),
            "🔴 *nucbox* is going offline (restarting) — agentgw v0.76.0+abc"
        );
    }
    use crate::agent::HookEvent;
    use crate::agent::{Pid, WindowRow};
    use std::collections::HashSet;
    use crate::bridge::inbound::{ForeignReaction, dedup_key, foreign_reaction, is_own_reaction};

    /// If the deletion key collides with the delivery of the original message, the cancel **never** goes through
    /// (it failed 100% of the time on a real machine). Just check that each kind gets its own key.
    #[test]
    fn dedup_key_separates_a_deletion_from_the_message_it_removes() {
        let base = InboundMsg {
            channel: "C1".into(),
            channel_kind: crate::chat::ChannelKind::Channel,
            ts: "1.1".into(),
            thread_ts: None,
            user: Some("U1".into()),
            is_bot: false,
            bot_id: None,
            text: String::new(),
            files: Vec::new(),
            file_paths: Vec::new(),
            file_errors: Vec::new(),
            reaction: None,
            deleted_ts: None,
            edited: None,
            session_title: None,
            from_agent: None,
        };
        let deleted = InboundMsg {
            deleted_ts: Some("1.1".into()),
            ..base.clone()
        };
        assert_eq!(dedup_key(&base), "1.1");
        assert_ne!(dedup_key(&deleted), dedup_key(&base));

        // Drop only marks we added. Ones people add pass as before (otherwise stop's ✋ dies)
        let react = |by: &str| InboundMsg {
            user: Some(by.into()),
            reaction: Some(crate::chat::Reaction {
                emoji: "eyes".into(),
                item_ts: "1.1".into(),
                added: true,
            }),
            ..base.clone()
        };
        assert!(is_own_reaction(&react("UBOT"), Some("UBOT")));
        assert!(!is_own_reaction(&react("U1"), Some("UBOT")));
        // Right after start-up, before we know our own id, don't catch people's reactions
        assert!(!is_own_reaction(&react("UBOT"), None));
        assert!(!is_own_reaction(&base, Some("UBOT")), "本文は素通し");
    }

    /// A stop on a post we didn't write passes **only when the Owner put it on their own request**.
    #[test]
    fn only_the_owner_stopping_their_own_request_counts() {
        let r = |emoji: &str| crate::chat::Reaction {
            emoji: emoji.into(),
            item_ts: "1.1".into(),
            added: true,
        };
        let v = |emoji, reactor, author| foreign_reaction(&r(emoji), reactor, author, "UOWNER");
        assert_eq!(
            v("raised_hand", Some("UOWNER"), Some("UOWNER")),
            ForeignReaction::Stop,
            "Owner が自分の依頼に付けた"
        );
        assert_eq!(
            v("raised_hand", Some("UOWNER"), Some("U2")),
            ForeignReaction::Drop,
            "他人の投稿 — 誰の仕事を止めるか決まらない"
        );
        assert_eq!(
            v("raised_hand", Some("U2"), Some("U2")),
            ForeignReaction::Drop,
            "Owner ではない"
        );
        assert_eq!(
            v("thumbsup", Some("UOWNER"), Some("UOWNER")),
            ForeignReaction::Drop,
            "stop の絵文字ではない"
        );
        assert_eq!(
            foreign_reaction(&r("raised_hand"), Some("UOWNER"), Some("UOWNER"), ""),
            ForeignReaction::Drop,
            "Owner がまだ居ない"
        );
        // Removing it doesn't stop anything (`is_stop` is true only when added)
        let removed = crate::chat::Reaction {
            added: false,
            ..r("raised_hand")
        };
        assert_eq!(
            foreign_reaction(&removed, Some("UOWNER"), Some("UOWNER"), "UOWNER"),
            ForeignReaction::Drop,
            "外した"
        );
    }

    /// A machine told "you're in charge" by the gateway not only writes access.json but **also sends the reread signal**.
    /// Without it the running gate keeps an empty Owner and drops every later delivery as `no-owner`
    /// (2026-08-02 on a real machine. Dropped at the door, so even the fixing command couldn't get in; only a restart got out).
    /// A machine that used to be the gateway keeps its old assignments; they name the wrong machine for
    /// channels it now handles itself, so they go at start-up.
    #[test]
    fn a_machine_drops_the_gateways_records() {
        let dir = crate::state_dir::StateDir::at(
            std::env::temp_dir().join(format!("sc-dropgw-{}", std::process::id())),
        );
        let _ = std::fs::remove_dir_all(dir.path());
        std::fs::create_dir_all(dir.path()).unwrap();
        std::fs::write(
            dir.join("access.json"),
            r#"{"owner":"U1","routes":{"C_MINE":{"bridge":"build-box","repo_path":"/srv/app"},"C_THEIRS":{"bridge":"build-box"}}}"#,
        )
        .unwrap();

        drop_gateway_records(&dir);

        let access = bridge::Access::load(&dir);
        assert_eq!(access.routes.len(), 1, "a route with nothing left goes");
        let mine = &access.routes["C_MINE"];
        assert_eq!(mine.repo_path.as_deref(), Some("/srv/app"), "the folder stays");
        assert_eq!(mine.bridge, None, "who handles it is the gateway's record");
        let _ = std::fs::remove_dir_all(dir.path());
    }

    /// `pwd <this machine>:<path>`: a folder that's there is stored (absolute) and the answer goes up;
    /// one that isn't changes nothing and says why.
    #[tokio::test]
    async fn a_machine_checks_and_stores_the_project_it_is_given() {
        let base = std::env::temp_dir().join(format!("sc-setproject-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dir = crate::state_dir::StateDir::at(base.join("state"));
        std::fs::create_dir_all(base.join("proj")).unwrap();
        let (msg_tx, _msg_rx) = mpsc::channel(4);
        let (click_tx, _click_rx) = mpsc::channel(4);
        let (reload, mut reload_rx) = mpsc::channel(4);
        let (relink, _relink_rx) = mpsc::channel(4);
        let (up, mut up_rx) = mpsc::unbounded_channel();
        let sinks = RelaySinks { msg_tx, click_tx, dir: dir.clone(), reload, relink, up, machine: "desk".into(), gateway_url: String::new(), left: mpsc::channel(4).0, arriving: mpsc::channel(4).0, updated: mpsc::channel(4).0, asker: None, activity: Default::default(), agent: None };
        let ask = |path: &str| machine::FromRelay::SetProject {
            channel: "C1".into(),
            thread_ts: "1.1".into(),
            thread_only: false,
            create: false,
            path: path.into(),
        };
        let proj = base.join("proj").to_string_lossy().to_string();

        pump_relay(ask(&format!("{proj}/")), &sinks).await;
        let crate::bridge::gateway::link::LinkFrame::ProjectSet { result, .. } = up_rx.try_recv().unwrap() else {
            panic!("an answer goes up")
        };
        assert_eq!(result, Ok(proj.clone()));
        assert_eq!(bridge::Access::load(&dir).repo_path("C1", "/h").0, proj, "stored");
        assert_eq!(reload_rx.try_recv(), Ok(()), "the running Bridge rereads it");

        let missing = base.join("nope").to_string_lossy().to_string();
        pump_relay(ask(&missing), &sinks).await;
        let crate::bridge::gateway::link::LinkFrame::ProjectSet { result, .. } = up_rx.try_recv().unwrap() else {
            panic!("an answer goes up")
        };
        assert!(result.as_ref().is_err_and(|e| e.contains(&missing) && e.contains("*desk*")), "{result:?}");
        assert_eq!(bridge::Access::load(&dir).repo_path("C1", "/h").0, proj, "unchanged");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn being_put_in_charge_asks_the_running_bridge_to_reread_access() {
        let dir = crate::state_dir::StateDir::at(
            std::env::temp_dir().join(format!("sc-linked-{}", std::process::id())),
        );
        let _ = std::fs::remove_dir_all(dir.path());
        let (msg_tx, _msg_rx) = mpsc::channel(4);
        let (click_tx, _click_rx) = mpsc::channel(4);
        let (reload_tx, mut reload_rx) = mpsc::channel(4);
        let (relink_tx, _relink_rx) = mpsc::channel(4);

        let (up, _up_rx) = mpsc::unbounded_channel();
        let sinks = RelaySinks {
            msg_tx,
            click_tx,
            dir: dir.clone(),
            reload: reload_tx,
            relink: relink_tx,
            up,
            machine: "test-machine".into(),
            gateway_url: String::new(),
            left: mpsc::channel(4).0,
            arriving: mpsc::channel(4).0,
            updated: mpsc::channel(4).0,
            asker: None,
            activity: Default::default(),
            agent: None,
        };
        pump_relay(
            machine::FromRelay::Linked {
                owner_user_id: "U0OWNER".into(),
                channel: "C1".into(),
                thread_ts: "1.1".into(),
            },
            &sinks,
        )
        .await;

        assert_eq!(
            bridge::Access::load(&dir).owner,
            "U0OWNER",
            "ディスクに残る"
        );
        assert_eq!(reload_rx.try_recv(), Ok(()), "読み直しの合図が出る");
        let _ = std::fs::remove_dir_all(dir.path());
    }

    /// The home from the handshake stays on disk. **false for the same value** — sending the reread
    /// signal when nothing changed would make the gate reread access.json on every reconnect.
    #[test]
    fn a_home_from_the_handshake_is_kept_on_disk() {
        let dir = crate::state_dir::StateDir::at(
            std::env::temp_dir().join(format!("sc-adopt-home-{}", std::process::id())),
        );
        let _ = std::fs::remove_dir_all(dir.path());

        assert!(!adopt_home(&dir, None), "home が無い握手は何もしない");
        assert!(adopt_home(&dir, Some("C_HOME".into())), "初回は変わる");
        assert_eq!(
            bridge::Access::load(&dir).home_channel.as_deref(),
            Some("C_HOME"),
            "ディスクに残る"
        );
        assert!(
            !adopt_home(&dir, Some("C_HOME".into())),
            "同じ値なら変わらない"
        );
        let _ = std::fs::remove_dir_all(dir.path());
    }

    /// The 2026-08-03 accident itself: when the cleaner runs with an empty assignment table, **every running agent's
    /// window looks "ownerless" and gets closed**. A round with zero owners + agent windows is left untouched.
    #[test]
    fn the_sweeper_does_not_run_when_it_knows_no_owner_but_worker_windows_exist() {
        let row = |name: &str| WindowRow {
            id: "@1".into(),
            pid: Pid(1),
            command: "claude".into(),
            name: name.into(),
        };
        let none: HashSet<String> = HashSet::new();
        let some: HashSet<String> = ["S-1".to_string()].into_iter().collect();
        let worker = [row("w-S-1")];
        let human = [row("scratch")];

        assert!(
            !Bridge::safe_to_reap(&none, &worker),
            "持ち主ゼロ + 生きたワーカーの窓 = 記憶を失っている。閉じてはいけない"
        );
        assert!(
            Bridge::safe_to_reap(&some, &worker),
            "持ち主が1人でも居れば、いつもどおり掃除する"
        );
        assert!(
            Bridge::safe_to_reap(&none, &human),
            "ワーカーの窓が無いなら掃除しても何も起きない"
        );
    }

    // ── flows through Bridge, with fakes for Slack, the agent and the clock ──

    use crate::agent::fake::FakeAgent;
    use crate::clock::fake::FakeClock;
    use crate::chat::fake::FakeChat;

    /// A fresh state dir with only the owner in access.json.
    fn flow_deps(name: &str) -> (Deps, Arc<FakeChat>, Arc<FakeAgent>, Arc<FakeClock>) {
        let path = std::env::temp_dir().join(format!("agentgw-flow-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("access.json"), r#"{"owner":"U_OWNER"}"#).unwrap();
        let slack = Arc::new(FakeChat::in_channels(&[
            ("C_LAN", "hub-lan"),
            ("C_ADMIN", "claude-admin"),
            ("C_THEIRS", "build-box-lan"),
        ]));
        let agent = Arc::new(FakeAgent::default());
        let clock = FakeClock::at(1_782_000_000_000);
        let deps = Deps {
            slack: slack.clone(),
            agent: agent.clone(),
            clock: clock.clone(),
            dir: crate::state_dir::StateDir::at(path),
        };
        (deps, slack, agent, clock)
    }

    /// A restart keeps what each thread's agent was doing and its plan: an agent that stopped
    /// before it read `idle` ("never seen") afterwards, and finishing the last item of a plan
    /// (Claude Code deletes its own saved list then) reported a plan of that one item.
    #[tokio::test]
    async fn a_restart_keeps_the_activity_record_and_the_plans() {
        let (d, _slack, _agent, _clock) = flow_deps("books-restart");
        let path = d.dir.path().to_path_buf();
        let (mut b, _fx) = Bridge::for_test(d);
        let key = ThreadKey::new("C1", "1.1");
        b.on_turn_start(Some(&key), &LogCtx::default());
        b.note_activity(|a, now| a.report(&key, now));
        b.note_activity(|a, now| a.turn_end(&key, now));
        let none = serde_json::json!({});
        for (id, subject) in [(1, "A"), (2, "B"), (3, "C"), (4, "D")] {
            b.plans.apply(&key, "TaskCreate", &serde_json::json!({"subject": subject}), &serde_json::json!({"task": {"id": id.to_string()}}));
        }
        for id in ["1", "2", "3"] {
            b.plans.apply(&key, "TaskUpdate", &serde_json::json!({"taskId": id, "status": "completed"}), &none);
        }
        b.plans.take_report(&key);
        b.save_books();
        drop(b);

        let (d, _slack, _agent, _clock) = flow_deps("books-restart-unused");
        let d = Deps { dir: crate::state_dir::StateDir::at(path), ..d };
        let (mut b, _fx) = Bridge::for_test(d);
        let s = b.activity.lock().unwrap().snapshot(&key, true, b.deps.clock.now_ms());
        assert_eq!(s["state"], "turn_ended", "{s}");
        assert_eq!(s["replied_in_last_turn"], true);
        // The last item finished after the restart, with no saved list to read back
        b.plans.apply(&key, "TaskUpdate", &serde_json::json!({"taskId": "4", "status": "completed"}), &none);
        let r = b.plans.take_report(&key).unwrap();
        assert_eq!((r.done, r.total), (4, 4));
        assert_eq!(r.finished, vec!["D".to_string()]);
        assert_eq!(r.plan, "✓ 1. A\n✓ 2. B\n✓ 3. C\n✓ 4. D");
    }

    /// Tool hooks feed what `thread_activity` reads: the running tool, then the last one with the end
    /// of its output, secrets masked.
    #[tokio::test]
    async fn tool_hooks_feed_the_activity_record() {
        let (d, _slack, _agent, _clock) = flow_deps("activity-hooks");
        let (mut b, _fx) = Bridge::for_test(d);
        let key = ThreadKey::new("C1", "1.1");
        let input = serde_json::json!({"command": "SLACK_BOT_TOKEN=xoxb-123456789 cargo test"});
        b.on_progress(Some(&key), &serde_json::json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_use_id": "t1", "tool_input": input}));
        let s = b.activity.lock().unwrap().snapshot(&key, true, b.deps.clock.now_ms());
        assert_eq!(s["state"], "running_tool");
        assert_eq!(s["running"][0]["detail"], "SLACK_BOT_TOKEN=*** cargo test");
        b.on_progress(
            Some(&key),
            &serde_json::json!({"hook_event_name": "PostToolUse", "tool_name": "Bash", "tool_use_id": "t1", "tool_input": input,
                "tool_response": {"stdout": "test result: ok. 3 passed", "stderr": ""}}),
        );
        let s = b.activity.lock().unwrap().snapshot(&key, true, b.deps.clock.now_ms());
        assert_eq!(s["state"], "thinking");
        assert_eq!((s["last_tool"]["tool"].as_str(), s["last_tool"]["outcome"].as_str()), (Some("Bash"), Some("ok")));
        assert_eq!(s["last_tool"]["result"], "test result: ok. 3 passed");
    }

    /// A secret in a command or in what an edit wrote is masked on the thread's progress message:
    /// the running command, the folded row once it is done, and the edit's diff.
    #[tokio::test]
    async fn secrets_are_masked_on_the_progress_message() {
        let (d, _slack, _agent, clock) = flow_deps("sticky-redact");
        let (mut b, _fx) = Bridge::for_test(d);
        let key = ThreadKey::new("C1", "1.1");
        let shown = |b: &mut Bridge| -> String {
            let now = b.deps.clock.now_ms();
            b.sticky.take_dirty(now + 60_000).into_iter().map(|(_, _, body)| body.to_string()).collect()
        };
        let hook = |event: &str, tool: &str, id: &str, input: serde_json::Value| {
            serde_json::json!({"hook_event_name": event, "tool_name": tool, "tool_use_id": id, "tool_input": input,
                "tool_response": {"stdout": "", "stderr": ""}})
        };
        let cmd = serde_json::json!({"command": "SLACK_BOT_TOKEN=xoxb-fake-1234567890-abcdef curl -H 'Authorization: Bearer fakebearer123' x"});
        b.on_progress(Some(&key), &hook("PreToolUse", "Bash", "t1", cmd.clone()));
        let running = shown(&mut b);
        assert!(running.contains("SLACK_BOT_TOKEN=***") && running.contains("Bearer ***"), "{running}");
        assert!(!running.contains("1234567890-abcdef") && !running.contains("fakebearer123"), "{running}");
        b.sticky.set_posted(&key, "1782000000.000900");
        clock.advance(300_000);
        b.on_progress(Some(&key), &hook("PostToolUse", "Bash", "t1", cmd));
        let edit = serde_json::json!({"file_path": "/x/.env", "old_string": "A=1", "new_string": "A=1\nAPI_KEY=fakesecretvalue42"});
        b.on_progress(Some(&key), &hook("PreToolUse", "Edit", "t2", edit.clone()));
        b.on_progress(Some(&key), &hook("PostToolUse", "Edit", "t2", edit));
        let done = shown(&mut b);
        assert!(done.contains("SLACK_BOT_TOKEN=***"), "the folded row: {done}");
        assert!(done.contains("API_KEY=***"), "the diff: {done}");
        assert!(!done.contains("1234567890-abcdef") && !done.contains("fakesecretvalue42"), "{done}");
    }

    /// A call the auto mode classifier refuses gets no PostToolUse: its `PermissionDenied` ends it,
    /// or it would read as running until the turn ends (two calls side by side, one refused).
    #[tokio::test]
    async fn a_call_refused_by_the_classifier_is_not_left_running() {
        let (d, _slack, _agent, _clock) = flow_deps("activity-denied");
        let (mut b, _fx) = Bridge::for_test(d);
        let key = ThreadKey::new("C1", "1.1");
        let ask = serde_json::json!({"channel_id": "C2", "text": "go"});
        for id in ["t1", "t2"] {
            b.on_progress(Some(&key), &serde_json::json!({"hook_event_name": "PreToolUse", "tool_name": "mcp__agentgw__ask_channel", "tool_use_id": id, "tool_input": ask}));
        }
        b.on_progress(Some(&key), &serde_json::json!({"hook_event_name": "PostToolUse", "tool_name": "mcp__agentgw__ask_channel", "tool_use_id": "t1", "tool_input": ask, "tool_response": {}}));
        b.on_progress(
            Some(&key),
            &serde_json::json!({"hook_event_name": "PermissionDenied", "tool_name": "mcp__agentgw__ask_channel", "tool_use_id": "t2", "tool_input": ask, "reason": "[Undermining Oversight]"}),
        );
        let s = b.activity.lock().unwrap().snapshot(&key, true, b.deps.clock.now_ms());
        assert_eq!(s["state"], "thinking", "{s}");
        assert_eq!(s["running"].as_array().unwrap().len(), 0, "{s}");
        assert_eq!(s["last_tool"]["outcome"], "denied");
    }

    /// An agent whose window goes away in the middle of its work (it crashed, or the tmux server
    /// did) sends no more hooks. The cleanup round notices — on the **second** round missing, so one
    /// bad window listing is not a crash — tells the thread once, and `thread_activity` stops
    /// saying it is running.
    #[tokio::test]
    async fn an_agent_whose_window_vanishes_at_work_is_reported_once() {
        let (d, slack, agent, _clock) = flow_deps("lost-agent");
        let (mut b, _fx) = Bridge::for_test(d);
        let _sid = running_thread(&mut b, &agent).await;
        let key = ThreadKey::new("C1", ROOT);
        b.on_progress(Some(&key), &serde_json::json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_use_id": "t1", "tool_input": {"command": "sleep 5"}}));
        assert!(b.activity.lock().unwrap().busy(&key), "the turn is under way");
        let told = |slack: &FakeChat| slack.calls().iter().filter(|c| c.contains("stopped unexpectedly")).count();

        // Still there: nothing happens
        b.notice_lost_agents(&b.live_windows());
        b.notice_lost_agents(&b.live_windows());
        settle().await;
        assert_eq!(told(&slack), 0);

        for r in crate::agent::Agent::windows(&*agent) {
            crate::agent::Agent::terminate(&*agent, &crate::agent::Window::of(&r.id)).unwrap();
        }
        b.notice_lost_agents(&b.live_windows());
        settle().await;
        assert_eq!(told(&slack), 0, "one round missing is only a suspicion");
        b.notice_lost_agents(&b.live_windows());
        settle().await;
        assert_eq!(told(&slack), 1, "{:?}", slack.calls());
        let s = b.activity.lock().unwrap().snapshot(&key, true, b.deps.clock.now_ms());
        assert_eq!(s["state"], "agent_gone");
        b.notice_lost_agents(&b.live_windows());
        b.notice_lost_agents(&b.live_windows());
        settle().await;
        assert_eq!(told(&slack), 1, "said once");
    }

    /// While tmux is not answering, its window list is empty though every window is still there.
    /// The cleanup rounds then do nothing — no agent at work is reported lost, none is closed — and
    /// once tmux answers again the agent is still there and still counted as at work.
    #[tokio::test]
    async fn a_silent_tmux_does_not_make_agents_look_lost() {
        let (d, slack, agent, clock) = flow_deps("silent-tmux");
        let (mut b, _fx) = Bridge::for_test(d);
        let _sid = running_thread(&mut b, &agent).await;
        let key = ThreadKey::new("C1", ROOT);
        b.on_progress(Some(&key), &serde_json::json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_use_id": "t1", "tool_input": {"command": "sleep 5"}}));
        let windows = crate::agent::Agent::windows(&*agent).len();
        assert!(windows > 0);

        agent.silent_tmux.store(true, std::sync::atomic::Ordering::SeqCst);
        for _ in 0..4 {
            clock.advance(10 * 60_000);
            b.cleanup_workers().await;
        }
        settle().await;
        assert!(!slack.calls().iter().any(|c| c.contains("stopped unexpectedly")), "{:?}", slack.calls());

        agent.silent_tmux.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(crate::agent::Agent::windows(&*agent).len(), windows, "a window was closed");
        assert!(b.activity.lock().unwrap().busy(&key), "the turn is still under way");
    }

    /// An agent we end ourselves in the middle of its work (`end_ask`, `exit`) is not "lost" either,
    /// even when no SessionEnd hook follows the kill — a forced kill, the only kind on Windows,
    /// sends none, and every such close was reported as "stopped unexpectedly".
    #[tokio::test]
    async fn an_agent_we_end_at_work_is_not_reported_lost() {
        let (d, slack, agent, _clock) = flow_deps("lost-ended-agent");
        let (mut b, _fx) = Bridge::for_test(d);
        let sid = running_thread(&mut b, &agent).await;
        let key = ThreadKey::new("C1", ROOT);
        b.on_progress(Some(&key), &serde_json::json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_use_id": "t1", "tool_input": {"command": "sleep 120"}}));
        assert!(b.activity.lock().unwrap().busy(&key));
        b.terminate(&key, Some(&sid), None).await;
        assert!(!b.activity.lock().unwrap().busy(&key), "ended by us: its turn is over");
        for _ in 0..3 {
            b.notice_lost_agents(&b.live_windows());
        }
        settle().await;
        assert!(!slack.calls().iter().any(|c| c.contains("stopped unexpectedly")), "{:?}", slack.calls());
    }

    /// An agent that finished its turn and was torn down by the cleanup is not "lost".
    #[tokio::test]
    async fn an_idle_agent_without_a_window_is_not_reported() {
        let (d, slack, agent, _clock) = flow_deps("lost-idle-agent");
        let (mut b, _fx) = Bridge::for_test(d);
        let _sid = running_thread(&mut b, &agent).await;
        let key = ThreadKey::new("C1", ROOT);
        b.note_activity(|a, now| a.turn_end(&key, now));
        for r in crate::agent::Agent::windows(&*agent) {
            crate::agent::Agent::terminate(&*agent, &crate::agent::Window::of(&r.id)).unwrap();
        }
        for _ in 0..3 {
            b.notice_lost_agents(&b.live_windows());
        }
        settle().await;
        assert!(!slack.calls().iter().any(|c| c.contains("stopped unexpectedly")), "{:?}", slack.calls());
    }

    /// The periodic checks look at **agents that have a window**, not at every record. Each one asks
    /// tmux, and a tmux call is a process spawn: with 60 records against 4 live windows that was 16
    /// seconds of the main loop every round, twice over, and every delivery waited behind it
    /// (measured on a real machine 2026-10-08).
    #[tokio::test]
    async fn the_periodic_checks_only_look_at_agents_that_have_a_window() {
        let (d, _slack, agent, _clock) = flow_deps("live-windows");
        let (b, _fx) = Bridge::for_test(d);
        let live_sid = "sid-live";
        crate::agent::Agent::spawn(
            &*agent,
            &crate::agent::SpawnReq {
                session_id: crate::agent::SessionId::from(live_sid.to_string()),
                cwd: Host::home(),
                prompt: None,
                resume_from: None,
                fork: false,
                window: crate::agent::SessionId::from(live_sid.to_string()).window_name(),
                state: crate::agent::WorkerState::Absent,
                hooks_file: String::new(),
                mcp_config: String::new(),
                moved_from: None,
                config_dir: None,
            },
        )
        .unwrap();
        let live = b.live_windows();
        assert_eq!(live.keys().collect::<Vec<_>>(), [live_sid], "{live:?}");
        // A record whose window is gone is not in the list, so nothing asks tmux about it
        assert!(!live.contains_key("sid-gone"));
    }

    /// The agent's `--settings` file is written on **every** spawn, not once at start-up. It lives in
    /// a temp area that gets swept, and `claude` exits within a second when the path points at
    /// nothing ("Settings file not found") — measured on a real machine after a Bridge had been up
    /// for three days.
    #[tokio::test]
    async fn every_spawn_writes_the_hooks_settings_file() {
        let (d, _slack, _agent, _clock) = flow_deps("hooks-rewrite");
        let (mut b, _fx) = Bridge::for_test(d);
        b.hooks_settings = serde_json::json!({ "hooks": { "Stop": "declared" } });
        let (hooks, mcp) = b.write_agent_files("sid-1", &LogCtx::default()).unwrap();
        assert!(std::path::Path::new(&mcp).exists(), "no mcp config at {mcp}");
        assert!(std::path::Path::new(&hooks).exists(), "no settings at {hooks}");
        // What the sweep does to it
        std::fs::remove_file(&hooks).unwrap();
        let (again, _) = b.write_agent_files("sid-1", &LogCtx::default()).unwrap();
        assert_eq!(again, hooks, "the second spawn used a different path");
        assert!(
            std::fs::read_to_string(&hooks).unwrap().contains("declared"),
            "the settings were not written again"
        );
    }

    /// Rereading access.json writes nothing: on a gateway the fleet writes the same file, and a save
    /// of what was just read puts an older copy back over whatever the fleet wrote in between.
    #[tokio::test]
    async fn rereading_access_writes_nothing() {
        let (d, _slack, _agent, _clock) = flow_deps("reread");
        let dir = d.dir.clone();
        let (mut b, _fx) = Bridge::for_test(d);
        // What a save would add (`allowedBots` is always written) is not there to begin with
        std::fs::write(dir.join("access.json"), r#"{"owner":"U_OWNER"}"#).unwrap();
        b.reload_from_disk();
        // (The pool may patch its own `pools` key; that one is the Bridge's alone)
        let after = std::fs::read_to_string(dir.join("access.json")).unwrap();
        assert!(!after.contains("allowedBots"), "the settings were written back: {after}");
        assert_eq!(b.access.owner, "U_OWNER");
    }

    fn channel_msg(ts: &str, user: &str, text: &str) -> InboundMsg {
        InboundMsg {
            channel: "C1".into(),
            channel_kind: crate::chat::ChannelKind::Channel,
            ts: ts.into(),
            thread_ts: None,
            user: Some(user.into()),
            is_bot: false,
            bot_id: None,
            text: text.into(),
            files: vec![],
            file_paths: vec![],
            file_errors: vec![],
            reaction: None,
            deleted_ts: None,
            edited: None,
            session_title: None,
            from_agent: None,
        }
    }

    /// An edit of `msg` (its ts) to `text`, with the text it had before.
    fn edit_of(msg: &InboundMsg, text: &str, revision: &str) -> InboundMsg {
        let mut e = msg.clone();
        e.text = text.into();
        e.edited = Some(crate::chat::Edited { ts: msg.ts.clone(), revision: revision.into(), previous_text: msg.text.clone() });
        e
    }

    /// The Owner forgot the mention, then edited it in: the post is taken then, as a new request.
    #[tokio::test]
    async fn an_edit_that_adds_the_mention_starts_the_work() {
        let (d, _slack, agent, _clock) = flow_deps("edit-adds-mention");
        let (mut b, _fx) = Bridge::for_test(d);
        let post = channel_msg("1782000000.000100", "U_OWNER", "fix the tests");
        b.on_inbound(&post).await;
        assert_eq!(agent.spawned.lock().unwrap().len(), 0, "no mention: not taken");
        b.on_inbound(&edit_of(&post, "<@U_BOT> fix the tests", "1782000010.000000")).await;
        assert_eq!(agent.spawned.lock().unwrap().len(), 1, "the mention was edited in: taken now");
    }

    /// Rewording a post that already called us, in a thread with no agent, does not start it again.
    #[tokio::test]
    async fn an_edit_of_a_post_that_already_had_the_mention_is_not_a_new_request() {
        let (d, _slack, agent, _clock) = flow_deps("edit-keeps-mention");
        let (mut b, _fx) = Bridge::for_test(d);
        let post = channel_msg("1782000000.000100", "U_OWNER", "<@U_BOT> fix the tests");
        b.on_inbound(&edit_of(&post, "<@U_BOT> fix the tests please", "1782000010.000000")).await;
        assert_eq!(agent.spawned.lock().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn an_owner_message_in_a_new_thread_starts_an_agent_and_acks() {
        let (d, slack, agent, _clock) = flow_deps("owner");
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_inbound(&channel_msg("1782000000.000100", "U_OWNER", "<@U_BOT> fix the tests"))
            .await;
        assert_eq!(agent.spawned.lock().unwrap().len(), 1, "one agent for the new thread");
        assert!(
            slack.calls().contains(&"react C1 1782000000.000100 eyes".to_string()),
            "{:?}",
            slack.calls()
        );
    }

    /// A post agentgw could not read: the thread is told once, in its language, and the agent gets nothing.
    #[tokio::test]
    async fn an_unreadable_post_is_told_to_its_thread_not_the_agent() {
        for (lang, want) in [
            (crate::i18n::Lang::En, "This post did not reach Claude (agentgw could not read it). Please post it again."),
            (crate::i18n::Lang::Ja, "この書き込みは Claude に届いていません(agentgw が中身を読めませんでした)。もう一度書いてください。"),
        ] {
            let (d, slack, agent, _clock) = flow_deps("unreadable");
            let (mut b, _fx) = Bridge::for_test(d);
            b.on_inbound(&channel_msg("1782000000.000100", "U_OWNER", "<@U_BOT> fix the tests")).await;
            let before = agent.delivered.lock().unwrap().len();
            let mut lost = channel_msg("1782000000.000200", "U_OWNER", crate::chat::UNREADABLE_POST);
            lost.thread_ts = Some("1782000000.000100".into());
            crate::i18n::scoped(lang, async {
                b.on_inbound(&lost).await;
                // Slack sends the same post again: still one notice
                b.on_inbound(&lost).await;
            })
            .await;
            let notices: Vec<String> = slack.calls().into_iter().filter(|c| c.starts_with("post ")).collect();
            println!("{lang:?}: {notices:?}");
            assert_eq!(notices, [format!("post C1 1782000000.000100 {want}")]);
            assert_eq!(agent.delivered.lock().unwrap().len(), before, "the agent gets nothing");
        }
    }

    #[tokio::test]
    async fn a_stranger_cannot_start_work() {
        let (d, slack, agent, _clock) = flow_deps("stranger");
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_inbound(&channel_msg("1782000000.000100", "U_STRANGER", "<@U_BOT> rm -rf /"))
            .await;
        assert!(agent.spawned.lock().unwrap().is_empty());
        assert!(slack.calls().is_empty(), "{:?}", slack.calls());
    }

    #[tokio::test]
    async fn the_second_event_for_the_same_message_is_dropped() {
        let (d, _slack, agent, _clock) = flow_deps("dedup");
        let (mut b, _fx) = Bridge::for_test(d);
        let m = channel_msg("1782000000.000100", "U_OWNER", "<@U_BOT> hi");
        b.on_inbound(&m).await;
        b.on_inbound(&m).await;
        assert_eq!(agent.spawned.lock().unwrap().len(), 1);
    }

    fn agent_msg(thread: &str, ts: &str, text: &str, kind: crate::chat::DeliveryKind) -> InboundMsg {
        crate::bridge::asks::AgentDelivery { scheduled: None,
            channel: "C_ADMIN".into(),
            thread_ts: thread.into(),
            ts: ts.into(),
            text: text.into(),
            origin_channel: Some("C_LAN".into()),
            origin_thread: Some("1781000000.000100".into()),
            kind,
            needs_human: false,
            quotes: Default::default(),
            auto_title: None,
            files: Vec::new(),
        }
        .into()
    }

    #[tokio::test]
    async fn agent_messages_from_the_gateway_reach_the_inbox() {
        let dir = crate::state_dir::StateDir::at(std::env::temp_dir().join(format!("agentgw-pump-agent-{}", std::process::id())));
        let (msg_tx, mut msg_rx) = mpsc::channel(4);
        let sinks = RelaySinks { msg_tx, click_tx: mpsc::channel(4).0, dir, reload: mpsc::channel(4).0, relink: mpsc::channel(4).0, up: mpsc::unbounded_channel().0, machine: "desk".into(), gateway_url: String::new(), left: mpsc::channel(4).0, arriving: mpsc::channel(4).0, updated: mpsc::channel(4).0, asker: None, activity: Default::default(), agent: None };
        let d = match agent_msg(ROOT, ROOT, "check", crate::chat::DeliveryKind::Ask) {
            m => crate::bridge::asks::AgentDelivery { scheduled: None,
                channel: m.channel,
                thread_ts: ROOT.into(),
                ts: m.ts,
                text: m.text,
                origin_channel: Some("C_LAN".into()),
                origin_thread: Some("1781000000.000100".into()),
                kind: crate::chat::DeliveryKind::Ask,
                needs_human: false,
                quotes: Default::default(),
                auto_title: None,
                files: Vec::new(),
            },
        };
        pump_relay(machine::FromRelay::AgentMessage(d), &sinks).await;
        let got = msg_rx.try_recv().expect("handed to the inbox");
        assert_eq!(got.from_agent.map(|o| o.kind), Some(crate::chat::DeliveryKind::Ask));
    }

    /// The machine's own folder for a gone channel goes, or its next handshake would hand the channel
    /// back to the gateway; then the main loop is asked to end the channel's threads.
    #[tokio::test]
    async fn a_gone_channel_loses_its_folder_here_and_its_threads_are_asked_for() {
        let dir = crate::state_dir::StateDir::at(std::env::temp_dir().join(format!("agentgw-pump-gone-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(dir.path());
        std::fs::create_dir_all(dir.path()).unwrap();
        bridge::Access::from_str(r#"{"owner":"U1","routes":{"C_GONE":{"repo_path":"/srv/a"},"C_LIVE":{"repo_path":"/srv/b"}}}"#)
            .unwrap()
            .save(&dir)
            .unwrap();
        let (left, mut left_rx) = mpsc::channel(4);
        let sinks = RelaySinks { msg_tx: mpsc::channel(4).0, click_tx: mpsc::channel(4).0, dir: dir.clone(), reload: mpsc::channel(4).0, relink: mpsc::channel(4).0, up: mpsc::unbounded_channel().0, machine: "desk".into(), gateway_url: String::new(), left, arriving: mpsc::channel(4).0, updated: mpsc::channel(4).0, asker: None, activity: Default::default(), agent: None };

        pump_relay(machine::FromRelay::ChannelGone { channel: "C_GONE".into() }, &sinks).await;

        let routes = bridge::Access::load(&dir).routes;
        assert!(!routes.contains_key("C_GONE") && routes.contains_key("C_LIVE"), "{routes:?}");
        let (ch, ts, ..) = left_rx.try_recv().expect("the main loop was asked");
        assert_eq!((ch.as_str(), ts.as_str()), ("C_GONE", ""));
    }

    #[tokio::test]
    async fn the_machine_reads_project_notes_for_the_gateway() {
        let base = std::env::temp_dir().join(format!("agentgw-pump-read-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let proj = base.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("CLAUDE.md"), "# the project").unwrap();
        let dir = crate::state_dir::StateDir::at(base.join("state"));
        std::fs::create_dir_all(dir.path()).unwrap();
        let mut a = bridge::Access::load(&dir);
        a.routes.entry("C1".into()).or_default().repo_path = Some(proj.to_string_lossy().to_string());
        a.save(&dir).unwrap();
        let (up, mut up_rx) = mpsc::unbounded_channel();
        let sinks = RelaySinks { msg_tx: mpsc::channel(4).0, click_tx: mpsc::channel(4).0, dir, reload: mpsc::channel(4).0, relink: mpsc::channel(4).0, up, machine: "desk".into(), gateway_url: String::new(), left: mpsc::channel(4).0, arriving: mpsc::channel(4).0, updated: mpsc::channel(4).0, asker: None, activity: Default::default(), agent: None };
        pump_relay(machine::FromRelay::ReadProject { req_id: "r9".into(), channel: "C1".into() }, &sinks).await;
        match up_rx.try_recv() {
            Ok(crate::bridge::gateway::link::LinkFrame::ProjectRead { req_id, text }) => {
                assert_eq!((req_id.as_str(), text.as_str()), ("r9", "# the project"));
            }
            other => panic!("no notes went up: {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_agent_delivery_is_not_taken_for_the_echo_of_our_own_post() {
        // Slack sends the bot's own post back as an event; the delivery reuses that post's ts
        let (d, _slack, agent, _clock) = flow_deps("ask-echo");
        let (mut b, _fx) = Bridge::for_test(d);
        let mut echo = channel_msg(ROOT, "U_BOT", "request heading");
        echo.channel = "C_ADMIN".into();
        echo.is_bot = true;
        echo.bot_id = Some("B_SELF".into());
        b.on_inbound(&echo).await;
        b.on_inbound(&agent_msg(ROOT, ROOT, "check", crate::chat::DeliveryKind::Ask)).await;
        assert_eq!(agent.spawned.lock().unwrap().len(), 1, "the request still reaches an agent");
    }

    fn titled_ask(thread: &str, ts: &str, name: &str, apply: bool) -> InboundMsg {
        let mut m = agent_msg(thread, ts, "check", crate::chat::DeliveryKind::Ask);
        if let Some(o) = m.from_agent.as_mut() {
            o.auto_title = Some(crate::chat::AutoTitle { name: name.into(), apply });
        }
        m
    }

    #[tokio::test]
    async fn a_request_names_its_new_thread_without_the_agent() {
        // The agent used to be told to call set_thread_title and often did not: the request's
        // title names the thread as it arrives, and the agent is told that name already
        let (d, slack, agent, _clock) = flow_deps("auto-title");
        let ((mut b, mut fx), mut deliv) = Bridge::for_test_with_deliveries(d);
        b.on_inbound(&titled_ask(ROOT, ROOT, "OPS-29 Auto titles", true)).await;
        settle().await;
        assert!(slack.calls().contains(&format!("rename C_ADMIN {ROOT} OPS-29 Auto titles")), "{:?}", slack.calls());
        let prompt = agent.spawned.lock().unwrap()[0].prompt.clone().unwrap_or_default();
        assert!(prompt.contains(r#"thread_title="OPS-29 Auto titles""#), "{prompt}");
        b.on_cmd_fx(fx.recv().await.expect("the rename reports back")).await;
        assert_eq!(b.threads.get(ROOT).and_then(|e| e.title.clone()).as_deref(), Some("OPS-29 Auto titles"));

        // A follow-up with its own title leaves the name alone (the thread has one)
        settle_deliveries(&mut b, &mut deliv).await;
        let before = slack.calls().len();
        b.on_inbound(&titled_ask(ROOT, "1782000000.000500", "something else", true)).await;
        settle().await;
        assert!(!slack.calls()[before..].iter().any(|c| c.starts_with("rename ")), "{:?}", slack.calls());
    }

    #[tokio::test]
    async fn a_request_leaves_a_name_a_person_gave_alone() {
        let (d, slack, _agent, _clock) = flow_deps("auto-title-hand");
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_inbound(&titled_ask(ROOT, ROOT, "first", false)).await;
        settle().await;
        // Observing: nothing renamed, the name only logged
        assert!(!slack.calls().iter().any(|c| c.starts_with("rename ")), "{:?}", slack.calls());
        let mut by_hand = renamed_by_hand(ROOT, "mine");
        by_hand.channel = "C_ADMIN".into();
        b.on_inbound(&by_hand).await;
        b.threads.entries.get_mut(ROOT).unwrap().title = None; // even with the name itself lost
        b.on_inbound(&titled_ask(ROOT, "1782000000.000600", "theirs", true)).await;
        settle().await;
        assert!(!slack.calls().iter().any(|c| c.starts_with("rename ")), "{:?}", slack.calls());
    }

    #[tokio::test]
    async fn the_asking_thread_is_named_only_while_it_has_no_name() {
        let (d, slack, agent, _clock) = flow_deps("auto-title-asker");
        let (mut b, mut fx) = Bridge::for_test(d);
        let sid = running_thread(&mut b, &agent).await;
        let auto = |name: &str| bridge::Disposition {
            kind: "title",
            channel_id: "C1".into(),
            thread_ts: Some(ROOT.to_string()),
            message_ids: Vec::new(),
            session_id: sid.clone(),
            title: Some(bridge::TitleAsk::auto(&crate::chat::AutoTitle { name: name.into(), apply: true })),
            body: None,
        };
        b.on_disposition(auto("OPS-29 first")).await;
        settle().await;
        assert!(slack.calls().contains(&format!("rename C1 {ROOT} OPS-29 first")), "{:?}", slack.calls());
        b.on_cmd_fx(fx.recv().await.expect("the rename reports back")).await;
        // Its second request does not rename it again
        let before = slack.calls().len();
        b.on_disposition(auto("OPS-30 second")).await;
        settle().await;
        assert!(!slack.calls()[before..].iter().any(|c| c.starts_with("rename ")), "{:?}", slack.calls());
    }

    #[tokio::test]
    async fn an_ask_that_reads_like_a_command_is_delivered_as_text() {
        let (d, _slack, agent, _clock) = flow_deps("ask-exit");
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_inbound(&agent_msg(ROOT, ROOT, "exit", crate::chat::DeliveryKind::Ask)).await;
        let spawned = agent.spawned.lock().unwrap();
        assert_eq!(spawned.len(), 1, "an agent starts for the request");
        let prompt = spawned[0].prompt.clone().unwrap_or_default();
        assert!(prompt.contains("\nexit\n"), "{prompt}");
        assert!(prompt.contains(r#"from_channel="C_LAN""#), "{prompt}");
    }

    #[tokio::test]
    async fn an_agent_message_skips_the_gate_and_the_loop_guard() {
        let (d, _slack, _agent, _clock) = flow_deps("ask-loop");
        let (mut b, _fx) = Bridge::for_test(d);
        for i in 0..(crate::bridge::state::LOOP_LIMIT + 2) {
            let ts = format!("1782000000.0002{i:02}");
            b.on_inbound(&agent_msg(ROOT, &ts, &format!("m{i}"), crate::chat::DeliveryKind::Ask)).await;
        }
        assert_ne!(b.threads.status_of(ROOT), "paused");
    }

    #[tokio::test]
    async fn an_ask_writes_asked_from_on_the_thread_and_marks_the_ledger() {
        let (d, _slack, _agent, _clock) = flow_deps("ask-row");
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_inbound(&agent_msg(ROOT, ROOT, "check", crate::chat::DeliveryKind::Ask)).await;
        let a = b.threads.get(ROOT).and_then(|e| e.asked_from.clone()).expect("asked_from");
        assert_eq!((a.channel.as_str(), a.thread_ts.as_str()), ("C_LAN", "1781000000.000100"));
        let key = ThreadKey::new("C_ADMIN", ROOT);
        assert_eq!(b.ledger.from_agent_ids(&key), vec![ROOT.to_string()]);
    }

    /// Another thread of the asking channel took the exchange over: the record here follows it, so a
    /// reply posted straight into the new asking thread is still known as the answer.
    #[tokio::test]
    async fn a_follow_up_from_another_thread_of_the_asking_channel_moves_asked_from() {
        let (d, _slack, _agent, _clock) = flow_deps("ask-takeover");
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_inbound(&agent_msg(ROOT, ROOT, "check", crate::chat::DeliveryKind::Ask)).await;
        let mut m = agent_msg(ROOT, "1782000000.000300", "where are you?", crate::chat::DeliveryKind::Ask);
        m.from_agent.as_mut().unwrap().thread_ts = Some("1781000000.000900".into());
        b.on_inbound(&m).await;
        let a = b.threads.get(ROOT).and_then(|e| e.asked_from.clone()).expect("asked_from");
        assert_eq!((a.channel.as_str(), a.thread_ts.as_str()), ("C_LAN", "1781000000.000900"));
        // Another channel never moves it
        let mut other = agent_msg(ROOT, "1782000000.000400", "x", crate::chat::DeliveryKind::Ask);
        other.from_agent.as_mut().unwrap().channel = Some("C_OTHER".into());
        b.on_inbound(&other).await;
        let a = b.threads.get(ROOT).and_then(|e| e.asked_from.clone()).unwrap();
        assert_eq!((a.channel.as_str(), a.thread_ts.as_str()), ("C_LAN", "1781000000.000900"));
    }

    #[tokio::test]
    async fn a_reply_going_back_is_not_marked_as_a_request() {
        let (d, _slack, _agent, _clock) = flow_deps("ask-back");
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_inbound(&agent_msg(ROOT, ROOT, "done", crate::chat::DeliveryKind::Reply)).await;
        assert!(b.threads.get(ROOT).and_then(|e| e.asked_from.clone()).is_none());
        assert!(b.ledger.from_agent_ids(&ThreadKey::new("C_ADMIN", ROOT)).is_empty());
    }

    /// A Bridge running an asked thread (C_ADMIN/ROOT), with what it sends the gateway captured.
    async fn asked_thread(name: &str) -> (Bridge, mpsc::UnboundedReceiver<crate::bridge::gateway::link::LinkFrame>, String) {
        let (d, _slack, _agent, _clock) = flow_deps(name);
        let (mut b, _fx) = Bridge::for_test(d);
        let (tx, rx) = mpsc::unbounded_channel();
        b.ask_gateway = Some(tx);
        b.on_inbound(&agent_msg(ROOT, ROOT, "check it", crate::chat::DeliveryKind::Ask)).await;
        let sid = b.threads.get(ROOT).and_then(|e| e.agent_id.clone()).expect("an agent");
        (b, rx, sid)
    }

    fn dispo(kind: &'static str, ids: &[&str], text: Option<&str>, sid: &str) -> bridge::Disposition {
        bridge::Disposition {
            kind,
            channel_id: "C_ADMIN".into(),
            thread_ts: Some(ROOT.to_string()),
            message_ids: ids.iter().map(|s| s.to_string()).collect(),
            session_id: sid.to_string(),
            title: None,
            body: text.map(|t| bridge::DispoBody {
                text: t.to_string(),
                ts: "1782000000.000900".into(),
                ..Default::default()
            }),
        }
    }

    /// **A turn in an asked thread that ends on "doing X now" with nothing running is pushed once.**
    /// The agent wrote a progress report and stopped: the asker would wait on work nobody does. A
    /// background command started in the turn, a push already given, or a reply that is the result
    /// let the turn end.
    #[tokio::test]
    async fn a_turn_ending_on_progress_with_nothing_running_is_pushed_once() {
        let (mut b, _up, sid) = asked_thread("progress-stop").await;
        b.workers.warm_mut(&sid).mcp_ready = true;
        let key = ThreadKey::new("C_ADMIN", ROOT);
        b.on_turn_start(Some(&key), &LogCtx::default());
        let progress = |text: &str| {
            let mut d = dispo("reply", &[ROOT], Some(text), &sid);
            d.body.as_mut().unwrap().kind = "progress".into();
            d
        };
        let stop = |active: bool| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            (
                HookEvent {
                    kind: "stop".into(),
                    session_id: sid.clone(),
                    payload: serde_json::json!({"stop_hook_active": active}),
                    respond: Some(tx),
                },
                rx,
            )
        };
        b.on_disposition(progress("building and installing on 4 machines now")).await;
        let (ev, rx) = stop(false);
        b.on_hook(ev).await;
        let out = rx.await.unwrap();
        assert_eq!(out["decision"], "block", "{out}");
        assert!(out["reason"].as_str().unwrap().contains("kind: progress"), "{out}");

        // The push was given: the next stop goes through whatever it says
        let (ev, rx) = stop(true);
        b.on_hook(ev).await;
        assert_eq!(rx.await.unwrap(), serde_json::json!({}));

        // A background build started after the report: it is waiting, not stalled
        b.on_turn_start(Some(&key), &LogCtx::default());
        b.on_disposition(progress("building now")).await;
        b.on_progress(Some(&key), &serde_json::json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_use_id": "t1",
            "tool_input": {"command": "cargo dist", "run_in_background": true}}));
        let (ev, rx) = stop(false);
        b.on_hook(ev).await;
        assert_eq!(rx.await.unwrap(), serde_json::json!({}));

        // A foreground command does not carry the work on; a result after the report ends it
        b.on_turn_start(Some(&key), &LogCtx::default());
        b.on_progress(Some(&key), &serde_json::json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_use_id": "t2",
            "tool_input": {"command": "ls"}}));
        b.on_disposition(progress("checking")).await;
        b.on_disposition(dispo("reply", &[ROOT], Some("done: all 4 machines run it"), &sid)).await;
        let (ev, rx) = stop(false);
        b.on_hook(ev).await;
        assert_eq!(rx.await.unwrap(), serde_json::json!({}));
    }

    fn replies_up(rx: &mut mpsc::UnboundedReceiver<crate::bridge::gateway::link::LinkFrame>) -> Vec<(String, String)> {
        let mut out = Vec::new();
        while let Ok(f) = rx.try_recv() {
            if let crate::bridge::gateway::link::LinkFrame::AgentReply { outcome, text, .. } = f {
                out.push((outcome, text));
            }
        }
        out
    }

    #[tokio::test]
    async fn every_reply_in_an_asked_thread_goes_back_even_to_a_person() {
        let (mut b, mut up, sid) = asked_thread("ask-answer").await;
        // The first answer (a plan), then the Owner steers the work in this thread and the agent
        // reports twice more: the asker hears all three
        b.on_disposition(dispo("reply", &[ROOT], Some("plan"), &sid)).await;
        let mut person = channel_msg("1782000000.000500", "U_OWNER", "go ahead");
        person.channel = "C_ADMIN".into();
        person.thread_ts = Some(ROOT.into());
        b.on_inbound(&person).await;
        b.on_disposition(dispo("reply", &["1782000000.000500"], Some("done"), &sid)).await;
        b.on_disposition(dispo("reply", &["1782000000.000500"], Some("one more thing done"), &sid)).await;
        assert_eq!(
            replies_up(&mut up),
            vec![
                ("reply".to_string(), "plan".to_string()),
                ("reply".to_string(), "done".to_string()),
                ("reply".to_string(), "one more thing done".to_string()),
            ]
        );
        // Edits and no_reply to a person stay here
        b.on_disposition(dispo("edit", &["1782000000.000500"], Some("done (fixed typo)"), &sid)).await;
        b.on_disposition(dispo("no_reply", &["1782000000.000500"], None, &sid)).await;
        assert!(replies_up(&mut up).is_empty());
    }

    /// A progress reply goes back marked as one, and answers nothing: the request stays owed
    /// until the result, which pays it.
    #[tokio::test]
    async fn a_progress_reply_goes_back_marked_and_leaves_the_request_owed() {
        let (mut b, mut up, sid) = asked_thread("ask-progress").await;
        let mut d = dispo("reply", &[ROOT], Some("halfway"), &sid);
        d.body.as_mut().unwrap().kind = "progress".into();
        b.on_disposition(d).await;
        let kinds: Vec<(String, String)> = std::iter::from_fn(|| up.try_recv().ok())
            .filter_map(|f| match f {
                crate::bridge::gateway::link::LinkFrame::AgentReply { text, kind, .. } => Some((text, kind)),
                _ => None,
            })
            .collect();
        assert_eq!(kinds, vec![("halfway".to_string(), "progress".to_string())]);
        assert_eq!(b.threads.get(ROOT).unwrap().ask_owed, vec![ROOT.to_string()], "still owed");
        let mut d = dispo("reply", &[], Some("done"), &sid);
        d.body.as_mut().unwrap().kind = "done".into();
        b.on_disposition(d).await;
        assert_eq!(replies_up(&mut up), vec![("reply".to_string(), "done".to_string())]);
        assert!(b.threads.get(ROOT).unwrap().ask_owed.is_empty(), "the result pays it");
    }

    /// The asked agent's task list: a run of task-list calls goes up as one `plan` report
    /// when the agent turns to other work, a finished item as another, starting an item as none;
    /// the request stays owed. A thread nobody asked for sends nothing.
    #[tokio::test]
    async fn an_asked_agents_task_list_goes_up_as_step_reports() {
        let (mut b, mut up, _sid) = asked_thread("ask-plan").await;
        let key = ThreadKey::new("C_ADMIN", ROOT);
        let hook = |event: &str, tool: &str, id: &str, input: serde_json::Value, response: serde_json::Value| {
            serde_json::json!({"hook_event_name": event, "tool_name": tool, "tool_use_id": id, "tool_input": input, "tool_response": response})
        };
        let mut n = 0;
        let mut call = |b: &mut Bridge, tool: &str, input: serde_json::Value, response: serde_json::Value| {
            n += 1;
            let id = format!("t{n}");
            b.on_progress(Some(&key), &hook("PreToolUse", tool, &id, input.clone(), serde_json::Value::Null));
            b.on_progress(Some(&key), &hook("PostToolUse", tool, &id, input, response));
        };
        for (i, s) in ["Read", "Change", "Test"].iter().enumerate() {
            call(&mut b, "TaskCreate", serde_json::json!({"subject": s, "description": "d"}), serde_json::json!(format!("Task #{} created successfully: {s}", i + 1)));
        }
        call(&mut b, "TaskUpdate", serde_json::json!({"taskId": "1", "status": "in_progress"}), serde_json::json!("Updated task #1 status"));
        assert!(replies_up(&mut up).is_empty(), "held while the run of task-list calls goes on");
        call(&mut b, "Read", serde_json::json!({"file_path": "/x"}), serde_json::json!({}));
        let got = replies_up(&mut up);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].0, "plan");
        let r: serde_json::Value = serde_json::from_str(&got[0].1).unwrap();
        assert_eq!(r["plan"], "▶ 1. Read\n○ 2. Change\n○ 3. Test");
        assert_eq!((r["done"].as_u64(), r["total"].as_u64(), r["changed"].as_bool()), (Some(0), Some(3), Some(true)));
        call(&mut b, "Bash", serde_json::json!({"command": "ls"}), serde_json::json!({}));
        assert!(replies_up(&mut up).is_empty(), "nothing new");
        call(&mut b, "TaskUpdate", serde_json::json!({"taskId": "1", "status": "completed"}), serde_json::json!("Updated task #1 status"));
        call(&mut b, "TaskUpdate", serde_json::json!({"taskId": "2", "status": "in_progress"}), serde_json::json!("Updated task #2 status"));
        // The turn ends: the report owed goes too
        b.report_plan(&key);
        let got = replies_up(&mut up);
        let r: serde_json::Value = serde_json::from_str(&got[0].1).unwrap();
        assert_eq!(r["finished"], serde_json::json!(["Read"]));
        assert_eq!(r["plan"], "✓ 1. Read\n▶ 2. Change\n○ 3. Test");
        assert!(!b.ledger.from_agent_ids(&key).is_empty(), "the request is still unanswered");
        // The plan shows in the copy in the asking thread
        assert!(b.mirror.lock().unwrap().keys().contains(&key));
        // A thread nobody asked for
        let other = ThreadKey::new("C_ADMIN", "1782000000.000777");
        b.on_progress(Some(&other), &hook("PostToolUse", "TaskCreate", "x1", serde_json::json!({"subject": "A"}), serde_json::json!({})));
        b.on_progress(Some(&other), &hook("PreToolUse", "Bash", "x2", serde_json::json!({"command": "ls"}), serde_json::Value::Null));
        assert!(replies_up(&mut up).is_empty());
    }

    /// A progress report in an asked thread is copied into the thread that asked, as one post
    /// that is rewritten, secrets masked; the answer deletes it. Nothing is copied for a thread
    /// nobody asked for.
    #[tokio::test]
    async fn an_asked_threads_progress_is_copied_into_the_asking_thread_as_one_post() {
        let (d, slack, _agent, clock) = flow_deps("ask-mirror");
        let (mut b, _fx) = Bridge::for_test(d);
        let (tx, _up) = mpsc::unbounded_channel();
        b.ask_gateway = Some(tx);
        b.on_inbound(&agent_msg(ROOT, ROOT, "check it", crate::chat::DeliveryKind::Ask)).await;
        let sid = b.threads.get(ROOT).and_then(|e| e.agent_id.clone()).expect("an agent");
        let settle = || async {
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
        };
        let mirrored = |c: &String| c.contains(" C_LAN ");
        let mut d = dispo("reply", &[ROOT], Some("halfway: SLACK_BOT_TOKEN=xoxb-1234567890-abcdefghijkl set"), &sid);
        d.body.as_mut().unwrap().kind = "progress".into();
        b.on_disposition(d).await;
        b.flush_mirrors();
        settle().await;
        let posts: Vec<String> = slack.calls().into_iter().filter(|c| c.starts_with("post_blocks C_LAN 1781000000.000100 ")).collect();
        assert_eq!(posts.len(), 1, "{:?}", slack.calls());
        assert!(posts[0].contains("halfway") && !posts[0].contains("1234567890-abcdefghijkl"), "{}", posts[0]);
        // Drawn again with the link once it is known, then the next report rewrites the same post
        clock.advance(crate::bridge::mirror::MIN_GAP_MS);
        b.flush_mirrors();
        settle().await;
        let mut d = dispo("reply", &[], Some("nearly there"), &sid);
        d.body.as_mut().unwrap().kind = "progress".into();
        b.on_disposition(d).await;
        clock.advance(crate::bridge::mirror::MIN_GAP_MS);
        b.flush_mirrors();
        settle().await;
        let ups: Vec<String> = slack.calls().into_iter().filter(|c| c.starts_with("update_blocks C_LAN ")).collect();
        assert!(ups.last().is_some_and(|u| u.contains("nearly there") && u.contains("https://slack/C_ADMIN/")), "{ups:?}");
        assert_eq!(slack.calls().iter().filter(|c| mirrored(c) && c.starts_with("post_blocks")).count(), 1, "one post");
        // The answer deletes the copy (the post it was in), and then the copy is let go
        let copy_ts = slack.calls().into_iter().rfind(|c| c.starts_with("update_blocks C_LAN ")).unwrap().split(' ').nth(2).unwrap().to_string();
        let n = slack.calls().len();
        let mut d = dispo("reply", &[], Some("finished"), &sid);
        d.body.as_mut().unwrap().kind = "done".into();
        b.on_disposition(d).await;
        b.flush_mirrors();
        settle().await;
        let after: Vec<String> = slack.calls()[n..].to_vec();
        assert!(after.contains(&format!("delete C_LAN {copy_ts}")), "{after:?}");
        assert!(!after.iter().any(|c| c.starts_with("update_blocks C_LAN ") || c.starts_with("post_blocks C_LAN ") && c.contains("Progress")), "{after:?}");
        assert!(b.threads.get(ROOT).unwrap().ask_copy.is_none(), "its record is cleared");
        let n = slack.calls().len();
        clock.advance(crate::bridge::mirror::MIN_GAP_MS);
        b.flush_mirrors();
        settle().await;
        assert!(!slack.calls()[n..].iter().any(mirrored), "{:?}", &slack.calls()[n..]);
    }

    /// A restart between two progress reports keeps the one copy: the next report rewrites the same
    /// post (its place is in threads.json, not only in memory) and the answer deletes that post.
    #[tokio::test]
    async fn the_copy_survives_a_restart_and_is_deleted_once_answered() {
        let (d, slack, _agent, clock) = flow_deps("ask-mirror-restart");
        let (mut b, _fx) = Bridge::for_test(d);
        let (tx, _up) = mpsc::unbounded_channel();
        b.ask_gateway = Some(tx);
        b.on_inbound(&agent_msg(ROOT, ROOT, "check it", crate::chat::DeliveryKind::Ask)).await;
        let sid = b.threads.get(ROOT).and_then(|e| e.agent_id.clone()).expect("an agent");
        let settle = || async {
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
        };
        let progress = |t: &str| {
            let mut d = dispo("reply", &[], Some(t), &sid);
            d.body.as_mut().unwrap().kind = "progress".into();
            d
        };
        b.on_disposition(progress("before the restart")).await;
        b.flush_mirrors();
        settle().await;
        clock.advance(crate::bridge::mirror::MIN_GAP_MS);
        b.flush_mirrors(); // writes the post's place down
        settle().await;
        let rec = b.threads.get(ROOT).and_then(|e| e.ask_copy.clone()).expect("kept in threads.json");
        assert_eq!(rec.channel, "C_LAN");
        // The restart: what was in memory is gone, threads.json is not
        b.mirror = Default::default();
        b.on_disposition(progress("after the restart")).await;
        clock.advance(crate::bridge::mirror::MIN_GAP_MS);
        b.flush_mirrors();
        settle().await;
        let calls = slack.calls();
        assert_eq!(calls.iter().filter(|c| c.starts_with("post_blocks C_LAN ")).count(), 1, "still one post: {calls:?}");
        let up = calls.iter().rfind(|c| c.starts_with(&format!("update_blocks C_LAN {} ", rec.ts))).expect("the same post rewritten");
        assert!(up.contains("after the restart"), "{up}");
        b.mirror = Default::default();
        let mut d = dispo("reply", &[], Some("finished"), &sid);
        d.body.as_mut().unwrap().kind = "done".into();
        b.on_disposition(d).await;
        clock.advance(crate::bridge::mirror::MIN_GAP_MS);
        b.flush_mirrors();
        settle().await;
        assert!(slack.calls().contains(&format!("delete C_LAN {}", rec.ts)), "the post kept across the restart deleted: {:?}", slack.calls());
        assert!(b.threads.get(ROOT).unwrap().ask_copy.is_none(), "let go once done");
    }

    fn origin_frames(rx: &mut mpsc::UnboundedReceiver<crate::bridge::gateway::link::LinkFrame>) -> Vec<(String, String, String, String, bool)> {
        let mut out = Vec::new();
        while let Ok(f) = rx.try_recv() {
            if let crate::bridge::gateway::link::LinkFrame::AgentReply { channel, thread_ts, ts, text, posted_in_asker, .. } = f {
                out.push((channel, thread_ts, ts, text, posted_in_asker));
            }
        }
        out
    }

    #[tokio::test]
    async fn a_reply_posted_straight_into_the_asking_thread_goes_back_as_the_answer() {
        let (mut b, mut up, sid) = asked_thread("ask-direct").await;
        // The asked agent writes its answer in the thread that asked (C_LAN), not in its own
        let mut d = dispo("reply", &[ROOT], Some("done, see 2fc6a41"), &sid);
        d.channel_id = "C_LAN".into();
        d.thread_ts = Some("1781000000.000100".into());
        b.on_disposition(d).await;
        assert_eq!(
            origin_frames(&mut up),
            vec![("C_ADMIN".into(), ROOT.into(), "1782000000.000900".into(), "done, see 2fc6a41".into(), true)],
            "answered for its own thread, marked as already posted where the asker is"
        );
        assert!(b.ledger.from_agent_ids(&ThreadKey::new("C_ADMIN", ROOT)).is_empty(), "the request is answered");
    }

    #[tokio::test]
    async fn a_reply_into_an_unrelated_thread_does_not_go_back() {
        let (mut b, mut up, sid) = asked_thread("ask-elsewhere").await;
        let mut d = dispo("reply", &[], Some("hello"), &sid);
        d.channel_id = "C_LAN".into();
        d.thread_ts = Some("1781000000.000777".into());
        b.on_disposition(d).await;
        assert!(origin_frames(&mut up).is_empty());
        assert_eq!(b.ledger.from_agent_ids(&ThreadKey::new("C_ADMIN", ROOT)), vec![ROOT.to_string()], "the request still waits");
    }

    #[tokio::test]
    async fn a_reply_in_its_own_thread_is_not_marked_as_posted_in_the_asker() {
        let (mut b, mut up, sid) = asked_thread("ask-own").await;
        b.on_disposition(dispo("reply", &[ROOT], Some("done"), &sid)).await;
        assert_eq!(origin_frames(&mut up).iter().map(|f| f.4).collect::<Vec<_>>(), vec![false]);
    }

    #[tokio::test]
    async fn a_middle_layer_passes_the_result_back_after_delegating() {
        let (mut b, mut up, sid) = asked_thread("ask-middle").await;
        // The Lead delegates downwards, answering the request with the ask
        b.on_disposition(dispo("ask", &[ROOT], None, &sid)).await;
        assert!(replies_up(&mut up).is_empty(), "delegating is not the answer");
        // The project's reply comes back, and the Lead answers it
        b.on_inbound(&agent_msg(ROOT, "1782000000.000800", "result from below", crate::chat::DeliveryKind::Reply)).await;
        b.on_disposition(dispo("reply", &["1782000000.000800"], Some("summary for the CoS"), &sid)).await;
        assert_eq!(replies_up(&mut up), vec![("reply".to_string(), "summary for the CoS".to_string())]);
        // Owed once, but the asker still hears what this thread posts about later results
        b.on_inbound(&agent_msg(ROOT, "1782000000.000810", "late", crate::chat::DeliveryKind::Reply)).await;
        b.on_disposition(dispo("reply", &["1782000000.000810"], Some("noted"), &sid)).await;
        assert_eq!(replies_up(&mut up), vec![("reply".to_string(), "noted".to_string())]);
        assert!(b.threads.get(ROOT).is_some_and(|e| e.ask_owed.is_empty()));
    }

    #[tokio::test]
    async fn after_answering_a_reply_to_the_result_of_its_own_ask_goes_back() {
        let (mut b, mut up, sid) = asked_thread("ask-own-ask-after-answer").await;
        // The request is answered first, so nothing is owed when the agent asks elsewhere on its own
        b.on_disposition(dispo("reply", &[ROOT], Some("on it"), &sid)).await;
        b.on_disposition(dispo("ask", &[], None, &sid)).await;
        assert_eq!(replies_up(&mut up), vec![("reply".to_string(), "on it".to_string())]);
        // Progress and the final report both answer what came back from that ask: the asker hears both
        b.on_inbound(&agent_msg(ROOT, "1782000000.000800", "check A passed", crate::chat::DeliveryKind::Reply)).await;
        b.on_disposition(dispo("reply", &["1782000000.000800"], Some("A passed, B running"), &sid)).await;
        b.on_inbound(&agent_msg(ROOT, "1782000000.000810", "check B passed", crate::chat::DeliveryKind::Reply)).await;
        b.on_disposition(dispo("reply", &["1782000000.000810"], Some("done"), &sid)).await;
        assert_eq!(
            replies_up(&mut up),
            vec![("reply".to_string(), "A passed, B running".to_string()), ("reply".to_string(), "done".to_string())]
        );
        // Edits and no_reply about it still stay here
        b.on_disposition(dispo("edit", &["1782000000.000810"], Some("done (typo)"), &sid)).await;
        b.on_disposition(dispo("no_reply", &["1782000000.000810"], None, &sid)).await;
        assert!(replies_up(&mut up).is_empty());
    }

    #[tokio::test]
    async fn no_reply_to_the_result_of_its_own_ask_does_not_wake_the_asker() {
        let (mut b, mut up, sid) = asked_thread("ask-progress-own-noreply").await;
        // Passing the request on leaves it owed; the agent then runs a check of its own elsewhere
        b.on_disposition(dispo("ask", &[ROOT], None, &sid)).await;
        b.on_disposition(dispo("ask", &[], None, &sid)).await;
        assert!(replies_up(&mut up).is_empty());
        // The check's result comes back and needs no word: the asker is not woken, the answer stays owed
        b.on_inbound(&agent_msg(ROOT, "1782000000.000800", "check passed", crate::chat::DeliveryKind::Reply)).await;
        b.on_disposition(dispo("no_reply", &["1782000000.000800"], Some("my own check; handled"), &sid)).await;
        assert!(replies_up(&mut up).is_empty(), "a no_reply to its own result is not the answer");
        assert_eq!(b.threads.get(ROOT).map(|e| e.ask_owed.clone()), Some(vec![ROOT.to_string()]));
        // The real answer still goes back and pays the request
        b.on_disposition(dispo("reply", &[ROOT], Some("done"), &sid)).await;
        assert_eq!(replies_up(&mut up), vec![("reply".to_string(), "done".to_string())]);
        assert!(b.threads.get(ROOT).is_some_and(|e| e.ask_owed.is_empty()));
        // After the answer, a no_reply to anything later stays here
        b.on_inbound(&agent_msg(ROOT, "1782000000.000810", "late", crate::chat::DeliveryKind::Reply)).await;
        b.on_disposition(dispo("no_reply", &["1782000000.000810"], None, &sid)).await;
        assert!(replies_up(&mut up).is_empty());
    }

    #[tokio::test]
    async fn while_an_answer_is_owed_a_reply_to_a_person_goes_back_and_the_answer_stays_owed() {
        let (mut b, mut up, sid) = asked_thread("ask-owed-person").await;
        b.on_disposition(dispo("ask", &[ROOT], None, &sid)).await;
        let mut person = channel_msg("1782000000.000500", "U_OWNER", "how is it going?");
        person.channel = "C_ADMIN".into();
        person.thread_ts = Some(ROOT.into());
        b.on_inbound(&person).await;
        b.on_disposition(dispo("reply", &["1782000000.000500"], Some("waiting on the project"), &sid)).await;
        assert_eq!(replies_up(&mut up), vec![("reply".to_string(), "waiting on the project".to_string())]);
        assert!(b.threads.get(ROOT).is_some_and(|e| !e.ask_owed.is_empty()), "the real answer is still owed");
        // The result from below comes back, and its summary is the answer
        b.on_inbound(&agent_msg(ROOT, "1782000000.000800", "result from below", crate::chat::DeliveryKind::Reply)).await;
        b.on_disposition(dispo("reply", &["1782000000.000800"], Some("summary"), &sid)).await;
        assert_eq!(replies_up(&mut up), vec![("reply".to_string(), "summary".to_string())]);
        assert!(b.threads.get(ROOT).is_some_and(|e| e.ask_owed.is_empty()));
    }

    #[tokio::test]
    async fn an_exit_after_delegating_still_tells_the_asker() {
        let (mut b, mut up, sid) = asked_thread("ask-owed-exit").await;
        b.on_disposition(dispo("ask", &[ROOT], None, &sid)).await;
        let mut bye = channel_msg("1782000000.000600", "U_OWNER", "exit");
        bye.channel = "C_ADMIN".into();
        bye.thread_ts = Some(ROOT.into());
        b.on_inbound(&bye).await;
        assert!(replies_up(&mut up).iter().any(|(o, _)| o == "exited"));
    }

    /// Only `done` leaves ✅ on the thread's root; `exit` / `bye` just end the agent. Each says
    /// which it was, and the session shows closed.
    #[tokio::test]
    async fn only_done_marks_the_thread_with_a_check() {
        for (n, (word, check, line)) in [
            ("exit", false, "Session exited. To continue, write here again."),
            ("bye", false, "Session exited. To continue, write here again."),
            ("done", true, "Thread done and session exited. To continue, write here again."),
        ]
        .into_iter()
        .enumerate()
        {
            let (d, slack, _agent, _clock) = flow_deps(&format!("exit-check-{word}"));
            let (mut b, _fx) = Bridge::for_test(d);
            let root = format!("1782000000.00070{n}");
            let mut bye = channel_msg(&format!("1782000000.00080{n}"), "U_OWNER", word);
            bye.channel = "C_ADMIN".into();
            bye.thread_ts = Some(root.clone());
            b.threads.upsert(&root, crate::bridge::state::ThreadEntry::default());
            b.on_inbound(&bye).await;
            settle().await;
            let calls = slack.calls();
            assert!(calls.contains(&format!("post C_ADMIN {root} {line}")), "{word}: {calls:?}");
            assert!(!calls.iter().any(|c| c.contains("Thanks for your work")), "{calls:?}");
            assert_eq!(calls.contains(&format!("react C_ADMIN {root} white_check_mark")), check, "{word}: {calls:?}");
            assert!(calls.contains(&format!("status C_ADMIN {root} closed")), "{word}: {calls:?}");
        }
    }

    /// A bare `done` while the agent runs is the agent's to read — it may mean "I did what you
    /// asked". It is delivered with a note, and nothing ends: no farewell, no ✅, no closed session.
    #[tokio::test]
    async fn done_to_a_running_agent_is_delivered_for_it_to_decide() {
        let (d, slack, agent, _clock) = flow_deps("done-running");
        let ((mut b, _fx), mut deliv) = Bridge::for_test_with_deliveries(d);
        let _sid = running_thread(&mut b, &agent).await;
        b.on_inbound(&in_thread("1782000000.000200", "done")).await;
        settle_deliveries(&mut b, &mut deliv).await;
        settle().await;
        let last = agent.delivered.lock().unwrap().last().unwrap().1.clone();
        assert!(last.contains(crate::agent::DONE_NOTE) && last.contains("\ndone\n"), "{last}");
        let calls = slack.calls();
        assert!(!marked_done(&slack) && !calls.iter().any(|c| c.ends_with(" closed") || c.contains("Claude Code session")), "{calls:?}");
        assert!(b.agent_running(ROOT), "the agent goes on");
        // Any other message carries no such note
        b.on_inbound(&in_thread("1782000000.000300", "done already?")).await;
        settle_deliveries(&mut b, &mut deliv).await;
        let last = agent.delivered.lock().unwrap().last().unwrap().1.clone();
        assert!(!last.contains(crate::agent::DONE_NOTE), "{last}");
    }

    /// An issue tracker that answers the same every time, and counts the questions.
    struct FakeIssues(done_check::Look, std::sync::atomic::AtomicUsize);
    #[async_trait::async_trait]
    impl done_check::IssueTracker for FakeIssues {
        async fn look(&self, _issue: &str) -> done_check::Look {
            self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.0.clone()
        }
    }

    /// A finished conversation at ROOT (its agent is gone) named after an issue, in the state `look` says.
    fn rested_thread(b: &mut Bridge, title: &str, look: done_check::Look) -> Arc<FakeIssues> {
        let issues = Arc::new(FakeIssues(look, Default::default()));
        b.issues = Some(issues.clone());
        b.threads.upsert(ROOT, crate::bridge::state::ThreadEntry {
            agent_id: Some("11111111-1111-4111-8111-111111111111".into()),
            channel_id: Some("C1".into()),
            title: Some(title.into()),
            ..Default::default()
        });
        issues
    }

    async fn say(b: &mut Bridge, fx: &mut mpsc::Receiver<CmdFx>, ts: &str, text: &str) {
        b.on_inbound(&in_thread(ts, text)).await;
        while let Ok(Some(f)) = tokio::time::timeout(Duration::from_millis(100), fx.recv()).await {
            b.on_cmd_fx(f).await;
        }
        settle().await;
    }

    /// What the agent was (or is being) given for this message.
    fn given_for(b: &Bridge, ts: &str) -> String {
        let all = b.ledger.undisposed(&ThreadKey::new("C1", ROOT));
        all.into_iter().find(|(id, _)| id == ts).map(|(_, e)| e).expect("handed over")
    }

    fn open_issue() -> done_check::Look {
        done_check::Look::Open { state: "In Progress".into() }
    }

    fn marked_done(slack: &FakeChat) -> bool {
        slack.calls().contains(&format!("react C1 {ROOT} white_check_mark"))
    }

    /// `done` with no agent running, the thread's issue open: the thread does not end. The agent is
    /// started again on its conversation, with the `done` and what to make of it.
    #[tokio::test]
    async fn done_with_the_issue_open_wakes_the_agent_instead_of_ending() {
        let (d, slack, agent, _clock) = flow_deps("done-open");
        let (mut b, mut fx) = Bridge::for_test(d);
        rested_thread(&mut b, "WORK-7 the slide", open_issue());
        say(&mut b, &mut fx, "1782000000.000200", "done").await;
        assert!(!marked_done(&slack), "{:?}", slack.calls());
        assert_eq!(agent.spawned.lock().unwrap().len(), 1, "woken once");
        let given = given_for(&b, "1782000000.000200");
        assert!(given.contains("WORK-7") && given.contains("(state: In Progress)") && given.contains("holds_done"), "{given}");
        assert_eq!(b.threads.get(ROOT).unwrap().done_check, Some(done_check::DoneCheck::Asked));
    }

    /// Told what is left, the person writes `done` again: the thread ends, and says the issue stays open.
    #[tokio::test]
    async fn a_second_done_after_hearing_what_is_left_ends_the_thread() {
        let (d, slack, _agent, _clock) = flow_deps("done-twice");
        let (mut b, mut fx) = Bridge::for_test(d);
        rested_thread(&mut b, "WORK-7 the slide", open_issue());
        say(&mut b, &mut fx, "1782000000.000200", "done").await;
        let sid = b.threads.get(ROOT).unwrap().agent_id.clone().unwrap();
        let mut left = dispo("reply", &["1782000000.000200"], Some("the names are not in yet"), &sid);
        left.channel_id = "C1".into();
        left.body.as_mut().unwrap().holds_done = Some(done_check::Holds::Ends);
        b.on_disposition(left).await;
        assert_eq!(b.threads.get(ROOT).unwrap().done_check, Some(done_check::DoneCheck::Told));
        say(&mut b, &mut fx, "1782000000.000300", "done").await;
        b.run_drains().await;
        settle().await;
        let calls = slack.calls();
        assert!(marked_done(&slack), "{calls:?}");
        assert!(calls.iter().any(|c| c.contains("WORK-7 is still open in Linear (In Progress).")), "{calls:?}");
        assert_eq!(b.threads.get(ROOT).unwrap().done_check, None);
    }

    /// What is left is something the person was asked to do: their next `done` means they did it, so it
    /// goes to the agent. And what they were told holds only while it is the last thing said — after
    /// another reply from the agent, `done` is looked at afresh.
    #[tokio::test]
    async fn a_second_done_goes_to_the_agent_when_it_may_mean_i_did_it() {
        for (n, holds, later) in [("todo", done_check::Holds::DidIt, false), ("later", done_check::Holds::Ends, true)] {
            let (d, slack, agent, _clock) = flow_deps(&format!("done-did-it-{n}"));
            let (mut b, mut fx) = Bridge::for_test(d);
            let issues = rested_thread(&mut b, "WORK-7 the slide", open_issue());
            b.done_answered(ROOT, Some(holds), true, &LogCtx::default());
            if later {
                b.done_answered(ROOT, None, false, &LogCtx::default());
                assert_eq!(b.threads.get(ROOT).unwrap().done_check, Some(done_check::DoneCheck::Told), "a reaction says nothing new");
                b.done_answered(ROOT, None, true, &LogCtx::default());
            }
            say(&mut b, &mut fx, "1782000000.000200", "done").await;
            assert!(!marked_done(&slack), "{n}: {:?}", slack.calls());
            assert_eq!(agent.spawned.lock().unwrap().len(), 1, "{n}");
            assert_eq!(issues.1.load(std::sync::atomic::Ordering::Relaxed), 1, "{n}");
            assert!(given_for(&b, "1782000000.000200").contains("did it"), "{n}");
        }
    }

    /// Told what is left, the person asks for it instead: the agent hears both readings, and a later
    /// `done` is looked at afresh (it does not end the thread on the strength of the old one).
    #[tokio::test]
    async fn another_message_after_hearing_what_is_left_starts_over() {
        let (d, slack, _agent, _clock) = flow_deps("done-then-words");
        let (mut b, mut fx) = Bridge::for_test(d);
        rested_thread(&mut b, "WORK-7 the slide", open_issue());
        b.set_done_check(ROOT, Some(done_check::DoneCheck::Told), &LogCtx::default());
        say(&mut b, &mut fx, "1782000000.000200", "put the names in").await;
        let given = given_for(&b, "1782000000.000200");
        assert!(given.contains(done_check::TOLD_NOTE), "{given}");
        assert_eq!(b.threads.get(ROOT).unwrap().done_check, None);
        assert!(!marked_done(&slack));
    }

    /// The agent the first `done` woke is gone without an answer (a crash, a sign-in that ran out):
    /// the next `done` ends the thread rather than trying for ever.
    #[tokio::test]
    async fn done_ends_the_thread_when_the_agent_it_woke_never_answered() {
        let (d, slack, _agent, _clock) = flow_deps("done-unanswered");
        let (mut b, mut fx) = Bridge::for_test(d);
        rested_thread(&mut b, "WORK-7 the slide", open_issue());
        b.set_done_check(ROOT, Some(done_check::DoneCheck::Asked), &LogCtx::default());
        say(&mut b, &mut fx, "1782000000.000200", "done").await;
        assert!(marked_done(&slack), "{:?}", slack.calls());
    }

    /// `done` ends the thread at once when nothing holds it: the issue is closed, the name is not an
    /// issue, the check is off, or the issue cannot be read (then the last line says so).
    #[tokio::test]
    async fn done_ends_the_thread_when_no_open_issue_holds_it() {
        use done_check::Look;
        for (n, title, look, asked, line) in [
            ("closed", "WORK-7 the slide", Look::Closed, 1, None),
            ("missing", "UTF-8 the slide", Look::Missing, 1, None),
            ("off", "WORK-7 the slide", Look::Off, 1, None),
            ("none", "the slide of WORK-7", open_issue(), 0, None),
            ("unread", "WORK-7 the slide", Look::Unreadable { why: "timed out".into() }, 1, Some("Linear could not be read, so WORK-7 may still be open.")),
        ] {
            let (d, slack, agent, _clock) = flow_deps(&format!("done-ends-{n}"));
            let (mut b, mut fx) = Bridge::for_test(d);
            let issues = rested_thread(&mut b, title, look);
            say(&mut b, &mut fx, "1782000000.000200", "done").await;
            let calls = slack.calls();
            assert!(marked_done(&slack), "{n}: {calls:?}");
            assert!(agent.spawned.lock().unwrap().is_empty(), "{n}: nobody is woken");
            assert_eq!(issues.1.load(std::sync::atomic::Ordering::Relaxed), asked, "{n}");
            let said = calls.iter().find(|c| c.contains("Thread done")).expect("the last line");
            match line {
                Some(l) => assert!(said.contains(l), "{n}: {said}"),
                None => assert!(said.ends_with("To continue, write here again."), "{n}: {said}"),
            }
        }
    }

    /// The account is at its usage limit: nobody can be asked what is left, so agentgw says the issue
    /// is open and the next `done` ends the thread (it is not kept until the reset).
    #[tokio::test]
    async fn done_at_the_usage_limit_says_so_and_the_next_one_ends_the_thread() {
        let (d, slack, agent, clock) = flow_deps("done-limited");
        let (mut b, mut fx) = Bridge::for_test(d);
        rested_thread(&mut b, "WORK-7 the slide", open_issue());
        b.limited_until_ms = crate::clock::Clock::now_ms(clock.as_ref()) + 3_600_000;
        say(&mut b, &mut fx, "1782000000.000200", "done").await;
        let calls = slack.calls();
        assert!(calls.iter().any(|c| c.contains("usage limit") && c.contains("write `done` again")), "{calls:?}");
        assert!(agent.spawned.lock().unwrap().is_empty() && !marked_done(&slack));
        say(&mut b, &mut fx, "1782000000.000300", "done").await;
        assert!(marked_done(&slack), "{:?}", slack.calls());
    }

    /// The next process on the same state, `later` ms after now. Its posts from before that are old.
    fn next_process(path: &std::path::Path, agent: &Arc<FakeAgent>, clock: &Arc<FakeClock>, later: u64) -> (Bridge, mpsc::Receiver<CmdFx>, mpsc::Receiver<DeliveryDone>, Arc<FakeChat>) {
        clock.advance(later);
        let slack = Arc::new(FakeChat::in_channels(&[("C1", "hub"), ("C_ADMIN", "claude-admin")]));
        let ((b, fx), deliv) = Bridge::for_test_with_deliveries(Deps {
            slack: slack.clone(),
            agent: agent.clone(),
            clock: clock.clone(),
            dir: crate::state_dir::StateDir::at(path.to_path_buf()),
        });
        (b, fx, deliv, slack)
    }

    /// A `done` still waiting to reach its agent when the process restarts reaches it after the
    /// restart. It was dropped there as a command that came too late, though it had been taken
    /// minutes before (2026-12-23: the thread never ended).
    #[tokio::test]
    async fn a_done_waiting_for_its_agent_survives_a_restart() {
        let (d, _slack, agent, clock) = flow_deps("done-restart-queued");
        let path = d.dir.path().to_path_buf();
        let ((mut b, _fx), _deliv) = Bridge::for_test_with_deliveries(d);
        running_thread(&mut b, &agent).await;
        agent.hold_deliveries();
        b.on_inbound(&in_thread("1782000000.000200", "stuck")).await;
        b.on_inbound(&in_thread("1782000000.000300", "done")).await;
        b.save_ledger();
        b.flush_pending_to_disk(&LogCtx::default());
        for _ in 0..9 {
            agent.release_delivery();
        }

        let (mut next, _fx, mut deliv, _) = next_process(&path, &agent, &clock, 261_000);
        next.start_up_before_posts().await;
        settle_deliveries(&mut next, &mut deliv).await;
        let given = agent.delivered.lock().unwrap().clone();
        let dones: Vec<_> = given.iter().filter(|(_, t)| t.contains("\ndone\n")).collect();
        assert_eq!(dones.len(), 1, "{given:?}");
        assert!(dones[0].1.contains(crate::agent::DONE_NOTE), "{given:?}");
    }

    /// The same, but the agent is gone after the restart (the machine rebooted): the thread ends.
    #[tokio::test]
    async fn a_done_left_waiting_ends_the_thread_when_the_agent_is_gone_after_the_restart() {
        let (d, _slack, agent, clock) = flow_deps("done-restart-gone");
        let path = d.dir.path().to_path_buf();
        let (mut b, _fx) = Bridge::for_test(d);
        rested_thread(&mut b, "the slide", done_check::Look::Off);
        b.threads.enqueue_pending(ROOT, "C1", &in_thread("1782000000.000200", "done"));
        b.threads.save().unwrap();
        let (mut next, _fx, _deliv, slack) = next_process(&path, &agent, &clock, 261_000);
        agent.histories.lock().unwrap().push("11111111-1111-4111-8111-111111111111".into());
        next.start_up_before_posts().await;
        settle().await;
        assert!(marked_done(&slack), "{:?}", slack.calls());
    }

    /// A `done` written while no process was listening comes in after the restart, and counts. Not when
    /// the old process had already taken it, nor when the thread went on after it. `exit` is still too late.
    #[tokio::test]
    async fn a_done_written_during_a_restart_counts_once() {
        for (n, word, taken, last, ends) in [
            ("gap", "done", None, None, true),
            ("after-older", "done", None, Some("1782000000.000150"), true),
            ("taken", "done", Some("1782000000.000200"), None, false),
            ("went-on", "done", None, Some("1782000000.000300"), false),
            ("exit", "exit", None, None, false),
        ] {
            let (d, _slack, agent, clock) = flow_deps(&format!("done-gap-{n}"));
            let path = d.dir.path().to_path_buf();
            let (mut b, _fx) = Bridge::for_test(d);
            rested_thread(&mut b, "the slide", done_check::Look::Off);
            let e = b.threads.entries.get_mut(ROOT).unwrap();
            e.done_seen = taken.map(str::to_string);
            e.last_ts = last.map(str::to_string);
            b.threads.save().unwrap();
            let (mut next, _fx, _deliv, slack) = next_process(&path, &agent, &clock, 5_000);
            next.on_inbound(&in_thread("1782000000.000200", word)).await;
            settle().await;
            assert_eq!(marked_done(&slack), ends, "{n}: {:?}", slack.calls());
            assert!(ends || !slack.calls().iter().any(|c| c.contains("ession exited")), "{n}: {:?}", slack.calls());
        }
    }

    /// `done` written while the process steps down is left to the next one, and one whose issue was
    /// still being looked up is saved too: ending the thread takes longer than this process has.
    #[tokio::test]
    async fn a_done_taken_while_stepping_down_or_being_looked_up_goes_to_the_next_process() {
        for stepping_down in [true, false] {
            let (d, slack, agent, clock) = flow_deps(&format!("done-stepping-{stepping_down}"));
            let path = d.dir.path().to_path_buf();
            let (mut b, _fx) = Bridge::for_test(d);
            rested_thread(&mut b, "WORK-7 the slide", done_check::Look::Closed);
            b.threads.save().unwrap();
            b.restarting = stepping_down;
            // The looked-up answer comes back on `_fx`, which this process never reads again
            b.on_inbound(&in_thread("1782000000.000200", "done")).await;
            settle().await;
            assert!(!marked_done(&slack));
            b.flush_pending_to_disk(&LogCtx::default());
            assert_eq!(b.threads.threads_with_pending(), vec![ROOT.to_string()], "stepping down: {stepping_down}");

            let (mut next, mut fx, _deliv, slack) = next_process(&path, &agent, &clock, 5_000);
            agent.histories.lock().unwrap().push("11111111-1111-4111-8111-111111111111".into());
            next.issues = Some(Arc::new(FakeIssues(done_check::Look::Closed, Default::default())));
            next.start_up_before_posts().await;
            while let Ok(Some(f)) = tokio::time::timeout(Duration::from_millis(100), fx.recv()).await {
                next.on_cmd_fx(f).await;
            }
            settle().await;
            assert!(marked_done(&slack), "stepping down: {stepping_down}: {:?}", slack.calls());
        }
    }

    /// A thread being ended with `done` when the process goes down is ended before it goes.
    #[tokio::test]
    async fn a_thread_being_ended_is_ended_before_a_restart() {
        let (d, slack, agent, _clock) = flow_deps("done-restart-drain");
        let ((mut b, _fx), _deliv) = Bridge::for_test_with_deliveries(d);
        running_thread(&mut b, &agent).await;
        b.set_done_check(ROOT, Some(done_check::DoneCheck::Told), &LogCtx::default());
        b.on_inbound(&in_thread("1782000000.000200", "done")).await;
        assert!(!marked_done(&slack), "waits for the turn");
        assert!(b.finish_drains().await);
        settle().await;
        assert!(marked_done(&slack), "{:?}", slack.calls());
        assert!(!b.finish_drains().await, "nothing left");
    }

    /// What another agent or the gateway handed over is still theirs after a restart: it is not
    /// taken for a person's words, nor remembered as the thread's last message.
    #[tokio::test]
    async fn a_notice_left_waiting_is_not_a_persons_message_after_a_restart() {
        for (n, kind) in [("notice", crate::chat::DeliveryKind::Notice), ("reply", crate::chat::DeliveryKind::Reply), ("ask", crate::chat::DeliveryKind::Ask)] {
            let (d, _slack, agent, clock) = flow_deps(&format!("restart-from-agent-{n}"));
            let path = d.dir.path().to_path_buf();
            let ((mut b, _fx), _deliv) = Bridge::for_test_with_deliveries(d);
            b.on_inbound(&{ let mut m = channel_msg(ROOT, "U_OWNER", "<@U_BOT> fix the tests"); m.channel = "C_ADMIN".into(); m }).await;
            let sid = agent.spawned.lock().unwrap()[0].session_id.as_str().to_string();
            on_hook_user_prompt_for_test(&mut b, &sid).await;
            agent.hold_deliveries();
            let sent = agent_msg(ROOT, "1782000000.000300", "the machine went offline", kind);
            b.on_inbound(&sent).await;
            b.save_ledger();
            b.flush_pending_to_disk(&LogCtx::default());
            for _ in 0..9 {
                agent.release_delivery();
            }
            let saved = crate::bridge::state::Threads::load(&crate::state_dir::StateDir::at(path.clone())).drain_pending(ROOT);
            assert_eq!(saved.iter().map(|m| m.from_agent.clone()).collect::<Vec<_>>(), vec![sent.from_agent.clone()], "{n}");

            let (mut next, _fx, mut deliv, _) = next_process(&path, &agent, &clock, 5_000);
            next.start_up_before_posts().await;
            settle_deliveries(&mut next, &mut deliv).await;
            let e = next.threads.get(ROOT).unwrap();
            assert_eq!(e.last_ts.as_deref(), Some(ROOT), "{n}: {:?}", e.last_text);
            let given = agent.delivered.lock().unwrap().last().unwrap().1.clone();
            assert!(given.contains("went offline") && given.contains("from_channel=\"C_LAN\""), "{n}: {given}");
        }
    }

    /// The agent sits at a screen it cannot leave, and the person's last word was `done`: when the
    /// agent is closed for want of an answer, the thread ends rather than losing the `done` with the
    /// queue. Words written after the `done` keep the thread open.
    #[tokio::test]
    async fn a_done_waiting_behind_a_dialog_ends_the_thread_when_the_agent_is_closed() {
        for (n, after, ends) in [("last", None, true), ("more", Some("wait, one more thing"), false)] {
            let (d, slack, agent, clock) = flow_deps(&format!("done-dialog-{n}"));
            let ((mut b, mut fx), _deliv) = Bridge::for_test_with_deliveries(d);
            running_thread(&mut b, &agent).await;
            b.threads.entries.get_mut(ROOT).unwrap().title = Some("WORK-7 the slide".into());
            b.issues = Some(Arc::new(FakeIssues(open_issue(), Default::default())));
            *agent.dialog.lock().unwrap() = Some(crate::agent::Dialog {
                title: "This session belongs to another account".into(),
                footer: "Enter to confirm".into(),
                options: vec!["Copy it".into(), "Exit".into()],
                details: vec![String::new(), String::new()],
                asked: false,
                context: Vec::new(),
                selected: 0,
            });
            agent.hold_deliveries();
            b.on_inbound(&in_thread("1782000000.000200", "done")).await;
            if let Some(t) = after {
                b.on_inbound(&in_thread("1782000000.000300", t)).await;
            }
            b.stall.clear();
            clock.advance(30_000);
            b.dialog_tick().await;
            assert!(!b.dialog_pending.is_empty(), "{n}: the dialog was not offered");
            clock.advance(31 * 60_000);
            b.dialog_tick().await;
            while let Ok(Some(f)) = tokio::time::timeout(Duration::from_millis(100), fx.recv()).await {
                b.on_cmd_fx(f).await;
            }
            settle().await;
            for _ in 0..5 {
                agent.release_delivery();
            }
            assert_eq!(marked_done(&slack), ends, "{n}: {:?}", slack.calls());
            assert_eq!(slack.calls().iter().any(|c| c.contains("WORK-7 is still open in Linear")), ends, "{n}");
            assert_eq!(agent.spawned.lock().unwrap().len(), 1, "{n}: nobody is woken");
        }
    }

    /// The asker closing a thread: finished (`done`, an older gateway's empty text too) gets ✅,
    /// given up (`canceled`) does not. The gateway said who closed it, so nothing more is posted.
    #[tokio::test]
    async fn the_asker_ending_a_thread_marks_it_done_only_when_finished() {
        for (text, check) in [("", true), (crate::chat::END_CANCELED, false)] {
            let (d, slack, _agent, _clock) = flow_deps(&format!("ask-end-{}", if check { "done" } else { "cancel" }));
            let (mut b, _fx) = Bridge::for_test(d);
            b.on_inbound(&agent_msg(ROOT, ROOT, "check it", crate::chat::DeliveryKind::Ask)).await;
            b.on_inbound(&agent_msg(ROOT, "1782000000.000700", text, crate::chat::DeliveryKind::End)).await;
            b.run_drains().await;
            settle().await;
            let calls = slack.calls();
            assert_eq!(calls.contains(&format!("react C_ADMIN {ROOT} white_check_mark")), check, "{text:?}: {calls:?}");
            assert!(!calls.iter().any(|c| c.contains("session.") || c.contains("Thanks for your work")), "{calls:?}");
            assert!(calls.contains(&format!("status C_ADMIN {ROOT} closed")), "it really ended: {calls:?}");
        }
    }

    /// `end_session`: the agent ends itself. The asker hears it ended, the thread says so in the
    /// words `done` / `exit` use (through the gateway, which posts it with what closed with it), and
    /// `done` marks it; `ended` does not.
    #[tokio::test]
    async fn the_agent_ends_its_own_session() {
        for (kind, check, line) in [
            ("end_done", true, "Thread done and session exited. To continue, write here again."),
            ("end", false, "Session exited. To continue, write here again."),
        ] {
            let (d, slack, _agent, _clock) = flow_deps(&format!("self-{kind}"));
            let (mut b, _fx) = Bridge::for_test(d);
            let (tx, mut up) = mpsc::unbounded_channel();
            b.ask_gateway = Some(tx);
            b.on_inbound(&agent_msg(ROOT, ROOT, "check it", crate::chat::DeliveryKind::Ask)).await;
            let sid = b.threads.get(ROOT).and_then(|e| e.agent_id.clone()).expect("an agent");
            // The tool gives no thread: it is found from the session
            let mut d = dispo(kind, &[], None, &sid);
            d.channel_id = String::new();
            d.thread_ts = None;
            b.on_disposition(d).await;
            assert!(replies_up(&mut up).iter().any(|(o, _)| o == "exited"), "{kind}");
            b.run_drains().await;
            settle().await;
            let calls = slack.calls();
            let farewell = std::iter::from_fn(|| up.try_recv().ok()).find_map(|f| match f {
                crate::bridge::gateway::link::LinkFrame::Farewell { channel, thread_ts, line, done } => Some((channel, thread_ts, line, done)),
                _ => None,
            });
            assert_eq!(farewell, Some(("C_ADMIN".to_string(), ROOT.to_string(), line.to_string(), check)), "{kind}");
            assert!(!calls.iter().any(|c| c.starts_with(&format!("post C_ADMIN {ROOT} "))), "the gateway posts it: {calls:?}");
            assert_eq!(calls.contains(&format!("react C_ADMIN {ROOT} white_check_mark")), check, "{kind}: {calls:?}");
            assert!(calls.contains(&format!("status C_ADMIN {ROOT} closed")), "{kind}: {calls:?}");
            assert!(b.threads.get(ROOT).is_some(), "the thread stays, as after exit");
        }
    }

    /// The changes of the ✅ on ROOT's first post, in order: `+` put on, `-` taken off.
    fn checks(slack: &FakeChat, channel: &str) -> String {
        let (on, off) = (format!("react {channel} {ROOT} white_check_mark"), format!("unreact {channel} {ROOT} white_check_mark"));
        slack.calls().iter().filter_map(|c| if *c == on { Some('+') } else if *c == off { Some('-') } else { None }).collect()
    }

    fn on_record_as_done(b: &Bridge, channel: &str) -> bool {
        b.activity.lock().unwrap().marks.get(&ThreadKey::new(channel, ROOT)).done.is_some()
    }

    /// Written in again, a done thread loses its ✅ along with its place among the done ones on the
    /// Home; the next `done` brings both back. Commands alone change neither.
    #[tokio::test]
    async fn a_done_thread_written_in_again_loses_its_check_until_the_next_done() {
        let (d, slack, agent, clock) = flow_deps("uncheck");
        let (mut b, mut fx) = Bridge::for_test(d);
        rested_thread(&mut b, "the slide", done_check::Look::Closed);
        say(&mut b, &mut fx, "1782000000.000200", "done").await;
        assert_eq!((checks(&slack, "C1").as_str(), on_record_as_done(&b, "C1")), ("+", true));
        for (ts, word) in [("1782000000.000210", "status"), ("1782000000.000220", "exit")] {
            say(&mut b, &mut fx, ts, word).await;
            assert_eq!((checks(&slack, "C1").as_str(), on_record_as_done(&b, "C1")), ("+", true), "{word}");
        }
        // Slack says it is there already
        say(&mut b, &mut fx, "1782000000.000230", "done").await;
        assert_eq!((checks(&slack, "C1").as_str(), on_record_as_done(&b, "C1")), ("++", true));
        say(&mut b, &mut fx, "1782000000.000300", "one more thing").await;
        assert_eq!((checks(&slack, "C1").as_str(), on_record_as_done(&b, "C1")), ("++-", false));
        assert!(given_for(&b, "1782000000.000300").contains("one more thing"));
        assert_eq!(agent.spawned.lock().unwrap().len(), 1);
        // Asked of Slack once, not at every post
        say(&mut b, &mut fx, "1782000000.000400", "and this").await;
        assert_eq!(checks(&slack, "C1"), "++-");
        let key = ThreadKey::new("C1", ROOT);
        b.end_agent("C1", &key, ROOT, &LogCtx::default(), None, None, true).await;
        clock.advance(60 * 60_000); // its turn is not waited for any longer
        b.run_drains().await;
        settle().await;
        assert_eq!((checks(&slack, "C1").as_str(), on_record_as_done(&b, "C1")), ("++-+", true));
    }

    /// The same when another channel's Claude goes on in a thread it had closed as done.
    #[tokio::test]
    async fn a_request_that_goes_on_after_done_loses_its_check() {
        let (d, slack, _agent, _clock) = flow_deps("uncheck-ask");
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_inbound(&agent_msg(ROOT, ROOT, "check it", crate::chat::DeliveryKind::Ask)).await;
        settle().await;
        assert_eq!(checks(&slack, "C_ADMIN"), "", "a thread just opened has nothing to take off");
        b.on_inbound(&agent_msg(ROOT, "1782000000.000700", "", crate::chat::DeliveryKind::End)).await;
        b.run_drains().await;
        b.on_inbound(&agent_msg(ROOT, "1782000000.000800", "one more", crate::chat::DeliveryKind::Ask)).await;
        settle().await;
        assert_eq!((checks(&slack, "C_ADMIN").as_str(), on_record_as_done(&b, "C_ADMIN")), ("+-", false));
    }

    /// A ✅ from before a restart comes off too, also one the record knows nothing of: the thread was
    /// written in again while agentgw still left it there.
    #[tokio::test]
    async fn a_check_from_an_earlier_process_comes_off() {
        for on_record in [true, false] {
            let (d, slack, _agent, _clock) = flow_deps(&format!("uncheck-restart-{on_record}"));
            let (mut b, mut fx) = Bridge::for_test(d);
            rested_thread(&mut b, "the slide", done_check::Look::Closed);
            if on_record {
                b.activity.lock().unwrap().marks.ended(&ThreadKey::new("C1", ROOT), true, 9);
            }
            say(&mut b, &mut fx, "1782000000.000300", "one more thing").await;
            assert_eq!(checks(&slack, "C1"), "-", "on record: {on_record}");
        }
    }

    /// Slack refusing to take the ✅ off does not keep the message from the agent.
    #[tokio::test]
    async fn a_check_that_stays_does_not_hold_up_the_message() {
        let (mut d, _slack, agent, _clock) = flow_deps("uncheck-refused");
        let refusing = Arc::new(FakeChat::failing());
        d.slack = refusing.clone();
        let (mut b, mut fx) = Bridge::for_test(d);
        rested_thread(&mut b, "the slide", done_check::Look::Closed);
        b.activity.lock().unwrap().marks.ended(&ThreadKey::new("C1", ROOT), true, 9);
        say(&mut b, &mut fx, "1782000000.000300", "one more thing").await;
        assert_eq!(checks(&refusing, "C1"), "-");
        assert!(given_for(&b, "1782000000.000300").contains("one more thing"));
        assert_eq!(agent.spawned.lock().unwrap().len(), 1);
    }

    /// A ✅ Slack refuses does not stop the ending: the farewell goes out all the same.
    #[tokio::test]
    async fn a_refused_check_does_not_stop_the_exit() {
        let (mut d, _slack, _agent, _clock) = flow_deps("exit-check-refused");
        let refusing = Arc::new(FakeChat::failing());
        d.slack = refusing.clone();
        let (mut b, _fx) = Bridge::for_test(d);
        let mut bye = channel_msg("1782000000.000810", "U_OWNER", "done");
        bye.channel = "C_ADMIN".into();
        bye.thread_ts = Some("1782000000.000710".into());
        b.threads.upsert("1782000000.000710", crate::bridge::state::ThreadEntry::default());
        b.on_inbound(&bye).await;
        settle().await;
        let calls = refusing.calls();
        assert!(calls.iter().any(|c| c.starts_with("react C_ADMIN 1782000000.000710 white_check_mark")), "{calls:?}");
        assert!(calls.iter().any(|c| c.starts_with("post C_ADMIN 1782000000.000710")), "farewell posted: {calls:?}");
    }

    #[tokio::test]
    async fn a_request_settled_without_a_reply_tells_the_asker() {
        let (mut b, mut up, _sid) = asked_thread("ask-settled").await;
        b.settle_told(&ThreadKey::new("C_ADMIN", ROOT));
        assert_eq!(replies_up(&mut up).first().map(|(o, _)| o.clone()), Some("failed".to_string()));
    }

    #[tokio::test]
    async fn deleting_a_follow_up_request_tells_the_asker_it_was_cancelled() {
        let (mut b, mut up, sid) = asked_thread("ask-follow-gone").await;
        b.on_disposition(dispo("reply", &[ROOT], Some("first done"), &sid)).await;
        let _ = replies_up(&mut up);
        let more = "1782000000.000950";
        b.on_inbound(&agent_msg(ROOT, more, "one more thing", crate::chat::DeliveryKind::Ask)).await;
        let mut gone = channel_msg("1782000000.000991", "U_OWNER", "");
        gone.channel = "C_ADMIN".into();
        gone.thread_ts = Some(ROOT.into());
        gone.deleted_ts = Some(more.into());
        b.on_inbound(&gone).await;
        let said = replies_up(&mut up);
        assert_eq!(said.iter().map(|(o, _)| o.as_str()).collect::<Vec<_>>(), vec!["cancelled"], "{said:?}");
        assert!(b.ledger.from_agent_ids(&ThreadKey::new("C_ADMIN", ROOT)).is_empty());
    }

    #[tokio::test]
    async fn deleting_the_asked_threads_root_tells_the_asker() {
        let (mut b, mut up, _sid) = asked_thread("ask-root-gone").await;
        let mut gone = channel_msg("1782000000.000990", "U_OWNER", "");
        gone.channel = "C_ADMIN".into();
        gone.thread_ts = Some(ROOT.into());
        gone.deleted_ts = Some(ROOT.into());
        b.on_inbound(&gone).await;
        assert_eq!(replies_up(&mut up).first().map(|(o, _)| o.clone()), Some("deleted".to_string()));
    }

    #[tokio::test]
    async fn passing_a_request_on_draws_the_progress_card_one_last_time() {
        let (d, slack, _agent, _clock) = flow_deps("ask-sticky");
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_inbound(&agent_msg(ROOT, ROOT, "check it", crate::chat::DeliveryKind::Ask)).await;
        let sid = b.threads.get(ROOT).and_then(|e| e.agent_id.clone()).expect("an agent");
        let key = ThreadKey::new("C_ADMIN", ROOT);
        let none = Default::default();
        b.sticky.upsert_tool(&key, "t1", "Bash", "uptime", slack::ToolStatus::Pending, &none, &serde_json::Value::Null);
        b.sticky.set_posted(&key, "1782000000.000700");
        b.sticky.upsert_tool(&key, "t1", "Bash", "uptime", slack::ToolStatus::Done, &none, &serde_json::Value::Null);
        b.on_disposition(dispo("ask", &[ROOT], None, &sid)).await;
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            slack.calls().iter().any(|c| c.starts_with("update_blocks C_ADMIN 1782000000.000700 ")),
            "the card is drawn finished, not left running: {:?}",
            slack.calls()
        );
    }

    #[tokio::test]
    async fn moving_an_asked_thread_keeps_the_link_and_tells_nobody() {
        let (mut b, mut up, sid) = asked_thread("ask-cd").await;
        b.on_disposition(dispo("ask", &[ROOT], None, &sid)).await; // an answer is owed
        b.give_up_thread("C_ADMIN", ROOT, "pve", "/srv").await;
        assert!(replies_up(&mut up).is_empty(), "a move is not a dead end");
        let row = b.threads.get(ROOT).cloned().expect("the row stays");
        assert_eq!(row.asked_from.map(|a| a.channel), Some("C_LAN".to_string()));
        assert_eq!(row.ask_owed, vec![ROOT.to_string()]);
    }

    #[tokio::test]
    async fn a_reply_without_ids_still_answers_the_ask() {
        let (mut b, mut up, sid) = asked_thread("ask-noids").await;
        b.on_disposition(dispo("reply", &[], Some("all done"), &sid)).await;
        assert_eq!(replies_up(&mut up), vec![("reply".to_string(), "all done".to_string())]);
    }

    #[tokio::test]
    async fn choosing_not_to_reply_tells_the_asker() {
        let (mut b, mut up, sid) = asked_thread("ask-noreply").await;
        b.on_disposition(dispo("no_reply", &[ROOT], Some("not for me"), &sid)).await;
        let got = replies_up(&mut up);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "no_reply");
        assert!(got[0].1.contains("not for me"), "{got:?}");
    }

    #[tokio::test]
    async fn a_failed_turn_tells_the_asker() {
        let (mut b, mut up, sid) = asked_thread("ask-failed").await;
        b.on_hook(HookEvent {
            kind: "error".into(),
            session_id: sid,
            payload: serde_json::json!({"error_type": "billing_error"}),
            respond: None,
        })
        .await;
        let got = replies_up(&mut up);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].0, "failed");
    }

    #[tokio::test]
    async fn exit_sends_ask_ended_from_either_side() {
        let (mut b, mut up, _sid) = asked_thread("ask-exit-cmd").await;
        let mut bye = channel_msg("1782000000.000600", "U_OWNER", "exit");
        bye.channel = "C_ADMIN".into();
        bye.thread_ts = Some(ROOT.into());
        b.on_inbound(&bye).await;
        let mut ended = false;
        while let Ok(f) = up.try_recv() {
            if let crate::bridge::gateway::link::LinkFrame::AskEnded { channel, thread_ts, how, .. } = f {
                // It says what ended it, for the gateway's notice of what closed with the thread
                ended = channel == "C_ADMIN" && thread_ts == ROOT && how == "exit";
            }
        }
        assert!(ended, "the gateway hears the exit");
    }

    fn bash_perm(sid: &str) -> (HookEvent, tokio::sync::oneshot::Receiver<serde_json::Value>) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let ev = HookEvent {
            kind: "perm".into(),
            session_id: sid.to_string(),
            payload: serde_json::json!({"tool_name": "Bash", "tool_input": {"command": "rm -r build"}, "tool_use_id": "toolu_9"}),
            respond: Some(tx),
        };
        (ev, rx)
    }

    fn needs_human_up(rx: &mut mpsc::UnboundedReceiver<crate::bridge::gateway::link::LinkFrame>) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(f) = rx.try_recv() {
            match f {
                crate::bridge::gateway::link::LinkFrame::NeedsHuman { thread_ts, .. }
                | crate::bridge::gateway::link::LinkFrame::PermAsk { thread_ts, .. } => out.push(thread_ts),
                _ => {}
            }
        }
        out
    }

    #[tokio::test]
    async fn a_permission_prompt_in_an_asked_thread_raises_needs_human() {
        let (mut b, mut up, sid) = asked_thread("ask-perm").await;
        let (ev, _rx) = bash_perm(&sid);
        b.on_hook(ev).await;
        assert_eq!(needs_human_up(&mut up), vec![ROOT.to_string()]);
    }

    /// The notice says what the agent is stopped at and what to do -- a bare link told the Owner
    /// nothing. And **once per stop**: the permission button expiring into the agent's own screen
    /// for the same command raised it a second time two minutes later (a real machine, 2026-11-22).
    #[tokio::test]
    async fn a_permission_notice_says_what_and_comes_once_per_stop() {
        let (d, _slack, agent, clock) = flow_deps("ask-perm-once");
        let (mut b, _fx) = Bridge::for_test(d);
        let (tx, mut up) = mpsc::unbounded_channel();
        b.ask_gateway = Some(tx);
        b.on_inbound(&agent_msg(ROOT, ROOT, "check it", crate::chat::DeliveryKind::Ask)).await;
        let sid = b.threads.get(ROOT).and_then(|e| e.agent_id.clone()).expect("an agent");
        on_hook_user_prompt_for_test(&mut b, &sid).await;
        settle().await;
        let key = ThreadKey::new("C_ADMIN", ROOT);
        let notices = |up: &mut mpsc::UnboundedReceiver<crate::bridge::gateway::link::LinkFrame>| -> Vec<(String, String)> {
            std::iter::from_fn(|| up.try_recv().ok())
                .filter_map(|f| match f {
                    crate::bridge::gateway::link::LinkFrame::NeedsHuman { what, todo, .. }
                    | crate::bridge::gateway::link::LinkFrame::PermAsk { what, todo, .. } => Some((what, todo)),
                    _ => None,
                })
                .collect()
        };

        b.on_progress(Some(&key), &serde_json::json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_use_id": "toolu_9", "tool_input": {"command": "rm -r build"}}));
        let (ev, _rx) = bash_perm(&sid);
        b.on_hook(ev).await;
        let first = notices(&mut up);
        assert_eq!(first.len(), 1, "{first:?}");
        assert!(first[0].0.contains("Bash") && first[0].0.contains("`rm -r build`"), "{first:?}");
        assert!(first[0].1.contains("Allow or Deny"), "{first:?}");

        // Nobody clicks: the button expires and Claude Code shows its own screen for the same command
        clock.advance(130_000);
        b.expire_perm_prompts().await;
        *agent.dialog.lock().unwrap() = Some(crate::agent::Dialog {
            title: "rm -r build".into(),
            footer: "Esc to cancel".into(),
            options: vec!["Yes".into(), "No".into()],
            details: vec![String::new(), String::new()],
            asked: false,
            context: Vec::new(),
            selected: 0,
        });
        b.stall.clear();
        clock.advance(30_000);
        b.dialog_tick().await;
        assert_eq!(b.dialog_pending.len(), 1, "the screen is offered in the thread");
        assert!(notices(&mut up).is_empty(), "the same stop was announced twice");

        // The agent moves on and stops at another command: that is news
        *agent.dialog.lock().unwrap() = None;
        b.on_progress(Some(&key), &serde_json::json!({"hook_event_name": "PostToolUse", "tool_name": "Bash", "tool_use_id": "toolu_9", "tool_input": {"command": "rm -r build"}, "tool_response": {}}));
        b.on_progress(Some(&key), &serde_json::json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_use_id": "toolu_10", "tool_input": {"command": "cargo clean"}}));
        let (tx2, _rx2) = tokio::sync::oneshot::channel();
        b.on_hook(HookEvent {
            kind: "perm".into(),
            session_id: sid.clone(),
            payload: serde_json::json!({"tool_name": "Bash", "tool_input": {"command": "cargo clean"}, "tool_use_id": "toolu_10"}),
            respond: Some(tx2),
        })
        .await;
        let next = notices(&mut up);
        assert_eq!(next.len(), 1, "{next:?}");
        assert!(next[0].0.contains("`cargo clean`"), "{next:?}");
    }

    #[tokio::test]
    async fn a_thread_nobody_asked_raises_nothing() {
        let (d, _slack, agent, _clock) = flow_deps("ask-perm-none");
        let (mut b, _fx) = Bridge::for_test(d);
        let (tx, mut up) = mpsc::unbounded_channel();
        b.ask_gateway = Some(tx);
        let sid = running_thread(&mut b, &agent).await;
        let (ev, _rx) = bash_perm(&sid);
        b.on_hook(ev).await;
        assert!(needs_human_up(&mut up).is_empty());
    }

    #[tokio::test]
    async fn needs_human_on_a_reply_rides_on_the_reply_alone() {
        let (mut b, mut up, sid) = asked_thread("ask-reply-human").await;
        let mut d = dispo("reply", &[ROOT], Some("please approve the reboot"), &sid);
        d.body.as_mut().unwrap().needs_human = true;
        b.on_disposition(d).await;
        let frames: Vec<_> = std::iter::from_fn(|| up.try_recv().ok()).collect();
        assert!(frames.iter().any(|f| matches!(f, crate::bridge::gateway::link::LinkFrame::AgentReply { needs_human: true, .. })));
        assert!(!frames.iter().any(|f| matches!(f, crate::bridge::gateway::link::LinkFrame::NeedsHuman { .. })));
    }

    // ── Permission prompts the gateway answers ──────────────────────────────────

    fn perm_with(sid: &str, command: &str) -> (HookEvent, tokio::sync::oneshot::Receiver<serde_json::Value>) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let ev = HookEvent {
            kind: "perm".into(),
            session_id: sid.to_string(),
            // **No tool_use_id**: the permission hook did not carry one on a real machine (2026-11-23)
            payload: serde_json::json!({"tool_name": "Bash", "tool_input": {"command": command}}),
            respond: Some(tx),
        };
        (ev, rx)
    }

    /// The frames sent up so far: (conf id, closed_too) of each PermAsk, and everything else as text.
    fn perm_frames(up: &mut mpsc::UnboundedReceiver<crate::bridge::gateway::link::LinkFrame>) -> (Vec<(String, bool)>, Vec<String>) {
        let (mut asks, mut rest) = (Vec::new(), Vec::new());
        while let Ok(f) = up.try_recv() {
            match f {
                crate::bridge::gateway::link::LinkFrame::PermAsk { conf_id, closed_too, .. } => asks.push((conf_id, closed_too)),
                other => rest.push(format!("{other:?}")),
            }
        }
        (asks, rest)
    }

    fn gateway_says(conf: &str, allow: bool, lead: bool) -> slack::PermClick {
        slack::PermClick {
            req_id: conf.into(),
            action: if allow { slack::GW_ALLOW } else { slack::GW_DENY }.into(),
            by: "<#C_LAN>".into(),
            state: serde_json::json!({"req_id": "g1", "lead": lead, "reason": "scratch only", "channel": "C_ADMIN", "thread_ts": ROOT}),
            value: String::new(),
            message_ts: String::new(),
        }
    }

    #[tokio::test]
    async fn the_leads_allow_answers_the_prompt_it_may_decide() {
        let (mut b, mut up, sid) = asked_thread("lead-allow").await;
        let (ev, rx) = perm_with(&sid, "touch /tmp/claude-1000/wk195/ok");
        b.on_hook(ev).await;
        let (asks, _) = perm_frames(&mut up);
        assert_eq!(asks.len(), 1, "{asks:?}");
        b.on_perm_click(gateway_says(&asks[0].0, true, true)).await;
        assert!(rx.await.unwrap().to_string().contains("\"allow\""));
        let (_, rest) = perm_frames(&mut up);
        assert!(rest.iter().any(|f| f.contains("PermApplied") && f.contains("g1") && f.contains("Ok(")), "{rest:?}");
        assert!(b.lead_confs.is_empty());
    }

    /// A delete was the Owner's until 2026-12-06 21:31 JST; now agentgw decides nothing for the
    /// Owner on its own, and the asking agent may allow it.
    #[tokio::test]
    async fn the_lead_may_allow_a_delete() {
        let (mut b, mut up, sid) = asked_thread("lead-refused").await;
        let (ev, rx) = perm_with(&sid, "rm -r build");
        b.on_hook(ev).await;
        let (asks, _) = perm_frames(&mut up);
        b.on_perm_click(gateway_says(&asks[0].0, true, true)).await;
        assert!(rx.await.unwrap().to_string().contains("\"allow\""));
    }

    #[tokio::test]
    async fn past_the_hooks_wait_the_leads_answer_presses_the_screen() {
        let (d, _slack, agent, clock) = flow_deps("lead-screen");
        let (mut b, _fx) = Bridge::for_test(d);
        let (tx, mut up) = mpsc::unbounded_channel();
        b.ask_gateway = Some(tx);
        b.on_inbound(&agent_msg(ROOT, ROOT, "check it", crate::chat::DeliveryKind::Ask)).await;
        let sid = b.threads.get(ROOT).and_then(|e| e.agent_id.clone()).expect("an agent");
        on_hook_user_prompt_for_test(&mut b, &sid).await;
        settle().await;
        let (ev, _rx) = perm_with(&sid, "rm -rf /tmp/claude-1000/wk195/x");
        b.on_hook(ev).await;
        let (asks, _) = perm_frames(&mut up);
        clock.advance(130_000);
        b.expire_perm_prompts().await;
        *agent.dialog.lock().unwrap() = Some(crate::agent::Dialog {
            title: "Rule Bash(rm -rf /tmp/claude-1000/* *) from shared project settings overrides auto mode.".into(),
            footer: "Esc to cancel".into(),
            options: vec!["Yes".into(), "No".into()],
            details: vec![String::new(), String::new()],
            asked: false,
            context: Vec::new(),
            selected: 0,
        });
        // The watch finds the screen the expired prompt left: the same stop, still the Lead's
        // (on a real machine it was taken for a new prompt and sent to the Owner, 2026-11-23)
        b.stall.clear();
        clock.advance(30_000);
        b.dialog_tick().await;
        let (more, rest) = perm_frames(&mut up);
        assert!(more.is_empty() && !rest.iter().any(|f| f.contains("PermClosed")), "{more:?} {rest:?}");
        b.on_perm_click(gateway_says(&asks[0].0, true, true)).await;
        assert_eq!(*agent.answered.lock().unwrap(), vec![Some(0)]);
        let (more, rest) = perm_frames(&mut up);
        assert!(more.is_empty(), "the same rule's screen is not a new prompt: {more:?}");
        assert!(rest.iter().any(|f| f.contains("PermApplied") && f.contains("Yes")), "{rest:?}");
    }

    /// Claude Code's account screen in an asked thread: its rows go to the gateway with it, the
    /// Owner's pick on the gateway's notice presses that row, and "copy and continue" presses the
    /// confirmation after it too — one press, as the notice says (2026-12-11).
    #[tokio::test]
    async fn the_owners_pick_on_the_gateway_presses_the_row_and_the_copy_goes_through() {
        let (d, slack, agent, clock) = flow_deps("owner-pick");
        let (mut b, _fx) = Bridge::for_test(d);
        let (tx, mut up) = mpsc::unbounded_channel();
        b.ask_gateway = Some(tx);
        b.on_inbound(&agent_msg(ROOT, ROOT, "check it", crate::chat::DeliveryKind::Ask)).await;
        let sid = b.threads.get(ROOT).and_then(|e| e.agent_id.clone()).expect("an agent");
        on_hook_user_prompt_for_test(&mut b, &sid).await;
        settle().await;
        let copy_row = "Copy to alice@example.com (Example) and continue";
        *agent.dialog.lock().unwrap() = Some(crate::agent::Dialog {
            title: "This session belongs to another account".into(),
            footer: "Esc to exit".into(),
            options: vec!["Exit Claude Code".into(), "Change login".into(), copy_row.into()],
            details: vec![String::new(); 3],
            asked: false,
            context: vec!["Started as another account".into(), "Logged in as alice@example.com (Example)".into()],
            selected: 0,
        });
        b.stall.clear();
        clock.advance(30_000);
        b.dialog_tick().await;
        let mut sent = Vec::new();
        while let Ok(f) = up.try_recv() {
            sent.push(f);
        }
        let (conf, input) = sent
            .iter()
            .find_map(|f| match f {
                crate::bridge::gateway::link::LinkFrame::PermAsk { conf_id, input, .. } => Some((conf_id.clone(), input.clone())),
                _ => None,
            })
            .expect("the screen goes to the gateway");
        assert_eq!(input["rows"], serde_json::json!(["Exit Claude Code", "Change login", copy_row]));
        let mut pick = gateway_says(&conf, false, false);
        pick.by = "<@U_OWNER>".into();
        pick.state["pick"] = copy_row.into();
        b.on_perm_click(pick).await;
        assert_eq!(*agent.answered.lock().unwrap(), vec![Some(2)]);
        let (_, rest) = perm_frames(&mut up);
        assert!(rest.iter().any(|f| f.contains("PermApplied") && f.contains("Ok(") && f.contains("Copy to")), "{rest:?}");
        // The confirmation after it is pressed without asking anyone again
        *agent.dialog.lock().unwrap() = Some(crate::agent::Dialog {
            title: "Copy this session to alice@example.com (Example)?".into(),
            footer: "Esc to go back".into(),
            options: vec!["Continue".into(), "Go Back".into()],
            details: vec![String::new(); 2],
            asked: false,
            context: Vec::new(),
            selected: 0,
        });
        b.stall.clear();
        clock.advance(15_000);
        b.dialog_tick().await;
        settle().await;
        assert_eq!(*agent.answered.lock().unwrap(), vec![Some(2), Some(0)]);
        let (asks, _) = perm_frames(&mut up);
        assert!(asks.is_empty(), "nobody is asked about the confirmation: {asks:?}");
        assert!(slack.calls().iter().any(|p| p.contains("and continued, as the Owner chose")), "{:?}", slack.calls());
    }

    /// The same as a real machine on 2026-12-11 20:13 JST: the prompt was taken back after a
    /// restart, so it names the window otherwise than the screen watch does. One press of "copy
    /// and continue" still presses the confirmation after it, and the screen read that still shows
    /// that confirmation just after the press is not offered again.
    #[tokio::test]
    async fn one_press_copies_and_continues_even_for_a_prompt_taken_back_after_a_restart() {
        let (d, _slack, agent, clock) = flow_deps("owner-pick-adopted");
        let (mut b, _fx) = Bridge::for_test(d);
        let (tx, mut up) = mpsc::unbounded_channel();
        b.ask_gateway = Some(tx);
        b.on_inbound(&agent_msg(ROOT, ROOT, "check it", crate::chat::DeliveryKind::Ask)).await;
        let sid = b.threads.get(ROOT).and_then(|e| e.agent_id.clone()).expect("an agent");
        on_hook_user_prompt_for_test(&mut b, &sid).await;
        settle().await;
        let copy_row = "Copy to alice@example.com (Example) and continue";
        *agent.dialog.lock().unwrap() = Some(crate::agent::Dialog {
            title: "This session belongs to another account".into(),
            footer: "Esc to exit".into(),
            options: vec!["Exit Claude Code".into(), "Change login".into(), copy_row.into()],
            details: vec![String::new(); 3],
            asked: false,
            context: vec!["Started as another account".into(), "Logged in as alice@example.com (Example)".into()],
            selected: 0,
        });
        b.stall.clear();
        clock.advance(30_000);
        b.dialog_tick().await;
        let (asks, _) = perm_frames(&mut up);
        assert_eq!(asks.len(), 1, "{asks:?}");
        // Taken back after a restart: the record names the window by another name
        for p in b.dialog_pending.values_mut() {
            p.window = "agentgw-old-name".into();
        }
        b.stall.clear();
        let mut pick = gateway_says(&asks[0].0, false, false);
        pick.by = "<@U_OWNER>".into();
        pick.state["pick"] = copy_row.into();
        b.on_perm_click(pick).await;
        assert_eq!(*agent.answered.lock().unwrap(), vec![Some(2)]);
        let _ = perm_frames(&mut up);
        let confirm = crate::agent::Dialog {
            title: "Copy this session to alice@example.com (Example)?".into(),
            footer: "Esc to go back".into(),
            options: vec!["Continue".into(), "Go Back".into()],
            details: vec![String::new(); 2],
            asked: false,
            context: Vec::new(),
            selected: 0,
        };
        *agent.dialog.lock().unwrap() = Some(confirm);
        b.stall.clear();
        clock.advance(15_000);
        // A screen read that started before the press below, and is acted on after it (the
        // reading runs off the loop)
        let stale = b.read_dialog_screens().expect("due").await;
        b.dialog_watch_at_ms = 0;
        b.dialog_tick().await;
        settle().await;
        assert_eq!(*agent.answered.lock().unwrap(), vec![Some(2), Some(0)], "the confirmation is pressed too");
        b.decide_dialogs(stale).await;
        settle().await;
        let (asks, _) = perm_frames(&mut up);
        assert!(asks.is_empty(), "the confirmation just pressed is not caught again: {asks:?}");
        assert_eq!(agent.answered.lock().unwrap().len(), 2, "pressed once");
        assert!(b.dialog_pending.is_empty());
    }

    /// A row that is neither yes nor no, pressed in the agent's own thread, is told to the gateway
    /// as the row chosen — not as a denial (2026-12-11 17:44 JST).
    #[tokio::test]
    async fn a_choice_pressed_in_the_thread_is_told_as_chosen() {
        let (d, _slack, agent, clock) = flow_deps("thread-pick");
        let (mut b, _fx) = Bridge::for_test(d);
        let (tx, mut up) = mpsc::unbounded_channel();
        b.ask_gateway = Some(tx);
        b.on_inbound(&agent_msg(ROOT, ROOT, "check it", crate::chat::DeliveryKind::Ask)).await;
        let sid = b.threads.get(ROOT).and_then(|e| e.agent_id.clone()).expect("an agent");
        on_hook_user_prompt_for_test(&mut b, &sid).await;
        settle().await;
        *agent.dialog.lock().unwrap() = Some(crate::agent::Dialog {
            title: "This session belongs to another account".into(),
            footer: "Esc to exit".into(),
            options: vec!["Exit Claude Code".into(), "Change login".into(), "Copy to a@b (B) and continue".into()],
            details: vec![String::new(); 3],
            asked: false,
            context: Vec::new(),
            selected: 0,
        });
        b.stall.clear();
        clock.advance(30_000);
        b.dialog_tick().await;
        let _ = perm_frames(&mut up);
        let req = b.dialog_pending.keys().next().cloned().expect("the prompt in the thread");
        let owner = b.access.owner.clone();
        b.on_perm_click(slack::PermClick {
            req_id: req,
            action: "dlg-2".into(),
            by: owner,
            state: serde_json::Value::Null,
            value: String::new(),
            message_ts: String::new(),
        })
        .await;
        let (_, rest) = perm_frames(&mut up);
        let closed = rest.iter().find(|f| f.contains("PermClosed")).expect("the gateway is told");
        assert!(closed.contains("picked:Copy to a@b (B) and continue"), "{closed}");
    }

    /// An agent stopped while a confirmation is on its screen (its ask was closed): the prompt in
    /// the thread and the one the gateway holds are closed with it — left open, the Owner's
    /// buttons stayed and pressed nothing (2026-12-11).
    #[tokio::test]
    async fn stopping_the_agent_closes_the_confirmation_on_its_screen() {
        let (d, slack, agent, clock) = flow_deps("stop-closes");
        let (mut b, _fx) = Bridge::for_test(d);
        let (tx, mut up) = mpsc::unbounded_channel();
        b.ask_gateway = Some(tx);
        b.on_inbound(&agent_msg(ROOT, ROOT, "check it", crate::chat::DeliveryKind::Ask)).await;
        let sid = b.threads.get(ROOT).and_then(|e| e.agent_id.clone()).expect("an agent");
        on_hook_user_prompt_for_test(&mut b, &sid).await;
        settle().await;
        *agent.dialog.lock().unwrap() = Some(crate::agent::Dialog {
            title: "This session belongs to another account".into(),
            footer: "Esc to exit".into(),
            options: vec!["Exit Claude Code".into(), "Change login".into(), "Copy to a@b (B) and continue".into()],
            details: vec![String::new(); 3],
            asked: false,
            context: Vec::new(),
            selected: 0,
        });
        b.stall.clear();
        clock.advance(30_000);
        b.dialog_tick().await;
        let (asks, _) = perm_frames(&mut up);
        assert_eq!(asks.len(), 1, "{asks:?}");
        let key = ThreadKey::new("C_ADMIN", ROOT);
        b.terminate(&key, Some(&sid), None).await;
        assert!(b.dialog_pending.is_empty() && b.lead_confs.is_empty());
        let (_, rest) = perm_frames(&mut up);
        assert!(rest.iter().any(|f| f.contains("PermClosed") && f.contains("stopped")), "{rest:?}");
        assert!(slack.calls().iter().any(|c| c.contains("This Claude was stopped, so these buttons do nothing now.")), "{:?}", slack.calls());
    }

    #[tokio::test]
    async fn a_safety_check_on_the_screen_replaces_the_leads_prompt() {
        let (d, _slack, agent, clock) = flow_deps("lead-superseded");
        let (mut b, _fx) = Bridge::for_test(d);
        let (tx, mut up) = mpsc::unbounded_channel();
        b.ask_gateway = Some(tx);
        b.on_inbound(&agent_msg(ROOT, ROOT, "check it", crate::chat::DeliveryKind::Ask)).await;
        let sid = b.threads.get(ROOT).and_then(|e| e.agent_id.clone()).expect("an agent");
        on_hook_user_prompt_for_test(&mut b, &sid).await;
        settle().await;
        let (ev, _rx) = perm_with(&sid, "rm -rf /tmp/claude-1000/wk195/x");
        b.on_hook(ev).await;
        let (first, _) = perm_frames(&mut up);
        *agent.dialog.lock().unwrap() = Some(crate::agent::Dialog {
            title: "Dangerous rm operation on working directory or its ancestor: /tmp/claude-1000/wk195/x".into(),
            footer: "Esc to cancel".into(),
            options: vec!["Yes".into(), "No".into()],
            details: vec![String::new(), String::new()],
            asked: false,
            context: Vec::new(),
            selected: 0,
        });
        // Found the way it was on a real machine: a delivery refused by the screen (the watch
        // leaves a thread with an open prompt alone)
        let _ = clock;
        let window = b.workers.window_for(&sid);
        assert!(b.offer_dialog(&window, "C_ADMIN", ROOT, &LogCtx::default()).await);
        let (asks, rest) = perm_frames(&mut up);
        assert!(rest.iter().any(|f| f.contains("PermClosed") && f.contains(&first[0].0) && f.contains("superseded")), "{rest:?}");
        assert_eq!(asks.len(), 1, "{asks:?}");
        // The asking agent's like any prompt: its allow answers the screen
        assert!(asks[0].1, "a screen's notice reaches a closed ask too");
        b.on_perm_click(gateway_says(&asks[0].0, true, true)).await;
        assert!(!agent.answered.lock().unwrap().is_empty(), "the screen is answered");
    }

    /// 2026-12-06 18:13 JST: Claude Code showed its modal while the hook waited, a delivery refused
    /// by it posted the screen's rows first, and the hook's prompt came 0.7s later. The asking
    /// thread was told twice and its answer to the second said "no longer open". Now the hook's
    /// prompt is the one: the screen's is closed at the gateway, never weaker than it was.
    #[tokio::test]
    async fn the_hooks_prompt_takes_the_place_of_the_screens_for_the_same_call() {
        let (d, _slack, agent, _clock) = flow_deps("lead-screen-first");
        let (mut b, _fx) = Bridge::for_test(d);
        let (tx, mut up) = mpsc::unbounded_channel();
        b.ask_gateway = Some(tx);
        b.on_inbound(&agent_msg(ROOT, ROOT, "check it", crate::chat::DeliveryKind::Ask)).await;
        let sid = b.threads.get(ROOT).and_then(|e| e.agent_id.clone()).expect("an agent");
        on_hook_user_prompt_for_test(&mut b, &sid).await;
        settle().await;
        let screen = |title: &str| crate::agent::Dialog {
            title: title.into(),
            footer: "Esc to cancel".into(),
            options: vec!["Yes".into(), "No".into()],
            details: vec![String::new(), String::new()],
            asked: false,
            context: Vec::new(),
            selected: 0,
        };
        *agent.dialog.lock().unwrap() = Some(screen("Reads outside the working directories are blocked"));
        let window = b.workers.window_for(&sid);
        assert!(b.offer_dialog(&window, "C_ADMIN", ROOT, &LogCtx::default()).await);
        let (first, _) = perm_frames(&mut up);
        assert_eq!(first.len(), 1, "{first:?}");
        let (ev, _rx) = perm_with(&sid, "ls /tmp/claude-1000/wk195");
        b.on_hook(ev).await;
        let (asks, rest) = perm_frames(&mut up);
        assert!(rest.iter().any(|f| f.contains("PermClosed") && f.contains(&first[0].0)), "the screen's is closed: {rest:?}");
        assert_eq!(asks.len(), 1, "{asks:?}");
        assert!(b.dialog_pending.is_empty(), "the screen's rows are taken down");
        assert_eq!(b.lead_confs.get(ROOT).map(|c| c.id.clone()), Some(asks[0].0.clone()));
        // A safety check on the screen first: the asking agent's too (2026-12-06 21:31 JST), and so
        // is the hook's prompt that takes its place
        b.on_perm_click(gateway_says(&asks[0].0, false, true)).await;
        let _ = perm_frames(&mut up);
        *agent.dialog.lock().unwrap() = Some(screen("Dangerous rm operation on working directory or its ancestor: /x"));
        assert!(b.offer_dialog(&window, "C_ADMIN", ROOT, &LogCtx::default()).await);
        let (safety, _) = perm_frames(&mut up);
        assert_eq!(safety.len(), 1, "{safety:?}");
        let (ev, _rx3) = perm_with(&sid, "ls /tmp/claude-1000/wk195");
        b.on_hook(ev).await;
        let (asks, _) = perm_frames(&mut up);
        assert_eq!(asks.len(), 1, "the hook's prompt takes the safety check's place: {asks:?}");
    }

    /// 2026-12-04 23:50 JST: the Owner's prompt for a command copying a sign-in file ran out, and
    /// Claude Code asked about the same call in its own words ("Compound command contains cd with
    /// write operation…"). The screen goes to the asking agent like any prompt.
    #[tokio::test]
    async fn a_screen_replacing_a_prompt_is_the_askers_too() {
        let (d, _slack, agent, _clock) = flow_deps("lead-owner-screen");
        let (mut b, _fx) = Bridge::for_test(d);
        let (tx, mut up) = mpsc::unbounded_channel();
        b.ask_gateway = Some(tx);
        b.on_inbound(&agent_msg(ROOT, ROOT, "check it", crate::chat::DeliveryKind::Ask)).await;
        let sid = b.threads.get(ROOT).and_then(|e| e.agent_id.clone()).expect("an agent");
        on_hook_user_prompt_for_test(&mut b, &sid).await;
        settle().await;
        let (ev, _rx) = perm_with(&sid, "P=/tmp/claude-1000/x; mkdir -p $P/cfg && cd $P\ncp ~/.claude/.credentials.json cfg/.credentials.json\npython3 - <<'EOF'\nprint(1)\nEOF");
        b.on_hook(ev).await;
        let (first, _) = perm_frames(&mut up);
        assert_eq!(first.len(), 1, "{first:?}");
        *agent.dialog.lock().unwrap() = Some(crate::agent::Dialog {
            title: "Compound command contains cd with write operation - manual approval required to prevent path resolution bypass".into(),
            footer: "Esc to cancel".into(),
            options: vec!["Yes".into(), "No".into()],
            details: vec![String::new(), String::new()],
            asked: false,
            context: Vec::new(),
            selected: 0,
        });
        let window = b.workers.window_for(&sid);
        b.offer_dialog(&window, "C_ADMIN", ROOT, &LogCtx::default()).await;
        let (asks, _) = perm_frames(&mut up);
        assert_eq!(asks.len(), 1, "{asks:?}");
        // The asking agent decides it since 2026-12-06 21:31 JST (it may still pass it up)
        b.on_perm_click(gateway_says(&asks[0].0, true, true)).await;
        assert!(!agent.answered.lock().unwrap().is_empty(), "the asker's allow answers the screen");
    }

    /// 2026-12-04 22:36 JST: the hook's wait for a long command ran out, Claude Code asked the same
    /// on its screen, and the screen's first line was from the middle of the command. Same stop:
    /// no new prompt, and the one the gateway holds still answers it. (And a here-document is the
    /// asking agent's, not the Owner's.)
    #[tokio::test]
    async fn a_screen_showing_a_line_from_the_middle_of_the_held_command_is_the_same_stop() {
        let (d, _slack, agent, _clock) = flow_deps("lead-same-heredoc");
        let (mut b, _fx) = Bridge::for_test(d);
        let (tx, mut up) = mpsc::unbounded_channel();
        b.ask_gateway = Some(tx);
        b.on_inbound(&agent_msg(ROOT, ROOT, "check it", crate::chat::DeliveryKind::Ask)).await;
        let sid = b.threads.get(ROOT).and_then(|e| e.agent_id.clone()).expect("an agent");
        on_hook_user_prompt_for_test(&mut b, &sid).await;
        settle().await;
        let command = "mkdir -p /tmp/claude-1000/s/1/pv && cd /tmp/claude-1000/s/1/pv && cat > pv.js <<'E'\nconst kids = [...s.children];\n        if (a.width) probs.push('overlap: '+kids[i].className+' / '+kids[j].className); }\nE\nnode pv.js";
        let (ev, _rx) = perm_with(&sid, command);
        b.on_hook(ev).await;
        let (first, _) = perm_frames(&mut up);
        assert_eq!(first.len(), 1, "{first:?}");
        *agent.dialog.lock().unwrap() = Some(crate::agent::Dialog {
            title: "if (a.width) probs.push('overlap: '+kids[i].className+' / '+kids[j].className); }".into(),
            footer: "Esc to cancel".into(),
            options: vec!["Yes".into(), "No".into()],
            details: vec![String::new(), String::new()],
            asked: false,
            context: Vec::new(),
            selected: 0,
        });
        let window = b.workers.window_for(&sid);
        b.offer_dialog(&window, "C_ADMIN", ROOT, &LogCtx::default()).await;
        let (asks, rest) = perm_frames(&mut up);
        assert!(asks.is_empty(), "not a new prompt: {asks:?}");
        assert!(!rest.iter().any(|f| f.contains("superseded")), "{rest:?}");
        assert_eq!(b.lead_confs.get(ROOT).map(|c| c.id.clone()), Some(first[0].0.clone()));
    }

    #[tokio::test]
    async fn a_press_by_anyone_but_the_owner_does_nothing() {
        let (mut b, _up, sid) = asked_thread("not-owner").await;
        let (ev, mut rx) = perm_with(&sid, "ls");
        b.on_hook(ev).await;
        let req = b.perm_pending.keys().next().cloned().expect("a prompt");
        let press = |by: &str| slack::PermClick {
            req_id: req.clone(),
            action: "allow".into(),
            by: by.into(),
            state: serde_json::Value::Null,
            value: String::new(),
            message_ts: String::new(),
        };
        b.on_perm_click(press("U_OTHER")).await;
        assert!(rx.try_recv().is_err());
        assert!(b.perm_pending.contains_key(&req));
        b.on_perm_click(press("U_OWNER")).await;
        assert!(rx.await.unwrap().to_string().contains("\"allow\""));
    }

    #[test]
    fn no_slack_button_can_pose_as_the_gateway() {
        let action = serde_json::json!({"action_id": "perm:gw-allow:c1"});
        let body = serde_json::json!({"user": {"id": "U_OWNER"}});
        assert!(slack::perm_click_from_relay(&action, &body).is_none());
    }

    #[tokio::test]
    async fn the_asker_ending_a_thread_ends_it_like_exit_and_tells_nobody() {
        let (mut b, mut up, sid) = asked_thread("ask-end").await;
        b.on_disposition(dispo("ask", &[ROOT], None, &sid)).await; // an answer is owed
        let _ = replies_up(&mut up);
        b.on_inbound(&agent_msg(ROOT, "1782000000.000700", "", crate::chat::DeliveryKind::End)).await;
        let mut back = Vec::new();
        while let Ok(f) = up.try_recv() {
            back.push(format!("{f:?}"));
        }
        assert!(back.iter().all(|f| !f.contains("AgentReply") && !f.contains("AskEnded")), "{back:?}");
        assert!(b.ledger.from_agent_ids(&ThreadKey::new("C_ADMIN", ROOT)).is_empty(), "nothing is owed");
        assert!(b.threads.get(ROOT).is_some_and(|e| e.ask_owed.is_empty()));
        assert!(b.threads.get(ROOT).is_some(), "the thread stays, as after exit");
    }

    #[test]
    fn the_envelope_says_where_an_ask_came_from() {
        let e = crate::bridge::inbound::envelope(&agent_msg(ROOT, ROOT, "hi", crate::chat::DeliveryKind::Ask), ROOT, None, 0);
        assert!(e.contains(r#"from_channel="C_LAN""#) && e.contains(r#"from_thread="1781000000.000100""#), "{e}");
        assert!(e.contains("goes back to that Claude"), "{e}");
        let back = crate::bridge::inbound::envelope(&agent_msg(ROOT, ROOT, "ok", crate::chat::DeliveryKind::Reply), ROOT, None, 0);
        assert!(back.contains("result of your ask"), "{back}");
    }

    const ROOT: &str = "1782000000.000100";

    /// The first `user_prompt` hook: what lifts the "still starting" latch.
    async fn on_hook_user_prompt_for_test(b: &mut Bridge, sid: &str) {
        b.on_hook(HookEvent {
            kind: "user_prompt".into(),
            session_id: sid.into(),
            payload: serde_json::json!({}),
            respond: None,
        })
        .await;
    }

    /// Whether a Slack mark (`*bold*`, `` `code` ``) touches a Japanese letter or mark: Slack then
    /// shows the `*` or `` ` `` as it is instead of reading it (seen 2026-12-06 in three texts).
    fn marks_touch_japanese(text: &str) -> bool {
        let jp = |c: Option<char>| c.is_some_and(|c| !c.is_ascii() && !c.is_whitespace());
        let chars: Vec<char> = text.chars().collect();
        for mark in ['`', '*'] {
            let at: Vec<usize> = chars.iter().enumerate().filter(|(_, c)| **c == mark).map(|(i, _)| i).collect();
            for pair in at.chunks(2) {
                if let [open, close] = pair {
                    let before = open.checked_sub(1).map(|i| chars[i]);
                    let after = chars.get(close + 1).copied();
                    if jp(before) || jp(after) {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Lets the tasks Bridge spawned (posts, the status line, reaction flips) run.
    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    /// What Slack sends when a person renames the thread's session in the sidebar.
    fn renamed_by_hand(root: &str, title: &str) -> InboundMsg {
        InboundMsg {
            session_title: Some(title.into()),
            thread_ts: Some(root.into()),
            ..in_thread(root, "")
        }
    }

    fn in_thread(ts: &str, text: &str) -> InboundMsg {
        let mut m = channel_msg(ts, "U_OWNER", text);
        m.thread_ts = Some(ROOT.into());
        m
    }

    /// Starts a thread at ROOT and lets its agent take the first turn. Returns the session id.
    /// A screen dialog nobody answers is not waited on for ever: after half an hour the agent is
    /// closed (the thread stays), the prompt says so, and the askers hear it **even when their
    /// exchange was closed** -- a session woken by a late reply sat at an import question for 73
    /// hours, its prompt reaching nobody.
    #[tokio::test]
    async fn a_dialog_nobody_answers_closes_the_agent_and_tells_the_asker() {
        let (d, slack, agent, clock) = flow_deps("dialog-give-up");
        let (mut b, _fx) = Bridge::for_test(d);
        let (tx, mut up) = mpsc::unbounded_channel();
        b.ask_gateway = Some(tx);
        b.on_inbound(&agent_msg(ROOT, ROOT, "check it", crate::chat::DeliveryKind::Ask)).await;
        let sid = b.threads.get(ROOT).and_then(|e| e.agent_id.clone()).expect("an agent");
        on_hook_user_prompt_for_test(&mut b, &sid).await;
        settle().await;
        *agent.dialog.lock().unwrap() = Some(crate::agent::Dialog {
            title: "Allow external CLAUDE.md file imports?".into(),
            footer: "Enter to confirm \u{b7} Esc to cancel".into(),
            options: vec!["No, disable external imports".into(), "Yes, allow external imports".into()],
            details: vec![String::new(), String::new()],
            asked: false,
            context: Vec::new(),
            selected: 0,
        });
        b.stall.clear();
        clock.advance(30_000);
        b.dialog_tick().await;
        let raised: Vec<bool> = std::iter::from_fn(|| up.try_recv().ok())
            .filter_map(|f| match f {
                crate::bridge::gateway::link::LinkFrame::NeedsHuman { closed_too, .. }
                | crate::bridge::gateway::link::LinkFrame::PermAsk { closed_too, .. } => Some(closed_too),
                _ => None,
            })
            .collect();
        assert_eq!(raised, vec![true], "a screen dialog reaches the askers, closed or not");

        // Still inside the half hour: left alone
        clock.advance(20 * 60_000);
        b.dialog_tick().await;
        assert!(!b.dialog_pending.is_empty(), "given up too early");
        assert_eq!(crate::agent::Agent::windows(&*agent).len(), 1, "the agent is still there");

        clock.advance(11 * 60_000);
        b.dialog_tick().await;
        assert!(b.dialog_pending.is_empty(), "the prompt is still held");
        assert!(crate::agent::Agent::windows(&*agent).is_empty(), "the agent was left at the dialog");
        assert!(
            slack.calls().iter().any(|c| c.starts_with("update_md C") && c.contains("agent was closed")),
            "the prompt still looks live: {:?}",
            slack.calls()
        );
        let frames: Vec<String> = std::iter::from_fn(|| up.try_recv().ok()).map(|f| format!("{f:?}")).collect();
        assert!(frames.iter().any(|f| f.contains("AgentReply") && f.contains("failed")), "the asker was not told: {frames:?}");
        assert!(frames.iter().any(|f| f.contains("NeedsHuman") && f.contains("closed_too: true")), "{frames:?}");
        let e = b.threads.get(ROOT).expect("the thread stays, to resume");
        assert!(e.dialog_prompt.is_none());
    }

    async fn running_thread(b: &mut Bridge, agent: &FakeAgent) -> String {
        b.on_inbound(&channel_msg(ROOT, "U_OWNER", "<@U_BOT> fix the tests"))
            .await;
        let sid = agent.spawned.lock().unwrap()[0].session_id.as_str().to_string();
        on_hook_user_prompt_for_test(b, &sid).await;
        sid
    }

    /// Deliveries run off the loop, so a test has to do what the select loop does: wait for the report
    /// and hand it back. **Not a formality** — the queue only clears on the report, and the next queued
    /// message is only sent from there.
    async fn settle_deliveries(b: &mut Bridge, rx: &mut mpsc::Receiver<DeliveryDone>) {
        while let Ok(Some(done)) =
            tokio::time::timeout(Duration::from_millis(500), rx.recv()).await
        {
            b.on_delivery_done(done).await;
        }
    }

    /// A permission prompt the previous Bridge left waiting has buttons that answer nobody: the way back
    /// to the agent's hook died with that process. **Say so in the message** rather than deleting it —
    /// deleting takes the question away too.
    /// Start-up folds the old prompts only once posts are being taken. A post handled in between can
    /// raise a prompt of this process in the same thread — that one is live and must stay.
    #[tokio::test]
    async fn a_prompt_raised_while_start_up_finishes_is_not_folded() {
        let (d, slack, agent, _clock) = flow_deps("stale-perm-split");
        std::fs::write(
            d.dir.join("threads.json"),
            r#"{"1.1":{"session_id":"s1","channel_id":"C1","permPrompts":["9.9"]}}"#,
        )
        .unwrap();
        // Its conversation can be resumed, so start-up keeps the thread
        agent.histories.lock().unwrap().push("s1".into());
        let (mut b, _fx) = Bridge::for_test(d);

        let (_times, stale) = b.start_up_before_posts().await;
        assert!(slack.calls().iter().all(|c| !c.starts_with("update ")), "nothing folded before posts: {:?}", slack.calls());
        // A post taken now asks for a permission: a prompt of this process
        b.threads.entries.get_mut("1.1").unwrap().perm_prompts.push("10.1".into());
        b.start_up_after_posts(stale).await.unwrap();

        let calls = slack.calls();
        assert!(calls.iter().any(|c| c.starts_with("update C1 9.9")), "the old one is folded: {calls:?}");
        assert!(calls.iter().all(|c| !c.starts_with("update C1 10.1")), "the live one is left: {calls:?}");
        assert_eq!(b.threads.entries["1.1"].perm_prompts, vec!["10.1".to_string()]);
    }

    /// The rest of start-up talks to Slack off the loop: with Slack slow to answer it, a post taken
    /// meanwhile still gets its 👀 at once.
    #[tokio::test]
    async fn a_post_is_not_held_up_by_slow_start_up_posts_to_slack() {
        let (mut d, _slack, agent, _clock) = flow_deps("start-up-slow-slack");
        let mut fake = FakeChat::in_channels(&[("C1", "hub")]);
        fake.update_delay_ms = 1_500;
        let slack = Arc::new(fake);
        d.slack = slack.clone();
        std::fs::write(
            d.dir.join("threads.json"),
            r#"{"1.1":{"session_id":"s1","channel_id":"C1","permPrompts":["9.9"]}}"#,
        )
        .unwrap();
        agent.histories.lock().unwrap().push("s1".into());
        let (mut b, _fx) = Bridge::for_test(d);
        let (_times, stale) = b.start_up_before_posts().await;

        let rest = b.start_up_after_posts(stale);
        let started = std::time::Instant::now();
        b.on_inbound(&channel_msg("6.6", "U_OWNER", "<@U_BOT> are you there")).await;
        let took = started.elapsed();
        println!("the post got its 👀 after {}ms", took.as_millis());

        let calls = slack.calls();
        assert!(calls.iter().any(|c| c.starts_with("react C1 6.6 eyes")), "{calls:?}");
        assert!(calls.iter().all(|c| !c.starts_with("update C1 9.9")), "the fold is still waiting on Slack: {calls:?}");
        assert!(took < Duration::from_millis(1_000), "the post waited {took:?}");
        rest.await.unwrap();
        assert!(slack.calls().iter().any(|c| c.starts_with("update C1 9.9")), "and the fold finishes");
    }

    /// A request the previous process never handed over is handed over before any post is taken, and
    /// the same message coming again (Slack sends again what it saw unanswered) reaches the agent once.
    /// Its 👀 is not added again: the previous process added it before saving it, and a Slack call per
    /// saved post held every new post behind the hand-over (16 posts, 4.35s, 2026-12-07).
    #[tokio::test]
    async fn a_request_left_undelivered_is_handed_over_before_posts_and_only_once() {
        let (d, slack, agent, _clock) = flow_deps("start-up-pending");
        let (mut b, _fx) = Bridge::for_test(d);
        let msg = channel_msg("5.5", "U_OWNER", "<@U_BOT> look at the logs");
        b.threads.enqueue_pending("5.5", "C1", &msg);
        b.threads.save().unwrap();

        b.start_up_before_posts().await;
        assert_eq!(agent.spawned.lock().unwrap().len(), 1, "handed over at start-up");
        assert!(slack.calls().iter().all(|c| !c.starts_with("react C1 5.5 eyes")), "no second 👀: {:?}", slack.calls());
        // The same post arrives again once posts are taken
        b.on_inbound(&msg).await;
        b.start_up_after_posts(Vec::new()).await.unwrap();

        assert_eq!(agent.spawned.lock().unwrap().len(), 1, "no second agent for the same post");
        let eyes = slack.calls().iter().filter(|c| c.starts_with("react C1 5.5 eyes")).count();
        assert_eq!(eyes, 0, "{:?}", slack.calls());
    }

    #[tokio::test]
    async fn a_permission_prompt_left_by_the_previous_bridge_is_folded_at_startup() {
        let (d, slack, _agent, _clock) = flow_deps("stale-perm");
        std::fs::write(
            d.dir.join("threads.json"),
            r#"{"1.1":{"session_id":"s1","channel_id":"C1","permPrompts":["9.9"]}}"#,
        )
        .unwrap();
        let (mut b, _fx) = Bridge::for_test(d);

        b.fold_stale_perm_prompts(&LogCtx::default()).await;
        b.adopt_dialog_prompts(&LogCtx::default());

        let calls = slack.calls();
        assert!(
            calls.iter().any(|c| c.starts_with("update C1 9.9")),
            "{calls:?}"
        );
        assert!(
            b.threads.entries["1.1"].perm_prompts.is_empty(),
            "folded once, not on every start"
        );
        // And it is gone from disk, so the next start has nothing to do
        let on_disk = std::fs::read_to_string(b.deps.dir.join("threads.json")).unwrap();
        assert!(!on_disk.contains("permPrompts"), "{on_disk}");
    }

    /// A prompt the gateway holds for an agent whose window went with the previous process is
    /// closed at start-up: its screen no longer exists, and the Owner's buttons on the gateway's
    /// notice would press nothing (2026-12-11).
    #[tokio::test]
    async fn a_prompt_held_for_an_agent_that_is_gone_is_closed_at_startup() {
        let (d, _slack, _agent, _clock) = flow_deps("gone-conf");
        std::fs::write(d.dir.join("threads.json"), r#"{"1.1":{"session_id":"s1","channel_id":"C1"}}"#).unwrap();
        std::fs::write(
            d.dir.join("lead-confs.json"),
            r#"{"1.1":{"id":"c-1","channel":"C1","tool":"","tool_use_id":"","shown":"This session belongs to another account"}}"#,
        )
        .unwrap();
        let (mut b, _fx) = Bridge::for_test(d);
        assert_eq!(b.lead_confs.len(), 1, "loaded");
        let (tx, mut up) = mpsc::unbounded_channel();
        b.ask_gateway = Some(tx);

        b.adopt_dialog_prompts(&LogCtx::default());

        assert!(b.lead_confs.is_empty());
        let (_, rest) = perm_frames(&mut up);
        assert!(rest.iter().any(|f| f.contains("PermClosed") && f.contains("stopped") && f.contains("c-1")), "{rest:?}");
    }

    /// **One delivery per window at a time.** Two texts racing into the same input box interleave, so a
    /// message that arrives while a delivery is still running waits in the queue, and the report of the
    /// first one is what sends it. The fake holds its delivery open so the test can look in between —
    /// with a fake that returns at once this would pass even with the delivery back on the loop.
    #[tokio::test]
    async fn one_delivery_per_window_at_a_time() {
        let (d, _slack, agent, _clock) = flow_deps("one-at-a-time");
        let ((mut b, _fx), mut deliv) = Bridge::for_test_with_deliveries(d);
        running_thread(&mut b, &agent).await;

        agent.hold_deliveries();
        b.on_inbound(&in_thread("1782000000.000200", "first")).await;
        b.on_inbound(&in_thread("1782000000.000300", "second")).await;
        // The loop kept going while the first delivery sat there
        tokio::time::sleep(Duration::from_millis(50)).await;
        let so_far = agent.delivered.lock().unwrap().clone();
        assert_eq!(so_far.len(), 1, "the second went into the same input box: {so_far:?}");
        assert_eq!(b.pending.get(ROOT).map(|q| q.len()), Some(2), "both stay queued until confirmed");

        // Let them through: the first report sends the second, and each confirmation clears its message
        agent.release_delivery();
        agent.release_delivery();
        settle_deliveries(&mut b, &mut deliv).await;
        let delivered = agent.delivered.lock().unwrap().clone();
        assert_eq!(delivered.len(), 2, "{delivered:?}");
        assert!(delivered[0].1.contains("first"), "{delivered:?}");
        assert!(delivered[1].1.contains("second"), "order kept: {delivered:?}");
        assert!(b.pending.get(ROOT).is_none(), "confirmed messages leave the queue");
    }

    /// A restart stops reading delivery reports. A message whose delivery went through just before it
    /// is still queued then, and **must not be saved as undelivered**: the successor typed it in again
    /// and the agent answered the same post twice (2026-12-07, four threads in one rollout).
    #[tokio::test]
    async fn a_message_handed_over_just_before_a_restart_is_not_handed_over_again() {
        let (d, _slack, agent, clock) = flow_deps("restart-handed");
        let path = d.dir.path().to_path_buf();
        let ((mut b, _fx), _deliv) = Bridge::for_test_with_deliveries(d);
        running_thread(&mut b, &agent).await;

        agent.hold_deliveries();
        b.on_inbound(&in_thread("1782000000.000200", "first")).await;
        // It goes through, but the loop is busy restarting and never reads the report
        agent.release_delivery();
        assert_eq!(b.await_deliveries(Duration::from_secs(2)).await, 0, "the delivery finished");
        b.save_ledger();
        b.flush_pending_to_disk(&LogCtx::default());
        assert!(b.threads.threads_with_pending().is_empty(), "nothing left to hand over again");

        // The successor starts on the same state and hands nothing over
        let deps = Deps {
            slack: Arc::new(FakeChat::in_channels(&[("C1", "hub")])),
            agent: agent.clone(),
            clock,
            dir: crate::state_dir::StateDir::at(path),
        };
        let ((mut next, _fx2), mut deliv2) = Bridge::for_test_with_deliveries(deps);
        next.start_up_before_posts().await;
        settle_deliveries(&mut next, &mut deliv2).await;
        let firsts = agent.delivered.lock().unwrap().iter().filter(|(_, t)| t.contains("first")).count();
        assert_eq!(firsts, 1, "{:?}", agent.delivered.lock().unwrap());
    }

    /// What really did not reach the agent is still saved and handed over by the successor **once**:
    /// a delivery still running when the restart stops waiting, and the message queued behind it.
    #[tokio::test]
    async fn a_message_not_handed_over_before_a_restart_is_handed_over_once_after_it() {
        let (d, _slack, agent, clock) = flow_deps("restart-unhanded");
        let path = d.dir.path().to_path_buf();
        let ((mut b, _fx), _deliv) = Bridge::for_test_with_deliveries(d);
        running_thread(&mut b, &agent).await;

        agent.hold_deliveries();
        b.on_inbound(&in_thread("1782000000.000200", "stuck")).await;
        b.on_inbound(&in_thread("1782000000.000300", "behind")).await;
        assert_eq!(b.await_deliveries(Duration::from_millis(50)).await, 1, "still being typed in");
        b.save_ledger();
        b.flush_pending_to_disk(&LogCtx::default());
        assert_eq!(b.threads.threads_with_pending(), vec![ROOT.to_string()]);
        // The old process is gone; the successor's deliveries pass straight through
        for _ in 0..5 {
            agent.release_delivery();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;

        let deps = Deps {
            slack: Arc::new(FakeChat::in_channels(&[("C1", "hub")])),
            agent: agent.clone(),
            clock,
            dir: crate::state_dir::StateDir::at(path),
        };
        let ((mut next, _fx2), mut deliv2) = Bridge::for_test_with_deliveries(deps);
        next.start_up_before_posts().await;
        settle_deliveries(&mut next, &mut deliv2).await;
        let delivered = agent.delivered.lock().unwrap().clone();
        let count = |w: &str| delivered.iter().filter(|(_, t)| t.contains(w)).count();
        // The fake notes the keys of the cut-off attempt as it starts, so that attempt counts once too
        assert_eq!(count("stuck"), 2, "handed over once more after the restart: {delivered:?}");
        assert_eq!(count("behind"), 1, "{delivered:?}");
    }

    /// While a restart steps down, this process still takes posts: each gets its 👀 at once and is
    /// kept for the successor, which hands it over once. The slow steps (notices, letting tool calls
    /// finish) run off the loop. At the very end, a post still arriving that was sent before the
    /// process stopped taking posts is taken; one sent after is left for the successor to read back.
    #[tokio::test]
    async fn posts_sent_while_a_restart_steps_down_get_their_eyes_and_go_to_the_next_process() {
        let (mut d, _slack, agent, clock) = flow_deps("restart-stepping-down");
        let mut fake = FakeChat::in_channels(&[("C1", "hub")]);
        fake.update_delay_ms = 1_500;
        let slack = Arc::new(fake);
        d.slack = slack.clone();
        let path = d.dir.path().to_path_buf();
        let ((mut b, _fx), _deliv) = Bridge::for_test_with_deliveries(d);
        running_thread(&mut b, &agent).await;

        let started = std::time::Instant::now();
        b.maintenance_restart("SIGUSR1", Some(("C1", ROOT)), &LogCtx::default()).await;
        assert!(started.elapsed() < Duration::from_millis(500), "the slow steps held the loop: {:?}", started.elapsed());
        b.on_inbound(&in_thread("1782000000.000200", "sent while stepping down")).await;
        assert!(slack.calls().iter().any(|c| c.starts_with("react C1 1782000000.000200 eyes")), "{:?}", slack.calls());
        let typed = |w: &str| agent.delivered.lock().unwrap().iter().filter(|(_, t)| t.contains(w)).count();
        assert_eq!(typed("sent while stepping down"), 0, "kept for the next process, not handed over");
        // A new thread does not start an agent in a process about to go
        b.on_inbound(&channel_msg("1782000000.000400", "U_OWNER", "<@U_BOT> a new thread")).await;
        assert_eq!(agent.spawned.lock().unwrap().len(), 1, "no agent started while stepping down");

        tokio::time::timeout(Duration::from_secs(5), b.step_down.notified()).await.expect("the slow steps ring when done");
        let (tx, mut rx) = mpsc::channel(4);
        tx.send(in_thread("1782000000.000300", "still on its way")).await.unwrap();
        tx.send(in_thread("1782000009.000100", "sent after the cut")).await.unwrap();
        let left = b.take_last_posts(&mut rx, 1_782_000_005_000, Duration::from_millis(100)).await;
        assert_eq!(left, 1, "the one sent after the cut is left to be read back");
        b.save_ledger();
        b.flush_pending_to_disk(&LogCtx::default());

        let deps = Deps {
            slack: Arc::new(FakeChat::in_channels(&[("C1", "hub")])),
            agent: agent.clone(),
            clock,
            dir: crate::state_dir::StateDir::at(path),
        };
        let ((mut next, _fx2), mut deliv2) = Bridge::for_test_with_deliveries(deps);
        next.start_up_before_posts().await;
        settle_deliveries(&mut next, &mut deliv2).await;
        assert_eq!(typed("sent while stepping down"), 1, "{:?}", agent.delivered.lock().unwrap());
        assert_eq!(typed("still on its way"), 1, "{:?}", agent.delivered.lock().unwrap());
        assert_eq!(typed("sent after the cut"), 0, "{:?}", agent.delivered.lock().unwrap());
        assert_eq!(agent.spawned.lock().unwrap().len(), 2, "the new thread starts in the next process");
    }

    /// A delivery that never reports must not silence its window for good. The watchdog gives up on it,
    /// and **the message is still queued**, so the next tick tries again.
    #[tokio::test]
    async fn a_delivery_that_never_reports_is_given_up() {
        let (d, _slack, agent, clock) = flow_deps("stuck");
        let ((mut b, _fx), _deliv) = Bridge::for_test_with_deliveries(d);
        running_thread(&mut b, &agent).await;

        agent.hold_deliveries();
        b.on_inbound(&in_thread("1782000000.000200", "held")).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(b.delivering.len(), 1, "a delivery is in flight");

        b.give_up_stuck_deliveries(&LogCtx::default());
        assert_eq!(b.delivering.len(), 1, "not yet — it has only just started");

        clock.advance(60_000);
        b.give_up_stuck_deliveries(&LogCtx::default());
        assert!(b.delivering.is_empty(), "the latch has to come off");
        assert_eq!(
            b.pending.get(ROOT).map(|q| q.len()),
            Some(1),
            "and the message stays queued for the next try"
        );
    }

    #[tokio::test]
    async fn a_reply_in_a_running_thread_reaches_the_same_agent() {
        // Observed: once user_prompt clears the latch, the entry's session is Ready and
        // Dispatch::Deliver types the envelope into the window the spawn returned (@0).
        let (d, _slack, agent, _clock) = flow_deps("reply");
        let ((mut b, _fx), mut deliv) = Bridge::for_test_with_deliveries(d);
        running_thread(&mut b, &agent).await;
        b.on_inbound(&in_thread("1782000000.000200", "and also this"))
            .await;
        settle_deliveries(&mut b, &mut deliv).await;
        assert_eq!(agent.spawned.lock().unwrap().len(), 1, "no second agent");
        let delivered = agent.delivered.lock().unwrap().clone();
        assert_eq!(delivered.len(), 1, "{delivered:?}");
        assert_eq!(delivered[0].0, "@0");
        assert!(delivered[0].1.contains("and also this"), "{delivered:?}");
    }

    #[tokio::test]
    async fn stop_interrupts_the_running_agent() {
        // Observed: `stop` from the Owner with a request still unanswered sends Escape to the
        // worker's window id and posts nothing.
        let (d, slack, agent, _clock) = flow_deps("stop");
        let (mut b, _fx) = Bridge::for_test(d);
        running_thread(&mut b, &agent).await;
        settle().await;
        let before = slack.calls().len();
        b.on_inbound(&in_thread("1782000000.000200", "stop")).await;
        settle().await;
        assert_eq!(*agent.interrupted.lock().unwrap(), vec!["@0".to_string()]);
        assert!(
            !slack.calls()[before..].iter().any(|c| c.starts_with("post")),
            "{:?}",
            slack.calls()
        );
    }

    #[tokio::test]
    async fn a_tool_prompt_is_posted_and_answered_on_allow() {
        // Observed: a tool no standing rule covers (Bash) gets one prompt in the thread; Allow
        // answers the worker with "allow" and rewrites the prompt to ✅ (it is not deleted).
        let (d, slack, agent, _clock) = flow_deps("perm");
        let (mut b, _fx) = Bridge::for_test(d);
        let sid = running_thread(&mut b, &agent).await;
        let (tx, rx) = tokio::sync::oneshot::channel();
        b.on_hook(HookEvent {
            kind: "perm".into(),
            session_id: sid,
            payload: serde_json::json!({
                "tool_name": "Bash",
                "tool_input": {"command": "cargo test"},
                "tool_use_id": "toolu_1",
            }),
            respond: Some(tx),
        })
        .await;
        let perms: Vec<String> = slack
            .calls()
            .into_iter()
            .filter(|c| c.starts_with("perm "))
            .collect();
        assert_eq!(perms.len(), 1, "{:?}", slack.calls());
        let req_id = perms[0].split(' ').nth(3).unwrap().to_string();
        assert_eq!(perms[0], format!("perm C1 {ROOT} {req_id} Bash"));
        let prompt_ts = b.perm_pending[&req_id].prompt_ts.clone();

        b.on_perm_click(slack::PermClick {
            req_id: req_id.clone(),
            action: "allow".into(),
            by: "U_OWNER".into(),
            state: serde_json::Value::Null,
            value: String::new(),
            message_ts: String::new(),
        })
        .await;
        let answer = rx.await.unwrap();
        assert!(answer.to_string().contains("\"allow\""), "{answer}");
        assert!(b.perm_pending.is_empty());
        assert!(
            slack
                .calls()
                // The command stays under the answer, so the thread can tell what was allowed
                .contains(&format!("update_md C1 {prompt_ts} ✅ `Bash` — allowed by <@U_OWNER>\n• Runs:\n```cargo test```")),
            "{:?}",
            slack.calls()
        );
    }

    /// **The "waiting for a person" mark comes down once nothing is waiting any more.** Seen on a
    /// real thread: a permission prompt went up, a screen dialog came up on top of it, the prompt
    /// expired and the person answered the dialog two seconds later. Expiry did not take the mark
    /// down and the dialog's answer found nothing to take down, so `thread_activity` read
    /// `waiting_for_person` (and Slack showed the thread waiting) for the seven minutes the agent
    /// went on working.
    #[tokio::test]
    async fn the_waiting_mark_comes_down_when_an_expired_prompt_and_a_dialog_are_both_settled() {
        use std::sync::atomic::Ordering::SeqCst;
        let (d, slack, agent, clock) = flow_deps("perm-then-dialog");
        let ((mut b, _fx), mut deliv) = Bridge::for_test_with_deliveries(d);
        let sid = running_thread(&mut b, &agent).await;
        settle().await;
        let key = ThreadKey::new("C1", ROOT);
        let state = |b: &Bridge| b.activity.lock().unwrap().snapshot(&key, true, 0)["state"].clone();
        let last_status = |s: &FakeChat| s.calls().into_iter().filter(|c| c.starts_with("status C1")).last();

        let (tx, _rx) = tokio::sync::oneshot::channel();
        b.on_hook(HookEvent {
            kind: "perm".into(),
            session_id: sid,
            payload: serde_json::json!({
                "tool_name": "Bash",
                "tool_input": {"command": "rm -rf build"},
                "tool_use_id": "toolu_1",
            }),
            respond: Some(tx),
        })
        .await;
        settle().await;
        assert_eq!(state(&b), "waiting_for_person");

        // The agent's own screen asks on top of it; a message sent now is refused by that dialog,
        // which is how the thread is shown it
        agent.fail_deliver.store(true, SeqCst);
        *agent.dialog.lock().unwrap() = Some(crate::agent::Dialog {
            title: "Dangerous rm operation".into(),
            footer: "Enter to confirm \u{b7} Esc to cancel".into(),
            options: vec!["Yes".into(), "No".into()],
            details: vec![String::new(), String::new()],
            selected: 0,
            asked: false,
            context: Vec::new(),
        });
        b.on_inbound(&in_thread("1782000000.000200", "how is it going")).await;
        settle_deliveries(&mut b, &mut deliv).await;
        agent.fail_deliver.store(false, SeqCst);
        assert_eq!(b.dialog_pending.len(), 1, "{:?}", slack.calls());

        // The permission prompt runs out while the dialog is still up: still waiting
        clock.advance(120_000);
        b.expire_perm_prompts().await;
        settle().await;
        assert!(b.perm_pending.is_empty());
        assert_eq!(state(&b), "waiting_for_person", "the dialog is still up");
        assert_eq!(last_status(&slack), Some(format!("status C1 {ROOT} waiting")));

        // The person answers the dialog: nothing is waiting any more
        let req_id = b.dialog_pending.keys().next().unwrap().clone();
        b.on_perm_click(slack::PermClick {
            req_id,
            action: "dlg-0".into(),
            by: "U_OWNER".into(),
            state: serde_json::Value::Null,
            value: String::new(),
            message_ts: String::new(),
        })
        .await;
        settle().await;
        assert_ne!(state(&b), "waiting_for_person", "{:?}", slack.calls());
        assert_eq!(last_status(&slack), Some(format!("status C1 {ROOT} busy")), "{:?}", slack.calls());
    }

    /// A prompt that expires on its own takes the mark down too: the agent has moved on.
    #[tokio::test]
    async fn an_expired_prompt_takes_the_waiting_mark_down() {
        let (d, slack, agent, clock) = flow_deps("perm-expired");
        let (mut b, _fx) = Bridge::for_test(d);
        let sid = running_thread(&mut b, &agent).await;
        settle().await;
        let key = ThreadKey::new("C1", ROOT);
        let (tx, _rx) = tokio::sync::oneshot::channel();
        b.on_hook(HookEvent {
            kind: "perm".into(),
            session_id: sid,
            payload: serde_json::json!({
                "tool_name": "Bash",
                "tool_input": {"command": "cargo test"},
                "tool_use_id": "toolu_1",
            }),
            respond: Some(tx),
        })
        .await;
        clock.advance(120_000);
        b.expire_perm_prompts().await;
        settle().await;
        assert_ne!(b.activity.lock().unwrap().snapshot(&key, true, 0)["state"], "waiting_for_person");
        assert_eq!(
            slack.calls().into_iter().filter(|c| c.starts_with("status C1")).last(),
            Some(format!("status C1 {ROOT} busy")),
            "{:?}",
            slack.calls()
        );
    }

    fn copy_confirm(to: &str) -> crate::agent::Dialog {
        crate::agent::Dialog {
            title: format!("Copy this session to {to}?"),
            footer: "Enter to confirm \u{b7} Esc to cancel".into(),
            options: vec!["Continue".into(), "Go Back".into()],
            details: vec![String::new(), String::new()],
            selected: 1,
            asked: false,
            context: vec!["Continuing this conversation in a new account shares its history.".into()],
        }
    }

    /// `account-change ask-once` (the default): the first copy in a channel is asked, with a line
    /// saying what yes covers; the Owner's Continue is written down for that channel and account,
    /// and the next conversation going to the same account goes on without asking. One going to
    /// another account is asked again.
    #[tokio::test]
    async fn the_account_copy_is_asked_once_per_channel_and_account() {
        let (d, slack, agent, clock) = flow_deps("copy-once");
        let dir = d.dir.clone();
        let (mut b, _fx) = Bridge::for_test(d);
        running_thread(&mut b, &agent).await;
        settle().await;
        b.stall.clear();
        *agent.dialog.lock().unwrap() = Some(copy_confirm("alice@example.com (Example Inc)"));
        clock.advance(30_000);
        b.dialog_tick().await;
        let post = slack.calls().into_iter().find(|c| c.starts_with("dialog C1")).expect("asked");
        eprintln!("--- asked ---\n{post}");
        assert!(post.contains("without asking from then on") || post.contains("これからは聞かずに"), "{post}");
        assert!(agent.answered.lock().unwrap().is_empty(), "nothing pressed before the Owner");

        // The Owner presses Continue: written down for C1 and that account
        let req_id = b.dialog_pending.keys().next().unwrap().clone();
        b.on_perm_click(slack::PermClick {
            req_id,
            action: "dlg-0".into(),
            by: "U_OWNER".into(),
            state: serde_json::Value::Null,
            value: String::new(),
            message_ts: String::new(),
        })
        .await;
        settle().await;
        let file = dir.read_json_or(crate::accounts::COPY_FILE, serde_json::json!({}));
        assert!(file["allowed"]["C1"]["alice@example.com (Example Inc)"].is_string(), "{file}");

        // The next conversation in C1 going to the same account: pressed, not asked
        let before = slack.calls().iter().filter(|c| c.starts_with("dialog C1")).count();
        *agent.dialog.lock().unwrap() = Some(copy_confirm("alice@example.com (Example Inc)"));
        clock.advance(30_000);
        b.dialog_tick().await;
        settle().await;
        assert_eq!(slack.calls().iter().filter(|c| c.starts_with("dialog C1")).count(), before, "{:?}", slack.calls());
        assert_eq!(agent.answered.lock().unwrap().last(), Some(&Some(0)), "Continue was pressed");
        let line = slack.calls().into_iter().rev().find(|c| c.contains("alice@example.com") && !c.starts_with("dialog")).expect("told");
        eprintln!("--- told ---\n{line}");

        // Another account (another organisation): asked again
        b.accounts.copy_pressed.clear();
        *agent.dialog.lock().unwrap() = Some(copy_confirm("bob@example.org (Other Org)"));
        clock.advance(30_000);
        b.dialog_tick().await;
        assert!(slack.calls().iter().any(|c| c.starts_with("dialog C1") && c.contains("bob@example.org")), "{:?}", slack.calls());
    }

    /// A prompt already up when the Owner allows the same copy in another thread of the channel
    /// is taken down, saying why, and the screen under it is answered.
    #[tokio::test]
    async fn a_copy_prompt_already_up_goes_on_once_the_channel_allows_it() {
        let (d, slack, agent, clock) = flow_deps("copy-up");
        let dir = d.dir.clone();
        let (mut b, _fx) = Bridge::for_test(d);
        running_thread(&mut b, &agent).await;
        settle().await;
        b.stall.clear();
        *agent.dialog.lock().unwrap() = Some(copy_confirm("alice@example.com (Example Inc)"));
        clock.advance(30_000);
        b.dialog_tick().await;
        assert_eq!(b.dialog_pending.len(), 1);
        // Allowed in another thread of C1 meanwhile
        dir.write_json_atomic(crate::accounts::COPY_FILE, &serde_json::json!({"allowed": {"C1": {"alice@example.com (Example Inc)": "2026-12-08T14:00:00Z"}}}))
            .unwrap();
        clock.advance(30_000);
        b.dialog_tick().await;
        settle().await;
        assert!(b.dialog_pending.is_empty(), "the prompt came down");
        assert_eq!(agent.answered.lock().unwrap().as_slice(), &[Some(0)]);
        let taken = slack.calls().into_iter().find(|c| c.starts_with("update_md C1")).expect("rewritten");
        eprintln!("--- taken down ---\n{taken}");
        assert!(taken.contains("went on without asking"), "{taken}");
    }

    /// `account-change ask-never`: nothing is asked, and the thread is told what happened.
    #[tokio::test]
    async fn the_account_copy_is_never_asked_when_set_so() {
        let (d, slack, agent, clock) = flow_deps("copy-never");
        d.dir.write_json_atomic(crate::accounts::COPY_FILE, &serde_json::json!({"mode": "ask-never"})).unwrap();
        let (mut b, _fx) = Bridge::for_test(d);
        running_thread(&mut b, &agent).await;
        settle().await;
        b.stall.clear();
        *agent.dialog.lock().unwrap() = Some(copy_confirm("alice@example.com (Example Inc)"));
        clock.advance(30_000);
        b.dialog_tick().await;
        settle().await;
        assert!(!slack.calls().iter().any(|c| c.starts_with("dialog C1")), "{:?}", slack.calls());
        assert_eq!(agent.answered.lock().unwrap().as_slice(), &[Some(0)]);
        let line = slack.calls().into_iter().rev().find(|c| c.contains("alice@example.com")).expect("told");
        eprintln!("--- never ---\n{line}");
    }

    /// `account-change ask-every`: asked every time, and the Owner's Continue is not written down.
    #[tokio::test]
    async fn the_account_copy_is_asked_every_time_when_set_so() {
        let (d, slack, agent, clock) = flow_deps("copy-every");
        d.dir.write_json_atomic(crate::accounts::COPY_FILE, &serde_json::json!({"mode": "ask-every"})).unwrap();
        let dir = d.dir.clone();
        let (mut b, _fx) = Bridge::for_test(d);
        running_thread(&mut b, &agent).await;
        settle().await;
        b.stall.clear();
        *agent.dialog.lock().unwrap() = Some(copy_confirm("alice@example.com (Example Inc)"));
        clock.advance(30_000);
        b.dialog_tick().await;
        let post = slack.calls().into_iter().find(|c| c.starts_with("dialog C1")).expect("asked");
        assert!(!post.contains("from then on") && !post.contains("これからは"), "{post}");
        let req_id = b.dialog_pending.keys().next().unwrap().clone();
        b.on_perm_click(slack::PermClick {
            req_id,
            action: "dlg-0".into(),
            by: "U_OWNER".into(),
            state: serde_json::Value::Null,
            value: String::new(),
            message_ts: String::new(),
        })
        .await;
        let file = dir.read_json_or(crate::accounts::COPY_FILE, serde_json::json!({}));
        assert!(file["allowed"].is_null(), "{file}");
    }

    /// **Nobody has to speak first.** A modal that is not a tool call fires no hook, so it used
    /// to be noticed only when someone happened to send a message and the delivery was refused
    /// — a thread nobody was talking to just stopped. The quiet screens are looked at instead.
    #[tokio::test]
    async fn a_dialog_on_a_quiet_worker_reaches_the_thread_unprompted() {
        let (d, slack, agent, clock) = flow_deps("quiet-dialog");
        let (mut b, _fx) = Bridge::for_test(d);
        running_thread(&mut b, &agent).await;
        settle().await;
        *agent.dialog.lock().unwrap() = Some(crate::agent::Dialog {
            title: "Do you trust this folder?".into(),
            footer: "Enter to confirm \u{b7} Esc to cancel".into(),
            options: vec!["Yes, I trust it".into(), "No, exit".into()],
            details: vec![String::new(), String::new()],
            asked: false,
            context: Vec::new(),
            selected: 1,
        });
        // Not a word from anyone, and nothing pending either: the thread has settled, so the
        // silence watch has already let go of it. **That is the case this is for** — an idle
        // worker nobody is waiting on is the one whose dialog no one would notice
        b.stall.clear();
        clock.advance(30_000);
        b.dialog_tick().await;
        assert!(
            slack.calls().iter().any(|c| c.starts_with("dialog C1") && c.contains("No, exit")),
            "the quiet worker's dialog was never offered: {:?}",
            slack.calls()
        );
        let asked = slack.calls().iter().filter(|c| c.starts_with("dialog C1")).count();

        // Asked once, not once a round, while the same question is still on the screen
        clock.advance(30_000);
        b.dialog_tick().await;
        assert_eq!(
            slack.calls().iter().filter(|c| c.starts_with("dialog C1")).count(),
            asked,
            "the same modal was offered again: {:?}",
            slack.calls()
        );

        // **A prompt nobody clicked must not hold the window for ever.** Once the screen moves
        // on, the old post says so and the new dialog is offered -- before this, the first
        // unanswered prompt blocked every dialog after it (real machine, 2026-09-25)
        *agent.dialog.lock().unwrap() = Some(crate::agent::Dialog {
            title: "Select model".into(),
            footer: "Enter to set as default \u{b7} Esc to cancel".into(),
            options: vec!["Opus".into(), "Fable".into()],
            details: vec![String::new(), String::new()],
            selected: 0,
            asked: false,
            context: Vec::new(),
        });
        clock.advance(30_000);
        b.dialog_tick().await;
        assert!(
            slack.calls().iter().any(|c| c.contains("Select model")),
            "the next dialog was never offered: {:?}",
            slack.calls()
        );
        assert!(
            slack.calls().iter().any(|c| c.starts_with("update_md C1") && c.contains("buttons do nothing")),
            "the prompt it replaced was left looking live: {:?}",
            slack.calls()
        );
    }

    /// **The start-up watch owns a starting window's screen.** It answers the workspace-trust
    /// screen itself; the scan offering the same screen raced it and told the asking thread a
    /// person was needed for a screen answered a second later (real machine, 2026-11-10). Once
    /// the watch has ended with the window still starting, the screen is stuck: offer it.
    #[tokio::test]
    async fn a_starting_window_under_the_spawn_watch_is_not_offered_until_the_watch_ends() {
        let (d, slack, agent, clock) = flow_deps("spawn-watch-trust");
        let (mut b, _fx) = Bridge::for_test(d);
        let sid = running_thread(&mut b, &agent).await;
        settle().await;
        // Back to the moment before the first prompt: still starting, the watch still running
        b.workers.mark_starting(&sid);
        b.spawn_watching.lock().unwrap().insert(sid.clone());
        *agent.dialog.lock().unwrap() = Some(crate::agent::Dialog {
            title: "Quick safety check: Is this a project you created or one you trust?".into(),
            footer: "Enter to confirm \u{b7} Esc to cancel".into(),
            options: vec!["No, exit".into(), "Yes, I trust this folder".into()],
            details: vec![String::new(), String::new()],
            asked: false,
            context: Vec::new(),
            selected: 0,
        });
        b.stall.clear();
        clock.advance(30_000);
        b.dialog_tick().await;
        assert!(
            !slack.calls().iter().any(|c| c.starts_with("dialog C1")),
            "the screen the start-up watch answers was offered to the thread: {:?}",
            slack.calls()
        );

        // The watch ran out and the window never took its first prompt: a stuck screen
        b.spawn_watching.lock().unwrap().remove(&sid);
        clock.advance(30_000);
        b.dialog_tick().await;
        assert!(
            slack.calls().iter().any(|c| c.starts_with("dialog C1") && c.contains("trust this folder")),
            "a trust screen left after the watch was never offered: {:?}",
            slack.calls()
        );
    }

    /// **A question outlives the Bridge that asked it.** The pending table lived only in
    /// memory, so an update emptied it and the buttons went dead: a click carried an id nobody
    /// recognised and was dropped in silence, while the dialog sat on the agent's screen where
    /// a keypress would still have answered it (user, 2026-09-25, mid-answer).
    #[tokio::test]
    async fn the_buttons_still_answer_after_the_bridge_restarts() {
        let (d, slack, agent, clock) = flow_deps("dialog-restart");
        let (mut b, _fx) = Bridge::for_test(d.clone());
        running_thread(&mut b, &agent).await;
        *agent.dialog.lock().unwrap() = Some(crate::agent::Dialog {
            title: "Which one next?".into(),
            footer: "Enter to select \u{b7} Esc to cancel".into(),
            options: vec!["Keep going".into(), "Stop here".into()],
            details: vec![String::new(), String::new()],
            selected: 0,
            asked: true,
            context: Vec::new(),
        });
        b.offer_dialog("@0", "C1", ROOT, &LogCtx::default()).await;
        let req_id = b.dialog_pending.keys().next().expect("a prompt is waiting").clone();

        // The Bridge goes away and a new one comes up on the same records
        drop(b);
        let (mut next, _fx2) = Bridge::for_test(d);
        assert!(next.dialog_pending.is_empty(), "nothing is remembered across a restart");
        next.adopt_dialog_prompts(&LogCtx::default());

        *agent.dialog.lock().unwrap() = Some(crate::agent::Dialog {
            title: "Which one next?".into(),
            footer: "Enter to select \u{b7} Esc to cancel".into(),
            options: vec!["Keep going".into(), "Stop here".into()],
            details: vec![String::new(), String::new()],
            selected: 0,
            asked: true,
            context: Vec::new(),
        });
        // **Not asked twice.** Before the restart the prompt names the window `@0`; after it, the
        // new Bridge only knows the worker by name, so a match on the window string missed it
        // and the watch posted the same question again (real machine, 2026-09-25)
        let posts = |s: &FakeChat| s.calls().iter().filter(|c| c.starts_with("dialog C1")).count();
        let before = posts(&slack);
        clock.advance(30_000);
        next.dialog_tick().await;
        assert_eq!(posts(&slack), before, "asked again after the restart: {:?}", slack.calls());

        next.on_perm_click(slack::PermClick {
            req_id,
            action: "dlg-1".into(),
            by: "U_OWNER".into(),
            state: serde_json::Value::Null,
            value: String::new(),
            message_ts: String::new(),
        })
        .await;
        assert_eq!(
            *agent.answered.lock().unwrap(),
            vec![Some(1)],
            "the click reached the agent's screen: {:?}",
            slack.calls()
        );
    }

    /// **The question tool is never put to a person as "may this run?"**, whatever its shape. A
    /// multi-select question fell outside what the hook takes and landed on the old permission
    /// prompt — the person was asked for permission to be asked something (real machine,
    /// 2026-09-25). It is allowed, and the screen watch takes it from there.
    #[tokio::test]
    async fn a_multi_select_question_is_allowed_without_asking() {
        let (d, slack, agent, _clock) = flow_deps("question-multi");
        let (mut b, _fx) = Bridge::for_test(d);
        let sid = running_thread(&mut b, &agent).await;
        let (tx, rx) = tokio::sync::oneshot::channel();
        b.on_hook(HookEvent {
            kind: "perm".into(),
            session_id: sid,
            payload: serde_json::json!({
                "tool_name": "AskUserQuestion",
                "tool_use_id": "toolu_m",
                "tool_input": {"questions": [{
                    "question": "Which ones?",
                    "header": "Pick",
                    "multiSelect": true,
                    "options": [
                        {"label": "Build", "description": ""},
                        {"label": "Status", "description": ""},
                    ],
                }]},
            }),
            respond: Some(tx),
        })
        .await;
        // Bounded: sent to the permission prompt instead, the hook waits for a click that never
        // comes, and an unbounded await hangs the whole suite rather than failing this test
        let answer = tokio::time::timeout(Duration::from_secs(2), rx)
            .await
            .expect("the tool was left waiting for a person instead of being allowed")
            .unwrap();
        assert!(answer.to_string().contains("\"allow\""), "{answer}");
        assert!(
            !slack.calls().iter().any(|c| c.starts_with("perm ")),
            "asked for permission to ask: {:?}",
            slack.calls()
        );
    }

    /// A message sent while the question's form waits is refused by the dialog, and that refusal
    /// used to offer the dialog again — replacing the form with rows read off the screen. The
    /// form stays, and the message goes in once the question is answered.
    #[tokio::test]
    async fn a_message_sent_while_the_form_waits_leaves_the_form_alone() {
        use std::sync::atomic::Ordering::SeqCst;
        let (d, slack, agent, _clock) = flow_deps("form-then-message");
        let ((mut b, _fx), mut deliv) = Bridge::for_test_with_deliveries(d);
        let sid = running_thread(&mut b, &agent).await;
        let (tx, _rx) = tokio::sync::oneshot::channel();
        b.on_hook(HookEvent {
            kind: "perm".into(),
            session_id: sid,
            payload: serde_json::json!({
                "tool_name": "AskUserQuestion",
                "tool_use_id": "toolu_q",
                "tool_input": {"questions": [{
                    "question": "Which one next?", "header": "Next", "multiSelect": true,
                    "options": [{"label": "Keep going", "description": ""}, {"label": "Stop here", "description": ""}],
                }]},
            }),
            respond: Some(tx),
        })
        .await;
        // The dialog is up, so the next message is refused
        agent.fail_deliver.store(true, SeqCst);
        *agent.dialog.lock().unwrap() = Some(crate::agent::Dialog {
            title: "Which one next?".into(),
            footer: "Enter to select \u{b7} Esc to cancel".into(),
            options: vec!["Keep going".into(), "Stop here".into(), "Type something".into()],
            details: vec![String::new(); 3],
            selected: 0,
            asked: false,
            context: Vec::new(),
        });
        b.on_inbound(&in_thread("1782000000.000200", "while you wait")).await;
        settle_deliveries(&mut b, &mut deliv).await;
        let calls = slack.calls();
        assert!(!calls.iter().any(|c| c.starts_with("dialog C1")), "the form was replaced: {calls:?}");
        assert_eq!(calls.iter().filter(|c| c.starts_with("questions C1")).count(), 1, "{calls:?}");
        assert!(!calls.iter().any(|c| c.contains("Couldn't hand this to the agent")), "{calls:?}");
    }

    /// **A thread waiting on a person says so.** Held at a question it used to spin like every
    /// busy thread; now it goes `suspended`, which Slack marks in the sidebar, and goes back to
    /// working the moment someone answers — not at the next hook, which only re-arms the
    /// silence watch and would have left the "waiting on you" mark up while the agent worked.
    #[tokio::test]
    async fn a_thread_waiting_on_a_question_is_marked_waiting_until_answered() {
        let (d, slack, agent, _clock) = flow_deps("presence");
        let (mut b, _fx) = Bridge::for_test(d);
        let sid = running_thread(&mut b, &agent).await;
        settle().await;
        let statuses = |s: &FakeChat| -> Vec<String> {
            s.calls().into_iter().filter(|c| c.starts_with("status C1")).collect()
        };

        *agent.dialog.lock().unwrap() = Some(crate::agent::Dialog {
            title: "Which one next?".into(),
            footer: String::new(),
            options: vec!["Keep going".into(), "Stop here".into()],
            details: vec![String::new(), String::new()],
            selected: 0,
            asked: true,
            context: Vec::new(),
        });
        let (tx, _rx) = tokio::sync::oneshot::channel();
        b.on_hook(HookEvent {
            kind: "perm".into(),
            session_id: sid,
            payload: serde_json::json!({
                "tool_name": "AskUserQuestion",
                "tool_use_id": "toolu_q",
                "tool_input": {"questions": [{
                    "question": "Which one next?",
                    "header": "Next",
                    "multiSelect": false,
                    "options": [
                        {"label": "Keep going", "description": ""},
                        {"label": "Stop here", "description": ""},
                    ],
                }]},
            }),
            respond: Some(tx),
        })
        .await;
        settle().await;
        assert_eq!(
            statuses(&slack).last().map(String::as_str),
            Some(format!("status C1 {ROOT} waiting").as_str()),
            "{:?}",
            slack.calls()
        );

        let req_id = b.dialog_pending.keys().next().unwrap().clone();
        b.on_perm_click(slack::PermClick {
            req_id,
            action: "dlg-0".into(),
            by: "U_OWNER".into(),
            state: serde_json::Value::Null,
            value: String::new(),
            message_ts: String::new(),
        })
        .await;
        settle().await;
        assert_eq!(
            statuses(&slack).last().map(String::as_str),
            Some(format!("status C1 {ROOT} busy").as_str()),
            "still marked waiting after the answer: {:?}",
            slack.calls()
        );
    }

    /// The hook an MCP server's confirmation comes by. Returns where its answer arrives.
    async fn server_asks(b: &mut Bridge, sid: &str, payload: serde_json::Value) -> tokio::sync::oneshot::Receiver<serde_json::Value> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        b.on_hook(HookEvent { kind: "confirm".into(), session_id: sid.into(), payload, respond: Some(tx) }).await;
        settle().await;
        rx
    }

    fn form_click(b: &Bridge, action: &str, by: &str, state: serde_json::Value) -> slack::PermClick {
        slack::PermClick {
            req_id: b.confirm_pending.keys().next().expect("a form is up").clone(),
            action: action.into(),
            by: by.into(),
            state,
            value: String::new(),
            message_ts: String::new(),
        }
    }

    /// Google's permission form: every answer is in the thread, only the Owner's pick is sent, an
    /// empty one never is, and the call it is about is named.
    #[tokio::test]
    async fn a_servers_permission_is_answered_with_what_the_owner_picked() {
        let (d, slack, agent, _clock) = flow_deps("confirm-pick");
        let (mut b, _fx) = Bridge::for_test(d);
        let sid = running_thread(&mut b, &agent).await;
        b.on_hook(HookEvent {
            kind: "progress".into(),
            session_id: sid.clone(),
            payload: serde_json::json!({"hook_event_name": "PreToolUse", "tool_name": "mcp__gmail__search_threads", "tool_use_id": "t1",
                "tool_input": {"query": "from:bob invoice"}}),
            respond: None,
        })
        .await;
        let mut rx = server_asks(&mut b, &sid, crate::agent::confirmation::tests::permission_payload()).await;
        let calls = slack.calls();
        assert!(calls.iter().any(|c| c.starts_with("confirm C1") && c.contains("search_threads query: from:bob invoice")), "{calls:?}");
        assert!(calls.iter().any(|c| *c == format!("status C1 {ROOT} waiting")), "{calls:?}");

        // Someone else's press, then the Owner's with nothing chosen: nothing is sent
        b.on_perm_click(form_click(&b, "dlg-pick-0", "U_OTHER", serde_json::Value::Null)).await;
        b.on_perm_click(form_click(&b, "dlg-submit", "U_OWNER", serde_json::Value::Null)).await;
        b.on_perm_click(form_click(&b, "dlg-pick-7", "U_OWNER", serde_json::Value::Null)).await;
        assert!(rx.try_recv().is_err());
        assert!(slack.calls().iter().any(|c| c.contains("Not sent yet")), "{:?}", slack.calls());

        b.on_perm_click(form_click(&b, "dlg-pick-0", "U_OWNER", serde_json::Value::Null)).await;
        let out = rx.await.unwrap();
        assert_eq!(out["hookSpecificOutput"]["action"], "accept");
        assert_eq!(out["hookSpecificOutput"]["content"], serde_json::json!({"approval_choice": "ALLOW_ONCE"}));
        assert!(b.confirm_pending.is_empty() && b.threads.get(ROOT).unwrap().confirm_prompts.is_empty());
        settle().await;
        let calls = slack.calls();
        assert!(calls.iter().any(|c| c.starts_with("update_md") && c.contains("\u{2705} Allow once")), "{calls:?}");
        assert_eq!(calls.iter().rfind(|c| c.starts_with("status C1")), Some(&format!("status C1 {ROOT} busy")));
    }

    #[tokio::test]
    async fn a_servers_confirmation_can_be_declined_cancelled_and_ends_when_nobody_waits() {
        let (d, slack, agent, clock) = flow_deps("confirm-ends");
        let (mut b, _fx) = Bridge::for_test(d);
        let sid = running_thread(&mut b, &agent).await;
        for (action, want) in [("dlg-decline", "decline"), ("dlg-cancel", "cancel")] {
            let rx = server_asks(&mut b, &sid, crate::agent::confirmation::tests::form_payload()).await;
            b.on_perm_click(form_click(&b, action, "U_OWNER", serde_json::Value::Null)).await;
            let out = rx.await.unwrap();
            assert_eq!(out["hookSpecificOutput"]["action"], want);
            assert!(out["hookSpecificOutput"].get("content").is_none());
        }
        // The turn was stopped: Claude Code hung up
        drop(server_asks(&mut b, &sid, crate::agent::confirmation::tests::form_payload()).await);
        b.sweep_confirms().await;
        assert!(b.confirm_pending.is_empty());
        assert!(slack.calls().iter().any(|c| c.contains("no longer waits for this answer")), "{:?}", slack.calls());
        // Nobody for a day: cancelled, never accepted
        let mut rx = server_asks(&mut b, &sid, crate::agent::confirmation::tests::permission_payload()).await;
        clock.advance(23 * 3_600_000);
        b.sweep_confirms().await;
        assert!(rx.try_recv().is_err(), "still waits after 23 hours");
        clock.advance(3_600_000);
        b.sweep_confirms().await;
        assert_eq!(rx.await.unwrap()["hookSpecificOutput"]["action"], "cancel");
    }

    /// In an asked thread the choices go to whoever asked, and the Owner's pick there answers it.
    #[tokio::test]
    async fn a_servers_permission_in_an_asked_thread_is_picked_on_the_gateways_notice() {
        let (d, _slack, _agent, _clock) = flow_deps("confirm-asked");
        let (mut b, _fx) = Bridge::for_test(d);
        let (tx, mut up) = mpsc::unbounded_channel();
        b.ask_gateway = Some(tx);
        b.on_inbound(&agent_msg(ROOT, ROOT, "find the mail", crate::chat::DeliveryKind::Ask)).await;
        let sid = b.threads.get(ROOT).and_then(|e| e.agent_id.clone()).expect("an agent");
        on_hook_user_prompt_for_test(&mut b, &sid).await;
        let rx = server_asks(&mut b, &sid, crate::agent::confirmation::tests::permission_payload()).await;
        let (conf, input) = std::iter::from_fn(|| up.try_recv().ok())
            .find_map(|f| match f {
                crate::bridge::gateway::link::LinkFrame::PermAsk { conf_id, input, .. } => Some((conf_id, input)),
                _ => None,
            })
            .expect("it goes to the gateway");
        assert_eq!(input["rows"], serde_json::json!(["Allow once", "Always allow this tool", "Don't allow"]));
        let mut pick = gateway_says(&conf, false, false);
        pick.by = "<@U_OWNER>".into();
        pick.state["pick"] = "Don't allow".into();
        b.on_perm_click(pick).await;
        assert_eq!(rx.await.unwrap()["hookSpecificOutput"]["content"], serde_json::json!({"approval_choice": "DENY_ONCE"}));
        let (_, rest) = perm_frames(&mut up);
        assert!(rest.iter().any(|f| f.contains("PermApplied") && f.contains("Ok(")), "{rest:?}");
        // A form of several fields: whoever asked is told a person is needed there
        let _rx = server_asks(&mut b, &sid, crate::agent::confirmation::tests::form_payload()).await;
        let (asks, rest) = perm_frames(&mut up);
        assert!(asks.is_empty() && rest.iter().any(|f| f.contains("NeedsHuman")), "{asks:?} {rest:?}");
    }

    /// A restart while it waits: the old form says so, and what Claude Code then draws on its screen
    /// is offered with its choices, or, when it has none to press, with what to do.
    #[tokio::test]
    async fn a_servers_form_found_on_the_screen_offers_its_choices_never_an_empty_accept() {
        let (d, slack, agent, _clock) = flow_deps("confirm-screen");
        std::fs::write(d.dir.join("threads.json"), r#"{"1.1":{"session_id":"s1","channel_id":"C1","confirmPrompts":["9.9"]}}"#).unwrap();
        let (mut b, _fx) = Bridge::for_test(d);
        b.fold_stale_perm_prompts(&LogCtx::default()).await;
        assert!(slack.calls().iter().any(|c| c.starts_with("update C1 9.9") && c.contains("Nothing was allowed")), "{:?}", slack.calls());
        assert!(b.threads.entries["1.1"].confirm_prompts.is_empty());

        let form = |options: &[&str]| crate::agent::Dialog {
            title: "MCP server \u{201c}gmail\u{201d} requests your input".into(),
            footer: String::new(),
            options: options.iter().map(|o| o.to_string()).collect(),
            details: vec![String::new(); options.len()],
            selected: 0,
            asked: false,
            context: vec!["Do you want to allow this?".into(), "Allow it?".into()],
        };
        *agent.dialog.lock().unwrap() = Some(form(&["Allow once", "Don't allow"]));
        assert!(b.offer_dialog("@1", "C1", "1.1", &LogCtx::default()).await);
        let req_id = b.dialog_pending.keys().next().unwrap().clone();
        b.on_perm_click(slack::PermClick {
            req_id,
            action: "dlg-1".into(),
            by: "U_OWNER".into(),
            state: serde_json::Value::Null,
            value: String::new(),
            message_ts: String::new(),
        })
        .await;
        assert_eq!(*agent.answered.lock().unwrap(), vec![Some(1)]);
        // Refused reads as refused, as it does under the form itself
        assert!(slack.calls().iter().any(|c| c.contains("\u{1f6ab} Don't allow")), "{:?}", slack.calls());
        *agent.dialog.lock().unwrap() = Some(form(&[]));
        assert!(b.offer_dialog("@1", "C1", "1.1", &LogCtx::default()).await);
        assert!(b.dialog_pending.values().next().unwrap().dialog.form().unwrap().unreadable);
    }

    /// **A question in words marks the thread waiting too**, though no prompt is up: it stays marked
    /// after the turn, over a restart, and until the person writes.
    #[tokio::test]
    async fn a_question_in_words_marks_the_thread_waiting_until_the_person_answers() {
        let (d, slack, agent, _clock) = flow_deps("asked-in-words");
        let dir = d.dir.clone();
        let (mut b, _fx) = Bridge::for_test(d);
        let sid = running_thread(&mut b, &agent).await;
        b.activity.lock().unwrap().marks = crate::bridge::marks::Marks::load(&dir);
        let last = |s: &FakeChat| s.calls().into_iter().filter(|c| c.starts_with("status C1")).next_back().unwrap_or_default();
        let say = |text: &str, kind: &str| {
            let mut d = dispo("reply", &[ROOT], Some(text), &sid);
            d.channel_id = "C1".into();
            d.body.as_mut().unwrap().kind = kind.into();
            d
        };
        b.on_disposition(say("いま調べています。続けてよいですか?", "progress")).await;
        settle().await;
        assert_eq!(last(&slack), format!("status C1 {ROOT} idle"), "a progress line asks nothing");
        b.on_disposition(say("2つあります。\n\nこの順で進めてよいですか?", "")).await;
        settle().await;
        assert_eq!(last(&slack), format!("status C1 {ROOT} waiting"));

        let key = ThreadKey::new("C1", ROOT);
        assert_eq!(crate::bridge::marks::Marks::load(&dir).asking(), [key.clone()], "a restart finds it");
        b.activity.lock().unwrap().turn_end(&key, 0);
        let standing = |b: &Bridge| b.activity.lock().unwrap().standing(&key, true, false, 0).0;
        assert_eq!(standing(&b), crate::bridge::gateway::home::State::Question);

        // Another thread's answer sets it to work, and is not what it waits for
        let mut other = agent_msg(ROOT, "1782000000.000650", "done here", crate::chat::DeliveryKind::Reply);
        other.channel = "C1".into();
        b.on_inbound(&other).await;
        b.activity.lock().unwrap().turn_start(&key, 0);
        settle().await;
        assert_eq!(standing(&b), crate::bridge::gateway::home::State::Working);
        b.activity.lock().unwrap().turn_end(&key, 0);
        assert_eq!(standing(&b), crate::bridge::gateway::home::State::Question, "still the person's to answer");
        b.on_disposition(say("受け取りました。", "progress")).await;
        settle().await;
        assert_eq!(last(&slack), format!("status C1 {ROOT} waiting"));

        let mut yes = channel_msg("1782000000.000700", "U_OWNER", "<@B0> yes");
        yes.thread_ts = Some(ROOT.into());
        b.on_inbound(&yes).await;
        settle().await;
        assert_eq!(last(&slack), format!("status C1 {ROOT} busy"));
        assert!(crate::bridge::marks::Marks::load(&dir).asking().is_empty());
        b.on_disposition(say("進めました。", "")).await;
        settle().await;
        assert_eq!(last(&slack), format!("status C1 {ROOT} idle"));
    }

    /// The turn ends with a build running in the background: the thread is at work until that is over.
    #[tokio::test]
    async fn a_turn_that_leaves_a_build_running_is_at_work_on_the_home() {
        use crate::bridge::gateway::home::State;
        let (d, _slack, agent, _clock) = flow_deps("left-running");
        let (mut b, _fx) = Bridge::for_test(d);
        let sid = running_thread(&mut b, &agent).await;
        let mut said = dispo("reply", &[ROOT], Some("この順で進めてよいですか?"), &sid);
        said.channel_id = "C1".into();
        b.on_disposition(said).await;
        for (tasks, state) in [(serde_json::json!([{"id": "b1", "type": "shell", "status": "running"}]), State::Working), (serde_json::json!([]), State::Question)] {
            let payload = serde_json::json!({"stop_hook_active": false, "background_tasks": tasks});
            b.on_hook(HookEvent { kind: "stop".into(), session_id: sid.clone(), payload, respond: None }).await;
            let now = b.deps.clock.now_ms();
            assert_eq!(b.activity.lock().unwrap().standing(&ThreadKey::new("C1", ROOT), true, false, now).0, state);
        }
    }

    /// In a thread another agent opened, whatever a reply asks is that agent's to answer or to take to
    /// the person: the person is asked in the thread on top, and only waited for there.
    #[tokio::test]
    async fn a_question_to_the_asking_agent_waits_for_no_person() {
        let (mut b, _up, sid) = asked_thread("asked-back").await;
        let key = ThreadKey::new("C_ADMIN", ROOT);
        let mut d = dispo("reply", &[ROOT], Some("Which one?"), &sid);
        d.body.as_mut().unwrap().kind = "question".into();
        b.on_disposition(d).await;
        assert_eq!(b.activity.lock().unwrap().marks.get(&key).asked, None);
        let mut d = dispo("reply", &[ROOT], Some("Please sign in."), &sid);
        d.body.as_mut().unwrap().needs_human = true;
        b.on_disposition(d).await;
        assert_eq!(b.activity.lock().unwrap().marks.get(&key).asked, None);
    }

    /// What the threads wait for is read again with the rest, and kept from there on.
    #[tokio::test]
    async fn a_reload_takes_the_marks_from_disk() {
        let (d, _slack, _agent, _clock) = flow_deps("reload-marks");
        let dir = d.dir.clone();
        let ((mut b, _fx), _deliv) = Bridge::for_test_with_deliveries(d);
        let (settled, open) = (ThreadKey::new("C1", "1.1"), ThreadKey::new("C1", "2.2"));
        b.activity.lock().unwrap().marks = crate::bridge::marks::Marks::load(&dir);
        for key in [&settled, &open] {
            b.activity.lock().unwrap().marks.asked(key, 5);
        }
        let mut on_disk: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join(crate::bridge::marks::FILE)).unwrap()).unwrap();
        on_disk["rows"].as_object_mut().unwrap().remove(&settled.to_string());
        std::fs::write(dir.join(crate::bridge::marks::FILE), on_disk.to_string()).unwrap();
        b.reload_from_disk();
        assert_eq!(b.activity.lock().unwrap().marks.asking(), [open.clone()]);
        b.activity.lock().unwrap().marks.ended(&open, true, 9);
        assert!(crate::bridge::marks::Marks::load(&dir).asking().is_empty(), "still saved at each change");
    }

    /// A thread a scheduled run opened is known as one until a person writes in it, and what it asks waits
    /// for the Owner: the run has nobody to take it to.
    #[tokio::test]
    async fn a_scheduled_runs_thread_is_its_own_until_a_person_writes() {
        use crate::chat::DeliveryKind::{Ask, Task};
        let run_of = |b: &Bridge| b.threads.get(ROOT).and_then(|e| e.opened_by_run.clone());
        for (name, kind, origin, want) in [
            ("run-ask", Ask, "QS1-R1", Some("S1-R1")),
            // Into the run's own channel
            ("run-task", Task, "QS1-R1", Some("S1-R1")),
            ("other-ask", Ask, "C_LAN", None),
        ] {
            let (d, _slack, _agent, _clock) = flow_deps(name);
            let dir = d.dir.clone();
            let ((mut b, _fx), mut deliv) = Bridge::for_test_with_deliveries(d);
            let from = |ts: &str| {
                let mut m = agent_msg(ROOT, ts, "check this", kind);
                m.from_agent.as_mut().unwrap().channel = Some(origin.into());
                m
            };
            b.on_inbound(&from(ROOT)).await;
            settle_deliveries(&mut b, &mut deliv).await;
            assert_eq!(run_of(&b).as_deref(), want, "{name}");
            let on_disk = |dir: &crate::state_dir::StateDir| crate::bridge::state::Threads::load(dir).get(ROOT).and_then(|e| e.opened_by_run.clone());
            assert_eq!(on_disk(&dir).as_deref(), want, "{name}");

            let sid = b.threads.get(ROOT).and_then(|e| e.agent_id.clone()).unwrap();
            let mut d = dispo("reply", &[ROOT], Some("Which one?"), &sid);
            d.body.as_mut().unwrap().needs_human = true;
            b.on_disposition(d).await;
            let key = ThreadKey::new("C_ADMIN", ROOT);
            assert_eq!(b.activity.lock().unwrap().marks.get(&key).asked.is_some(), want.is_some(), "{name}");

            // The run again: still its thread. A person: theirs
            b.on_inbound(&from("1782000000.000500")).await;
            assert_eq!(run_of(&b).as_deref(), want, "{name}");
            let mut hi = channel_msg("1782000000.000700", "U_OWNER", "<@B0> and the other one?");
            hi.channel = "C_ADMIN".into();
            hi.thread_ts = Some(ROOT.into());
            b.on_inbound(&hi).await;
            assert_eq!((run_of(&b), on_disk(&dir)), (None, None), "{name}");
            b.on_inbound(&from("1782000000.000900")).await;
            assert_eq!(run_of(&b), None, "{name}: not taken back");
        }
    }

    /// **The watch leaves a live question alone.** The hook carries the agent's rows; the screen
    /// adds its own after them ("Type something.", "Chat about this"). Treating the two as
    /// different retired every question ten seconds after it went up and posted it again from
    /// the screen — on a real machine, the question vanished and came back.
    #[tokio::test]
    async fn a_question_from_the_hook_is_not_retired_by_the_screen_that_shows_it() {
        let (d, slack, agent, clock) = flow_deps("question-vs-screen");
        let (mut b, _fx) = Bridge::for_test(d);
        let sid = running_thread(&mut b, &agent).await;
        let (tx, _rx) = tokio::sync::oneshot::channel();
        b.on_hook(HookEvent {
            kind: "perm".into(),
            session_id: sid,
            payload: serde_json::json!({
                "tool_name": "AskUserQuestion",
                "tool_use_id": "toolu_q",
                "tool_input": {"questions": [{
                    "question": "Which one next?",
                    "header": "Next",
                    "multiSelect": false,
                    "options": [
                        {"label": "Keep going", "description": ""},
                        {"label": "Stop here", "description": ""},
                    ],
                }]},
            }),
            respond: Some(tx),
        })
        .await;
        // What the screen then shows: the same rows, the TUI's own after them, its own heading
        *agent.dialog.lock().unwrap() = Some(crate::agent::Dialog {
            title: "\u{2610} Next".into(),
            footer: "Enter to select \u{b7} Esc to cancel".into(),
            options: vec![
                "Keep going".into(),
                "Stop here".into(),
                "Type something.".into(),
                "Chat about this".into(),
            ],
            details: vec![String::new(); 4],
            selected: 0,
            asked: false,
            context: Vec::new(),
        });
        b.stall.clear();
        clock.advance(30_000);
        b.dialog_tick().await;
        let calls = slack.calls();
        assert_eq!(
            calls.iter().filter(|c| c.starts_with("dialog C1") || c.starts_with("questions C1")).count(),
            1,
            "the question was posted again: {calls:?}"
        );
        assert!(
            !calls.iter().any(|c| c.contains("buttons do nothing")),
            "the live question was retired: {calls:?}"
        );
    }

    /// **A worker that outlived a Bridge restart still gets its question asked.** The window
    /// table is rebuilt from hooks, so the remembered `@N` is gone for exactly the workers that
    /// have been running longest — and both the question and the watch that should have caught
    /// it gave up on the empty lookup. Seen on a real machine 2026-09-25: the dialog sat on the
    /// screen and the thread was told nothing.
    #[tokio::test]
    async fn a_question_reaches_the_thread_after_the_bridge_restarted_under_the_worker() {
        let (d, slack, agent, _clock) = flow_deps("question-inherited");
        let (mut b, _fx) = Bridge::for_test(d);
        let sid = running_thread(&mut b, &agent).await;
        *agent.dialog.lock().unwrap() = Some(crate::agent::Dialog {
            title: "Which one next?".into(),
            footer: "Enter to select \u{b7} Esc to cancel".into(),
            options: vec!["Keep going".into(), "Stop here".into()],
            details: vec![String::new(), String::new()],
            selected: 0,
            asked: false,
            context: Vec::new(),
        });
        // What a restart leaves behind: the session is known, its window id is not
        b.workers.warm_mut(&sid).window_id = None;

        let (tx, rx) = tokio::sync::oneshot::channel();
        b.on_hook(HookEvent {
            kind: "perm".into(),
            session_id: sid,
            payload: serde_json::json!({
                "tool_name": "AskUserQuestion",
                "tool_use_id": "toolu_q",
                "tool_input": {"questions": [{
                    "question": "Which one next?",
                    "header": "Next",
                    "multiSelect": false,
                    "options": [
                        {"label": "Keep going", "description": ""},
                        {"label": "Stop here", "description": ""},
                    ],
                }]},
            }),
            respond: Some(tx),
        })
        .await;
        assert!(rx.await.unwrap().to_string().contains("\"allow\""));
        assert!(
            slack.calls().iter().any(|c| c.starts_with("questions C1")),
            "the question never reached the thread: {:?}",
            slack.calls()
        );
    }

    /// The question dialog's hook carries the whole question, so the thread is shown **the
    /// question** rather than "may this tool run?", and the tool is let through at once.
    ///
    /// Asking for permission to ask was the wrong question twice over: the person had to say
    /// yes before seeing what they were being asked, and the hook gives up after two minutes,
    /// which froze the worker whenever the answer came later than that.
    #[tokio::test]
    async fn a_question_dialog_puts_its_own_question_in_the_thread() {
        let (d, slack, agent, _clock) = flow_deps("question");
        let (mut b, _fx) = Bridge::for_test(d);
        let sid = running_thread(&mut b, &agent).await;
        let web = with_owner_todos(&mut b);
        // What the agent's screen will show once the tool is allowed to run
        *agent.dialog.lock().unwrap() = Some(crate::agent::Dialog {
            title: "Which one next?".into(),
            footer: "Enter to select \u{b7} Esc to cancel".into(),
            options: vec!["Watch the screen".into(), "Update the laptop".into()],
            details: vec![String::new(), String::new()],
            asked: false,
            context: Vec::new(),
            selected: 0,
        });
        let (tx, rx) = tokio::sync::oneshot::channel();
        b.on_hook(HookEvent {
            kind: "perm".into(),
            session_id: sid,
            payload: serde_json::json!({
                "tool_name": "AskUserQuestion",
                "tool_use_id": "toolu_q",
                "tool_input": {"questions": [{
                    "question": "Which one next?",
                    "header": "Next",
                    "multiSelect": false,
                    "options": [
                        {"label": "Watch the screen", "description": "look at a quiet worker now and then"},
                        {"label": "Update the laptop", "description": "it is the only one left behind"},
                    ],
                }]},
            }),
            respond: Some(tx),
        })
        .await;
        let answer = rx.await.expect("the tool is answered at once");
        assert!(answer.to_string().contains("\"allow\""), "{answer}");
        assert!(
            !slack.calls().iter().any(|c| c.starts_with("perm ")),
            "asked for permission instead of asking the question: {:?}",
            slack.calls()
        );
        let posted = slack
            .calls()
            .into_iter()
            .find(|c| c.starts_with("questions C1"))
            .expect("the question never reached the thread");
        assert!(posted.contains("Which one next?"), "{posted}");

        // Submit carries what the form held: the second radio button
        let req_id = b.dialog_pending.keys().next().unwrap().clone();
        b.on_perm_click(slack::PermClick {
            req_id,
            action: "dlg-submit".into(),
            by: "U_OWNER".into(),
            state: serde_json::json!({"values": {"q0": {"qa0": {
                "type": "radio_buttons", "selected_option": {"value": "1"}
            }}}}),
            value: String::new(),
            message_ts: String::new(),
        })
        .await;
        assert_eq!(
            *agent.answered_questions.lock().unwrap(),
            vec![vec![crate::agent::Answer::Pick(1)]]
        );
        // The question was in the Owner's To-dos until it was answered
        settle().await;
        let calls = todo_calls(&web);
        assert_eq!(calls.iter().map(|(c, _)| *c).collect::<Vec<_>>(), [owner_todos::Call::Add, owner_todos::Call::Complete], "{calls:?}");
    }

    /// Every message to a thread whose posts can go into the Owner's To-dos says when to mark one, the
    /// answers of agents it asked included. A thread another channel's agent asked for is not told so.
    #[tokio::test]
    async fn a_thread_that_adds_owner_todos_is_told_when_to_mark_one() {
        let (d, _slack, agent, _clock) = flow_deps("owner-todo-note");
        let ((mut b, _fx), mut deliv) = Bridge::for_test_with_deliveries(d);
        let _web = with_owner_todos(&mut b);
        let _sid = running_thread(&mut b, &agent).await;
        let note = crate::agent::OWNER_TODO_NOTE;
        assert!(!b.owner_todo_thread("C_ELSEWHERE", ROOT) && b.owner_todo_thread("C1", ROOT));
        b.on_inbound(&in_thread("1782000000.000700", "and this?")).await;
        settle_deliveries(&mut b, &mut deliv).await;
        let last = agent.delivered.lock().unwrap().last().cloned().unwrap().1;
        assert!(last.contains(note) && last.contains("and this?"), "{last}");
        b.threads.entries.get_mut(ROOT).unwrap().asked_from =
            serde_json::from_value(serde_json::json!({ "channel": "C_UP", "thread_ts": "5.0", "state": "approved" })).unwrap();
        assert!(!b.owner_todo_thread("C1", ROOT));
        let plain = crate::bridge::inbound::envelope_guarded(&in_thread("1782000000.000800", "one more"), ROOT, None, None, None, false, 0);
        assert!(!plain.contains(note), "{plain}");
    }

    #[tokio::test]
    async fn the_agent_renames_the_thread_unless_a_person_named_it() {
        // Observed: the agent calls set_thread_title when the topic moves on, and the rename goes
        // out as a session rename. Once a person has named the thread in Slack, theirs stands.
        let (d, slack, agent, _clock) = flow_deps("rename");
        let ((mut b, mut fx), mut deliv) = Bridge::for_test_with_deliveries(d);
        let sid = running_thread(&mut b, &agent).await;
        let asked = |title: &str| bridge::Disposition {
            kind: "title",
            channel_id: "C1".into(),
            thread_ts: Some(ROOT.to_string()),
            message_ids: Vec::new(),
            session_id: sid.clone(),
            title: Some(bridge::TitleAsk::unanswered(title)),
            body: None,
        };
        // Nothing named it yet: the agent is told so, with an empty name
        b.on_inbound(&in_thread("1782000000.000200", "first")).await;
        settle_deliveries(&mut b, &mut deliv).await;
        let last = || agent.delivered.lock().unwrap().last().unwrap().1.clone();
        assert!(last().contains(r#" thread_title="""#), "{}", last());

        b.on_disposition(asked("the cache rewrite: <@U1>")).await;
        settle().await;
        // The mention and the `:` are gone — a name is read by a person, and Slack refuses both
        assert!(
            slack.calls().contains(&format!("rename C1 {ROOT} the cache rewrite")),
            "{:?}",
            slack.calls()
        );
        // Slack took it: the name is remembered, and the next delivery carries it
        b.on_cmd_fx(fx.recv().await.expect("the rename reports back")).await;
        b.on_inbound(&in_thread("1782000000.000300", "second")).await;
        settle_deliveries(&mut b, &mut deliv).await;
        assert!(last().contains(r#" thread_title="the cache rewrite""#), "{}", last());

        // A person renames it in Slack — from then on the agent's asking changes nothing, and
        // the agent is shown the person's name
        b.on_inbound(&renamed_by_hand(ROOT, "mine now")).await;
        let before = slack.calls().len();
        b.on_disposition(asked("something else")).await;
        settle().await;
        assert_eq!(slack.calls().len(), before, "{:?}", slack.calls());
        b.on_inbound(&in_thread("1782000000.000400", "third")).await;
        settle_deliveries(&mut b, &mut deliv).await;
        assert!(last().contains(r#" thread_title="mine now""#), "{}", last());
    }

    #[tokio::test]
    async fn the_agent_hears_whether_its_rename_took() {
        // Observed: an agent called set_thread_title with only a title. The thread came from its
        // session but the channel went to Slack empty (`channel_not_found`), and the tool still
        // answered "asked the bridge" — the failure was only in the log. And a thread whose parent
        // is a bot's post has no session in Slack yet, so the rename was `not_authorized`.
        let (d, slack, agent, _clock) = flow_deps("rename-outcome");
        let ((mut b, mut fx), _deliv) = Bridge::for_test_with_deliveries(d);
        let sid = running_thread(&mut b, &agent).await;
        settle().await; // the opening status goes out off the loop
        slack.sessionless.store(true, std::sync::atomic::Ordering::SeqCst);
        let ask = |title: &str| {
            let (answer, rx) = bridge::ToolAnswer::new();
            let d = bridge::Disposition {
                kind: "title",
                channel_id: String::new(),
                thread_ts: None,
                message_ids: Vec::new(),
                session_id: sid.clone(),
                title: Some(bridge::TitleAsk { name: title.to_string(), answer, auto: None }),
                body: None,
            };
            (d, rx)
        };
        let outcome = |rx| async { turn::title_outcome(rx, Duration::from_secs(2)).await };

        // Neither channel nor thread given: both come from the session. No session in Slack yet:
        // setting the status makes one, and the rename goes through on the second try
        let (d, rx) = ask("the cache rewrite");
        b.on_disposition(d).await;
        assert_eq!(outcome(rx).await, Ok("renamed this thread to \"the cache rewrite\"".to_string()));
        let calls = slack.calls();
        let renames: Vec<_> = calls.iter().filter(|c| c.starts_with("rename ")).collect();
        assert_eq!(renames, [&format!("rename C1 {ROOT} the cache rewrite"); 2], "{calls:?}");
        assert!(calls.contains(&format!("status C1 {ROOT} idle")), "{calls:?}");
        b.on_cmd_fx(fx.recv().await.expect("the rename reports back")).await;

        // Nothing usable left once the refused characters go: said so, nothing sent
        let (d, rx) = ask("、。");
        b.on_disposition(d).await;
        assert!(outcome(rx).await.unwrap_err().starts_with("not renamed: nothing usable"));

        // A person named it: the agent is told theirs stands (not an error — nothing to fix)
        b.on_inbound(&renamed_by_hand(ROOT, "mine now")).await;
        let (d, rx) = ask("something else");
        b.on_disposition(d).await;
        assert!(outcome(rx).await.unwrap().starts_with("not renamed: a person named this thread"));
    }

    #[tokio::test]
    async fn a_rename_slack_refuses_comes_back_as_an_error() {
        let (d, slack, agent, _clock) = flow_deps("rename-refused");
        let (mut b, _fx) = Bridge::for_test(d);
        let sid = running_thread(&mut b, &agent).await;
        slack.rename_refused.store(true, std::sync::atomic::Ordering::SeqCst);
        let (answer, rx) = bridge::ToolAnswer::new();
        b.on_disposition(bridge::Disposition {
            kind: "title",
            channel_id: "C1".into(),
            thread_ts: Some(ROOT.to_string()),
            message_ids: Vec::new(),
            session_id: sid,
            title: Some(bridge::TitleAsk { name: "x".into(), answer, auto: None }),
            body: None,
        })
        .await;
        let err = turn::title_outcome(rx, Duration::from_secs(2)).await.unwrap_err();
        assert_eq!(err, "not renamed: Slack refused \"x\" (Slack API error: invalid_name)");
    }

    #[tokio::test]
    async fn a_new_thread_is_left_for_the_agent_to_name() {
        // The thread's opening line is often a mention and a pasted link, and says nothing of what
        // the conversation turns out to be. The agent names it (set_thread_title); the Bridge doesn't.
        let (d, slack, agent, _clock) = flow_deps("session");
        let (mut b, _fx) = Bridge::for_test(d);
        running_thread(&mut b, &agent).await;
        settle().await;
        assert!(
            !slack.calls().iter().any(|c| c.starts_with(&format!("rename C1 {ROOT} "))),
            "{:?}",
            slack.calls()
        );
    }

    #[tokio::test]
    async fn silence_shows_the_thinking_status_once() {
        // Observed: the user_prompt hook arms the watchdog quietly; after SILENCE_MS with the
        // request unanswered, stall_tick sets "is thinking…" once and a second tick is a no-op.
        let (d, slack, agent, clock) = flow_deps("stall");
        let (mut b, _fx) = Bridge::for_test(d);
        running_thread(&mut b, &agent).await;
        clock.advance(slack::SILENCE_MS + 1);
        b.stall_tick();
        b.stall_tick();
        settle().await;
        let thinking = format!("status C1 {ROOT} busy");
        let shown = slack.calls().iter().filter(|c| **c == thinking).count();
        assert_eq!(shown, 1, "{:?}", slack.calls());
    }

    /// A limit more than a day away: the request is refused as before (no agent, no ack).
    #[tokio::test]
    async fn the_usage_limit_gate_refuses_a_new_thread() {
        let (d, slack, agent, clock) = flow_deps("limit");
        let (mut b, _fx) = Bridge::for_test(d);
        let until_ms = crate::clock::Clock::now_ms(clock.as_ref()) + 25 * 3_600_000;
        b.limited_until_ms = until_ms;
        b.on_inbound(&channel_msg(ROOT, "U_OWNER", "<@U_BOT> fix the tests"))
            .await;
        settle().await;
        assert!(agent.spawned.lock().unwrap().is_empty());
        let notice = crate::bridge::turn::limited_notice(until_ms);
        assert!(slack.calls().contains(&format!("post C1 {ROOT} {notice}")), "{:?}", slack.calls());
    }

    /// A limit within a day: the request is kept (and survives a restart), the Owner hears once,
    /// and at the reset it goes to Claude with a line in its thread.
    #[tokio::test]
    async fn a_request_at_the_limit_is_kept_and_handed_over_at_the_reset() {
        let (d, slack, agent, clock) = flow_deps("limit-hold");
        let dir = d.dir.clone();
        let (mut b, _fx) = Bridge::for_test(d);
        let until_ms = crate::clock::Clock::now_ms(clock.as_ref()) + 3_600_000;
        b.limited_until_ms = until_ms;
        b.on_inbound(&channel_msg(ROOT, "U_OWNER", "<@U_BOT> fix the tests")).await;
        settle().await;
        assert!(agent.spawned.lock().unwrap().is_empty(), "nothing runs at the limit");
        let kept = crate::bridge::limits::held_notice("default", until_ms);
        assert!(slack.calls().contains(&format!("post C1 {ROOT} {kept}")), "{:?}", slack.calls());
        assert_eq!(slack.calls().iter().filter(|c| c.starts_with("open_dm") || c.contains("usage limit")).count() >= 1, true, "{:?}", slack.calls());
        let file = std::fs::read_to_string(dir.join("held-requests.json")).unwrap();
        assert!(file.contains("fix the tests"), "{file}");

        // Not yet
        b.release_held().await;
        assert!(agent.spawned.lock().unwrap().is_empty());
        // At the reset
        clock.advance(3_600_001);
        b.release_held().await;
        settle().await;
        let released = crate::bridge::limits::released_notice();
        assert!(slack.calls().contains(&format!("post C1 {ROOT} {released}")), "{:?}", slack.calls());
        assert_eq!(agent.spawned.lock().unwrap().len(), 1, "handed to Claude (the duplicate check let it through)");
        assert!(!std::fs::read_to_string(dir.join("held-requests.json")).unwrap().contains("fix the tests"));
    }

    /// Each account has its own limit: `default` at its limit does not stop a channel on `eu`,
    /// and `eu` at its limit does not stop a `default` channel.
    #[tokio::test]
    async fn one_accounts_limit_does_not_stop_another() {
        let (d, slack, agent, clock) = flow_deps("limit-per-account");
        let eu = crate::accounts::folder(d.dir.path(), "U_OWNER", "eu");
        std::fs::create_dir_all(&eu).unwrap();
        crate::accounts::mark_signed_in(&eu);
        let (mut b, _fx) = Bridge::for_test(d);
        b.accounts.map.insert("C1".into(), serde_json::json!({"name": "eu", "from": "", "from_name": "", "channel_name": "c1", "machine": b.machine_name}));
        let now = crate::clock::Clock::now_ms(clock.as_ref());
        b.limited_until_ms = now + 3_600_000;
        assert_eq!(b.message_account("C1", ROOT), "eu");
        b.on_inbound(&channel_msg(ROOT, "U_OWNER", "<@U_BOT> fix the tests")).await;
        settle().await;
        assert_eq!(agent.spawned.lock().unwrap().len(), 1, "eu runs while default is at its limit: {:?}", slack.calls());

        b.limited_until_ms = 0;
        b.set_limit("eu", now + 3_600_000, None);
        assert!(b.limit_of("eu") > now);
        assert_eq!(b.message_account("C2", "1782000009.000100"), "default");
        let other = InboundMsg { channel: "C2".into(), ..channel_msg("1782000009.000100", "U_OWNER", "<@U_BOT> hello") };
        assert!(!b.limit_gate(&other, &ThreadKey::new("C2", "1782000009.000100"), "1782000009.000100"), "a default channel is not stopped by eu's limit");
    }

    /// **The Owner hears of a limit only when it stops a channel**, and the notice links that
    /// channel. The usage watch measures `default` on every machine, so `default` at 100% told the
    /// Owner "Claude on this account has stopped" on machines whose channels used other accounts
    /// (2026-12-11, nucbox and 3dwin).
    #[tokio::test]
    async fn a_limit_no_channel_uses_is_not_told_to_the_owner() {
        let (d, slack, agent, clock) = flow_deps("limit-unused");
        let eu = crate::accounts::folder(d.dir.path(), "U_OWNER", "eu");
        std::fs::create_dir_all(&eu).unwrap();
        crate::accounts::mark_signed_in(&eu);
        let (mut b, _fx) = Bridge::for_test(d);
        b.accounts.map.insert("C1".into(), serde_json::json!({"name": "eu", "from": "", "from_name": "", "channel_name": "c1", "machine": b.machine_name}));
        let now = crate::clock::Clock::now_ms(clock.as_ref());
        let dms = |slack: &FakeChat| slack.calls().into_iter().filter(|c| c.starts_with("post D-U_OWNER")).collect::<Vec<_>>();

        // `default` at its limit, found by the usage watch: no channel here uses it
        b.set_limit("default", now + 3_600_000, None);
        settle().await;
        assert!(dms(&slack).is_empty(), "{:?}", slack.calls());

        // `eu` at its limit: C1 chose it, so the Owner hears, with C1 as a link
        b.set_limit("eu", now + 3_600_000, None);
        settle().await;
        let got = dms(&slack);
        assert_eq!(got.len(), 1, "{got:?}");
        assert!(got[0].contains("<#C1>"), "{got:?}");
        let _ = agent;
    }

    /// **A conversation whose config folder is unknown counts on its recorded account.** A machine
    /// that cannot read a process's environment (Windows, macOS) and a thread started without its
    /// folder recorded: "no folder" read as `default`'s counted 101 of nucbox's `personal`
    /// conversations as `default`'s, and the Owner was told again (2026-12-11 23:55 JST).
    #[tokio::test]
    async fn a_conversation_with_no_folder_known_counts_on_its_recorded_account() {
        let (d, slack, agent, clock) = flow_deps("limit-recorded");
        let eu = crate::accounts::folder(d.dir.path(), "U_OWNER", "eu");
        std::fs::create_dir_all(&eu).unwrap();
        crate::accounts::mark_signed_in(&eu);
        let (mut b, _fx) = Bridge::for_test(d);
        running_thread(&mut b, &agent).await;
        let e = b.threads.entries.get_mut(ROOT).unwrap();
        e.account = Some("eu".into());
        e.config_dir = None;
        let now = crate::clock::Clock::now_ms(clock.as_ref());
        let dms = |slack: &FakeChat| slack.calls().into_iter().filter(|c| c.starts_with("post D-U_OWNER")).collect::<Vec<_>>();

        b.set_limit("default", now + 3_600_000, None);
        settle().await;
        assert!(dms(&slack).is_empty(), "{:?}", slack.calls());

        b.set_limit("eu", now + 3_600_000, None);
        settle().await;
        let got = dms(&slack);
        assert_eq!(got.len(), 1, "{got:?}");
        assert!(got[0].contains("<#C1>"), "{got:?}");
    }

    /// A channel on `default` with a live conversation: its limit is told, with the channel linked.
    #[tokio::test]
    async fn a_limit_that_stops_a_live_conversation_links_its_channel() {
        let (d, slack, agent, clock) = flow_deps("limit-live");
        let (mut b, _fx) = Bridge::for_test(d);
        running_thread(&mut b, &agent).await;
        let now = crate::clock::Clock::now_ms(clock.as_ref());
        b.set_limit("default", now + 3_600_000, None);
        settle().await;
        let got: Vec<String> = slack.calls().into_iter().filter(|c| c.starts_with("post D-U_OWNER")).collect();
        assert_eq!(got.len(), 1, "{:?}", slack.calls());
        assert!(got[0].contains("<#C1>") && !got[0].contains("this account") && !got[0].contains("このアカウント"), "{got:?}");
    }

    /// **The first `/usage` probe is a minute after start-up, not an hour.** The limit is held in
    /// memory, so for the hour after every restart none was known (2026-12-11).
    #[tokio::test]
    async fn the_first_usage_probe_is_a_minute_after_start_up() {
        let (d, _slack, agent, clock) = flow_deps("usage-first");
        let (mut b, _fx) = Bridge::for_test(d);
        b.started_at_ms = crate::clock::Clock::now_ms(clock.as_ref());
        *agent.usage.lock().unwrap() = Some(vec![crate::agent::UsageRow {
            label: "Current week (all models)".into(),
            pct: "100".into(),
            reset: "Nov 28, 11:09pm (UTC)".into(),
        }]);
        b.usage_tick().await;
        assert_eq!(b.limited_until_ms, 0, "not right at start-up");
        clock.advance(61_000);
        b.usage_tick().await;
        assert!(b.limited_until_ms != 0, "measured a minute after start-up");
    }

    /// **`/usage` showing no window at its limit lifts the gate**, whatever reset time was recorded.
    /// The gate used to move only when a window was at its limit, so a reset time read wrong (a
    /// year ahead) refused every request long after usage had dropped to 2% (seen 2026-11-28).
    #[tokio::test]
    async fn usage_below_the_limit_lifts_the_gate() {
        let row = |pct: &str| crate::agent::UsageRow {
            label: "Current session".into(),
            pct: pct.into(),
            reset: "Nov 28, 11:09pm (UTC)".into(),
        };
        let (d, _slack, agent, clock) = flow_deps("limit-lift");
        let (mut b, _fx) = Bridge::for_test(d);
        let now = crate::clock::Clock::now_ms(clock.as_ref());
        b.limited_until_ms = now + 365 * 24 * 3_600_000;

        // Unreadable `/usage` proves nothing — the gate stays
        b.on_usage_probe(Ok(String::new())).await;
        assert!(b.limited_until_ms > now);

        *agent.usage.lock().unwrap() = Some(vec![row("2")]);
        b.on_usage_probe(Ok(String::new())).await;
        assert_eq!(b.limited_until_ms, 0, "nothing at its limit — no gate");
    }

    /// **The week warns too.** Only the session row was read, so the week hit its limit at 23:23 on
    /// 2026-12-04 with the session at 63% and no warning at all. Each row keeps its own step.
    #[tokio::test]
    async fn the_weekly_limit_warns_once_per_step_on_its_own() {
        let rows = |session: &str, week: &str| {
            vec![
                crate::agent::UsageRow {
                    label: "Current session".into(),
                    pct: session.into(),
                    reset: "Dec 5, 2am (Asia/Tokyo)".into(),
                },
                crate::agent::UsageRow {
                    label: "Current week (all models)".into(),
                    pct: week.into(),
                    reset: "Dec 8, 3pm (Asia/Tokyo)".into(),
                },
            ]
        };
        let (d, slack, agent, _clock) = flow_deps("week-warn");
        let (mut b, _fx) = Bridge::for_test(d);
        running_thread(&mut b, &agent).await;
        let warnings = |s: &FakeChat| -> Vec<String> {
            s.calls().into_iter().filter(|c| c.starts_with("post ") && c.contains("\u{26a0}\u{fe0f}")).collect()
        };
        let probe = |session: &'static str, week: &'static str| {
            *agent.usage.lock().unwrap() = Some(rows(session, week));
        };

        probe("63", "85");
        b.on_usage_probe(Ok(String::new())).await;
        settle().await;
        let got = warnings(&slack);
        assert_eq!(got.len(), 1, "{got:?}");
        assert!(got[0].contains("85%") && (got[0].contains("weekly limit") || got[0].contains("週の上限")), "{got:?}");

        // The same reading again: nothing new
        b.on_usage_probe(Ok(String::new())).await;
        settle().await;
        assert_eq!(warnings(&slack).len(), 1);

        // 92%: the 90% step, once
        probe("63", "92");
        b.on_usage_probe(Ok(String::new())).await;
        settle().await;
        let got = warnings(&slack);
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(got[1].contains("92%"), "{got:?}");

        // The week rolls over: its steps re-arm, the session's are untouched
        probe("63", "10");
        b.on_usage_probe(Ok(String::new())).await;
        assert_eq!(b.usage_warned.get("Current week (all models)"), Some(&0));
        probe("63", "81");
        b.on_usage_probe(Ok(String::new())).await;
        settle().await;
        assert_eq!(warnings(&slack).len(), 3, "80% again in the new week");
        assert_eq!(b.usage_warned.get("Current session"), Some(&0), "the session never crossed");
    }

    /// Two rows crossing in one check make one post, not two.
    #[tokio::test]
    async fn rows_crossing_together_make_one_post() {
        let (d, slack, agent, _clock) = flow_deps("week-warn-both");
        let (mut b, _fx) = Bridge::for_test(d);
        running_thread(&mut b, &agent).await;
        *agent.usage.lock().unwrap() = Some(vec![
            crate::agent::UsageRow { label: "Current session".into(), pct: "82".into(), reset: "Dec 5, 2am (Asia/Tokyo)".into() },
            crate::agent::UsageRow { label: "Current week (all models)".into(), pct: "81".into(), reset: "Dec 8, 3pm (Asia/Tokyo)".into() },
        ]);
        b.on_usage_probe(Ok(String::new())).await;
        settle().await;
        let got: Vec<String> = slack.calls().into_iter().filter(|c| c.starts_with("post ") && c.contains("\u{26a0}\u{fe0f}")).collect();
        assert_eq!(got.len(), 1, "{got:?}");
        assert!(got[0].contains("82%") && got[0].contains("81%"), "{got:?}");
    }

    /// A new thread handed to a warm pool agent whose delivery fails is not lost: it waits in
    /// the queue for the retry, and the person is told (same as a failed delivery to a running
    /// thread).
    /// **One warning per spell of trouble, and a wait before trying again.** The message stays queued
    /// and the tick keeps coming round, so a window that refuses a delivery used to fill the thread with
    /// the same line every couple of seconds — and type the same text into the box each time (seen on a
    /// real machine 2026-09-22).
    #[tokio::test]
    async fn a_window_that_refuses_is_reported_once_and_left_alone_for_a_while() {
        let (d, slack, agent, clock) = flow_deps("refuses");
        let ((mut b, _fx), mut deliv) = Bridge::for_test_with_deliveries(d);
        running_thread(&mut b, &agent).await;
        agent.fail_deliver.store(true, std::sync::atomic::Ordering::SeqCst);

        b.on_inbound(&in_thread("1782000000.000200", "and this")).await;
        settle_deliveries(&mut b, &mut deliv).await;
        let complaints = |s: &FakeChat| {
            s.calls()
                .iter()
                .filter(|c| c.contains("Couldn't hand this to the agent"))
                .count()
        };
        assert_eq!(complaints(&slack), 1, "{:?}", slack.calls());
        let tried_once = agent.deliver_attempts.load(std::sync::atomic::Ordering::SeqCst);

        // The tick comes round again and again while the window is still refusing
        for _ in 0..5 {
            b.retry_pending(&LogCtx::default());
            settle_deliveries(&mut b, &mut deliv).await;
        }
        assert_eq!(complaints(&slack), 1, "said again: {:?}", slack.calls());
        assert_eq!(
            agent.deliver_attempts.load(std::sync::atomic::Ordering::SeqCst),
            tried_once,
            "typed in again while the window was still refusing"
        );

        // Once the wait is over it is tried again — and the message is still there to be delivered
        clock.advance(60_000);
        agent.fail_deliver.store(false, std::sync::atomic::Ordering::SeqCst);
        b.retry_pending(&LogCtx::default());
        settle_deliveries(&mut b, &mut deliv).await;
        let delivered = agent.delivered.lock().unwrap().clone();
        assert!(
            delivered.iter().any(|(_, t)| t.contains("and this")),
            "the message was never handed over after the wait: {delivered:?}"
        );
    }

    /// The shape that stopped a thread on 2026-09-24: a modal held the screen, the delivery was
    /// refused, and all the thread got was a warning naming a screen nobody there can reach.
    ///
    /// Now the modal's own rows come to the thread as buttons. Pressing one types the answer on
    /// the agent's screen and **lets the queued message go at once** — the whole point of the
    /// answer was to unblock it, so it must not sit out the refusal wait as well.
    #[tokio::test]
    async fn a_delivery_stopped_by_a_dialog_offers_its_rows_to_the_thread() {
        use std::sync::atomic::Ordering::SeqCst;
        let (d, slack, agent, _clock) = flow_deps("dialog");
        let ((mut b, _fx), mut deliv) = Bridge::for_test_with_deliveries(d);
        running_thread(&mut b, &agent).await;
        agent.fail_deliver.store(true, SeqCst);
        *agent.dialog.lock().unwrap() = Some(crate::agent::Dialog {
            title: "Grant the missing permissions in System Settings.".into(),
            footer: "Enter to confirm \u{b7} Esc to cancel".into(),
            options: vec!["Open System Settings".into(), "Try again".into()],
            details: vec![String::new(), String::new()],
            asked: false,
            context: Vec::new(),
            selected: 0,
        });

        b.on_inbound(&in_thread("1782000000.000200", "and this")).await;
        settle_deliveries(&mut b, &mut deliv).await;
        assert!(
            slack.calls().iter().any(|c| c.starts_with("dialog C1") && c.contains("Try again")),
            "the rows never reached the thread: {:?}",
            slack.calls()
        );
        assert!(
            !slack.calls().iter().any(|c| c.contains("Couldn't hand this to the agent")),
            "warned as well as asked: {:?}",
            slack.calls()
        );

        let req_id = b.dialog_pending.keys().next().expect("a prompt is waiting").clone();
        b.on_perm_click(slack::PermClick {
            req_id,
            action: "dlg-1".into(),
            by: "U_OWNER".into(),
            state: serde_json::Value::Null,
            value: String::new(),
            message_ts: String::new(),
        })
        .await;
        assert_eq!(*agent.answered.lock().unwrap(), vec![Some(1)]);
        assert!(
            slack.calls().iter().any(|c| c.contains("\u{2705} Try again")),
            "the prompt never said what was picked: {:?}",
            slack.calls()
        );

        agent.fail_deliver.store(false, SeqCst);
        b.retry_pending(&LogCtx::default());
        settle_deliveries(&mut b, &mut deliv).await;
        let delivered = agent.delivered.lock().unwrap().clone();
        assert!(
            delivered.iter().any(|(_, t)| t.contains("and this")),
            "the queued message never went in after the dialog was answered: {delivered:?}"
        );
    }

    /// **`status` links to where the conversation is now.** Linking to the thread's first message
    /// left a long thread to be scrolled by hand (user, 2026-09-22), so each message seen is
    /// remembered on the record and the link is built from that.
    #[tokio::test]
    async fn a_thread_remembers_the_message_to_link_to() {
        let (d, _slack, agent, _clock) = flow_deps("last-message");
        let ((mut b, _fx), mut deliv) = Bridge::for_test_with_deliveries(d);
        running_thread(&mut b, &agent).await;
        assert_eq!(
            b.threads.get(ROOT).and_then(|e| e.last_ts.clone()),
            Some(ROOT.to_string()),
            "the opening message is the newest one so far"
        );

        b.on_inbound(&in_thread("1782000000.000200", "and then this")).await;
        settle_deliveries(&mut b, &mut deliv).await;
        let e = b.threads.get(ROOT).expect("thread on the books");
        assert_eq!(e.last_ts.as_deref(), Some("1782000000.000200"));
        assert_eq!(e.last_text.as_deref(), Some("and then this"));
        assert!(e.topic.is_some(), "the opening line stays as the topic");

        // A notice the gateway hands the agent without posting it rides on a made-up ts that Slack has
        // no link for (three such links failed in `status`, 2026-12-06): it is not remembered
        let mut notice = in_thread("1782000000.000300", "The machine pve has been offline for 2 minutes");
        notice.from_agent = Some(crate::chat::AgentOrigin {
            channel: Some("C_ASKED".into()),
            thread_ts: Some("1782000000.000001".into()),
            kind: crate::chat::DeliveryKind::Notice,
            needs_human: false,
            quotes: Default::default(),
            auto_title: None,
            scheduled: None,
        });
        b.on_inbound(&notice).await;
        settle_deliveries(&mut b, &mut deliv).await;
        let e = b.threads.get(ROOT).expect("thread on the books");
        assert_eq!(e.last_ts.as_deref(), Some("1782000000.000200"), "the person's message stays the one to link to");
    }

    /// **A record is kept for `--resume`, so it is dropped when there is nothing left to resume.**
    /// Records outlived their agents forever otherwise (78 on a real machine, 21 of them resumable).
    /// A live window overrides the disk: a just-spawned agent has no transcript yet.
    #[tokio::test]
    async fn start_up_forgets_threads_that_can_never_resume() {
        let (d, _slack, agent, _clock) = flow_deps("unresumable");
        let ((mut b, _fx), _deliv) = Bridge::for_test_with_deliveries(d);
        let live = running_thread(&mut b, &agent).await;
        agent.histories.lock().unwrap().push(live.clone());

        // One with history but no window, one with neither, one still waiting for an agent
        b.threads.entries.insert("1.1".into(), crate::bridge::state::ThreadEntry {
            channel_id: Some("C1".into()),
            agent_id: Some("resumable".into()),
            ..Default::default()
        });
        agent.histories.lock().unwrap().push("resumable".into());
        b.threads.entries.insert("2.2".into(), crate::bridge::state::ThreadEntry {
            channel_id: Some("C1".into()),
            agent_id: Some("long-gone".into()),
            ..Default::default()
        });
        b.threads.entries.insert("3.3".into(), crate::bridge::state::ThreadEntry {
            channel_id: Some("C1".into()),
            ..Default::default()
        });

        b.forget_unresumable_threads(&LogCtx::default());

        assert!(b.threads.get("1.1").is_some(), "history on disk = still resumable");
        assert!(b.threads.get("3.3").is_some(), "no agent yet = not stale");
        assert!(b.threads.get(ROOT).is_some(), "a live window outranks the disk");
        assert!(b.threads.get("2.2").is_none(), "nothing to resume, nothing to remember");
    }

    /// The machine under an asked thread rebooted mid-request: the window is gone, the ledger and
    /// `history` (whether the conversation can be resumed) are what the next Bridge finds on disk.
    /// `bridge` is the one that was running, `None` for a fresh asked thread.
    async fn rebooted(
        name: &str,
        before: Option<(Bridge, Arc<FakeChat>, Arc<FakeAgent>, Arc<FakeClock>)>,
        history: bool,
    ) -> (
        Bridge,
        Arc<FakeChat>,
        Arc<FakeAgent>,
        Arc<FakeClock>,
        mpsc::UnboundedReceiver<crate::bridge::gateway::link::LinkFrame>,
        String,
    ) {
        let (mut b, slack, agent, clock) = match before {
            Some(prev) => prev,
            None => {
                let (d, slack, agent, clock) = flow_deps(name);
                let (mut b, _fx) = Bridge::for_test(d);
                b.ask_gateway = Some(mpsc::unbounded_channel().0);
                b.on_inbound(&agent_msg(ROOT, ROOT, "check it", crate::chat::DeliveryKind::Ask)).await;
                (b, slack, agent, clock)
            }
        };
        let sid = b.threads.get(ROOT).and_then(|e| e.agent_id.clone()).expect("an agent");
        let _ = b.ledger.flush(&mut b.threads);
        let path = b.deps.dir.path().to_path_buf();
        drop(b);
        // The reboot: every window goes
        agent.spawned.lock().unwrap().clear();
        for n in 0..8 {
            let _ = crate::agent::Agent::terminate(&*agent, &crate::agent::Window::of(&format!("@{n}")));
        }
        if history {
            agent.histories.lock().unwrap().push(sid.clone());
        }
        let deps = Deps {
            slack: slack.clone(),
            agent: agent.clone(),
            clock: clock.clone(),
            dir: crate::state_dir::StateDir::at(path),
        };
        let (mut b, _fx) = Bridge::for_test(deps);
        let (tx, rx) = mpsc::unbounded_channel();
        b.ask_gateway = Some(tx);
        (b, slack, agent, clock, rx, sid)
    }

    /// **A conversation copied to another account goes on as the copy.** Claude Code gives the copy
    /// an id of its own and says it in every hook, while the agent keeps answering to the thread's id.
    /// Waking with the original asked about the account again and copied it once more, leaving out
    /// what was said in the first copy (real machine, 2026-12-08).
    #[tokio::test]
    async fn a_conversation_copied_to_another_account_is_continued_as_the_copy() {
        let (mut b, _slack, agent, _clock, _up, sid) = rebooted("copied-resume", None, true).await;
        b.on_hook(crate::agent::HookEvent {
            kind: "progress".into(),
            session_id: sid.clone(),
            payload: serde_json::json!({"session_id": "copy-1"}),
            respond: None,
        })
        .await;
        assert_eq!(b.threads.get(ROOT).and_then(|e| e.claude_session.clone()).as_deref(), Some("copy-1"));
        let saved = std::fs::read_to_string(b.deps.dir.path().join("threads.json")).unwrap();
        assert!(saved.contains("\"claudeSessionId\": \"copy-1\""), "{saved}");

        b.restore_pending(&LogCtx::default());
        settle().await;
        let spawned = agent.spawned.lock().unwrap().clone();
        assert_eq!(spawned.len(), 1);
        assert_eq!(spawned[0].resume_from.as_ref().map(|s| s.as_str()), Some("copy-1"), "the copy is continued");
        assert_eq!(spawned[0].session_id.as_str(), sid, "the agent still answers to the thread's id");
        drop(spawned);

        // A window being closed reports the conversation it leaves: not kept
        b.on_hook(crate::agent::HookEvent {
            kind: "session_end".into(),
            session_id: sid.clone(),
            payload: serde_json::json!({"session_id": "old-copy"}),
            respond: None,
        })
        .await;
        assert_eq!(b.threads.get(ROOT).and_then(|e| e.claude_session.clone()).as_deref(), Some("copy-1"));

        // A hook saying the same id again: nothing kept
        b.on_hook(crate::agent::HookEvent {
            kind: "progress".into(),
            session_id: sid.clone(),
            payload: serde_json::json!({"session_id": sid.clone()}),
            respond: None,
        })
        .await;
        assert_eq!(b.threads.get(ROOT).and_then(|e| e.claude_session.clone()), None);
    }

    /// **A request cut off by a machine reboot is picked up again.** The window is gone (a plain restart
    /// keeps it), so the previous version dropped the request silently and the asker waited forever.
    #[tokio::test]
    async fn a_request_cut_off_by_a_reboot_is_resumed_from_the_conversation() {
        let (mut b, slack, agent, _clock, mut up, sid) = rebooted("reboot-resume", None, true).await;

        b.restore_pending(&LogCtx::default());
        settle().await;

        let spawned = agent.spawned.lock().unwrap().clone();
        assert_eq!(spawned.len(), 1, "one agent woken");
        assert_eq!(spawned[0].resume_from.as_ref().map(|s| s.as_str().to_string()), Some(sid.clone()));
        let prompt = spawned[0].prompt.clone().unwrap_or_default();
        assert!(prompt.contains("machine restarted"), "{prompt}");
        assert!(prompt.contains("check it"), "the request itself goes again: {prompt}");
        let key = ThreadKey::new("C_ADMIN", ROOT);
        assert!(!b.ledger.pending(&key).is_empty(), "still owed — the answer settles it");
        assert!(replies_up(&mut up).is_empty(), "the asker is not told it failed");
        assert!(
            slack.calls().iter().any(|c| c.contains("Picking up where it left off")),
            "{:?}",
            slack.calls()
        );
    }

    /// No conversation to wake: the asker and the thread hear the work was cut off instead of waiting.
    #[tokio::test]
    async fn a_cut_off_request_that_cannot_resume_says_send_it_again() {
        let (mut b, slack, agent, _clock, mut up, _sid) = rebooted("reboot-nohistory", None, false).await;

        b.restore_pending(&LogCtx::default());
        settle().await;

        assert!(agent.spawned.lock().unwrap().is_empty(), "nothing to resume");
        let told = replies_up(&mut up);
        assert!(
            told.iter().any(|(o, t)| o == "failed" && t.contains("send the request again")),
            "{told:?}"
        );
        assert!(b.ledger.pending(&ThreadKey::new("C_ADMIN", ROOT)).is_empty());
        assert!(
            slack.calls().iter().any(|c| c.contains("Send it again")),
            "{:?}",
            slack.calls()
        );
    }

    /// An asked thread whose agent acknowledged (⏳) and went on working: nothing is left in the ledger,
    /// only the answer it owes. Running Bridge, before the reboot.
    async fn acknowledged_asked_thread(name: &str) -> (Bridge, Arc<FakeChat>, Arc<FakeAgent>, Arc<FakeClock>) {
        let (d, slack, agent, clock) = flow_deps(name);
        let (mut b, _fx) = Bridge::for_test(d);
        b.ask_gateway = Some(mpsc::unbounded_channel().0);
        b.on_inbound(&agent_msg(ROOT, ROOT, "check it", crate::chat::DeliveryKind::Ask)).await;
        let sid = b.threads.get(ROOT).and_then(|e| e.agent_id.clone()).expect("an agent");
        b.on_disposition(dispo("react", &[ROOT], None, &sid)).await;
        assert!(b.ledger.pending(&ThreadKey::new("C_ADMIN", ROOT)).is_empty());
        assert!(b.threads.get(ROOT).is_some_and(|e| !e.ask_owed.is_empty()), "the answer is owed");
        (b, slack, agent, clock)
    }

    /// **The usual shape of a cut-off asked thread**: acknowledged, working, owing the answer. It is
    /// woken once with a prompt naming what it owes; a second loss tells the asker instead.
    #[tokio::test]
    async fn an_acknowledged_request_cut_off_by_a_reboot_is_resumed_once() {
        let before = acknowledged_asked_thread("reboot-owed").await;
        let (mut b, slack, agent, clock, mut up, sid) = rebooted("reboot-owed", Some(before), true).await;
        b.restore_pending(&LogCtx::default());
        settle().await;

        let spawned = agent.spawned.lock().unwrap().clone();
        assert_eq!(spawned.len(), 1, "one agent woken");
        assert_eq!(spawned[0].resume_from.as_ref().map(|s| s.as_str().to_string()), Some(sid));
        let prompt = spawned[0].prompt.clone().unwrap_or_default();
        assert!(prompt.contains("You still owe") && prompt.contains(ROOT), "{prompt}");
        assert!(replies_up(&mut up).is_empty());

        let (mut b, _slack, agent, _clock, mut up, _sid) =
            rebooted("reboot-owed", Some((b, slack, agent, clock)), true).await;
        b.restore_pending(&LogCtx::default());
        settle().await;
        assert!(agent.spawned.lock().unwrap().is_empty(), "woken a second time");
        assert!(replies_up(&mut up).iter().any(|(o, t)| o == "failed" && t.contains("send the request again")));
        assert!(b.threads.get(ROOT).is_some_and(|e| e.ask_owed.is_empty()), "no longer owed once told");
    }

    /// Acknowledged, then answered by a reply that names the request: nothing is owed any more.
    #[tokio::test]
    async fn a_reply_naming_an_acknowledged_request_pays_it() {
        let (mut b, _slack, _agent, _clock) = acknowledged_asked_thread("owed-paid").await;
        let sid = b.threads.get(ROOT).and_then(|e| e.agent_id.clone()).unwrap();
        b.on_disposition(dispo("reply", &[ROOT], Some("done"), &sid)).await;
        assert!(b.threads.get(ROOT).is_some_and(|e| e.ask_owed.is_empty()), "still owed after the answer");
    }

    /// Woken from the ledger, then acknowledged (the request moves to what is owed), then lost again:
    /// still only once.
    #[tokio::test]
    async fn a_resumed_request_acknowledged_afterwards_is_not_woken_again() {
        let (mut b, slack, agent, clock, _up, sid) = rebooted("reboot-ack-after", None, true).await;
        b.restore_pending(&LogCtx::default());
        assert_eq!(agent.spawned.lock().unwrap().len(), 1);
        b.on_disposition(dispo("react", &[ROOT], None, &sid)).await;
        assert!(b.ledger.pending(&ThreadKey::new("C_ADMIN", ROOT)).is_empty());

        let (mut b, _slack, agent, _clock, mut up, _sid) =
            rebooted("reboot-ack-after", Some((b, slack, agent, clock)), true).await;
        b.restore_pending(&LogCtx::default());
        settle().await;
        assert!(agent.spawned.lock().unwrap().is_empty(), "woken a second time");
        assert!(replies_up(&mut up).iter().any(|(o, _)| o == "failed"));
    }

    /// Acknowledged, and the conversation is gone: the start-up sweep keeps the row long enough for the
    /// asker to be told, and the thread forgets the dead conversation.
    #[tokio::test]
    async fn an_acknowledged_request_with_no_history_tells_the_asker() {
        let before = acknowledged_asked_thread("reboot-owed-gone").await;
        let (mut b, slack, agent, _clock, mut up, _sid) = rebooted("reboot-owed-gone", Some(before), false).await;
        b.forget_unresumable_threads(&LogCtx::default());
        b.restore_pending(&LogCtx::default());
        settle().await;

        assert!(agent.spawned.lock().unwrap().is_empty());
        assert!(replies_up(&mut up).iter().any(|(o, t)| o == "failed" && t.contains("send the request again")));
        assert!(slack.calls().iter().any(|c| c.contains("Send it again")), "{:?}", slack.calls());
        assert!(b.threads.get(ROOT).is_some_and(|e| e.agent_id.is_none()), "the dead conversation is forgotten");
    }

    /// `n` threads, each with a live agent last written 5 minutes ago (warm: only the concurrency cap
    /// can take one). Returns their keys, ROOT-independent.
    fn seated(b: &mut Bridge, agent: &FakeAgent, n: usize) -> Vec<ThreadKey> {
        *agent.last_activity.lock().unwrap() = Some(b.deps.clock.now_ms() - 5 * 60_000);
        (0..n)
            .map(|i| {
                let sid = format!("18e90000-0000-4000-8000-{i:012}");
                let ts = format!("1782000000.{:06}", 100 + i);
                b.threads.entries.insert(ts.clone(), crate::bridge::state::ThreadEntry {
                    channel_id: Some("C1".into()),
                    agent_id: Some(sid.clone()),
                    ..Default::default()
                });
                crate::agent::Agent::spawn(agent, &crate::agent::SpawnReq {
                    session_id: sid.clone().into(),
                    cwd: "/tmp".into(),
                    prompt: None,
                    resume_from: None,
                    fork: false,
                    window: crate::agent::SessionId::from(sid).window_name(),
                    state: crate::agent::WorkerState::Absent,
                    hooks_file: String::new(),
                    mcp_config: String::new(),
                    moved_from: None,
                    config_dir: None,
                })
                .unwrap();
                ThreadKey::new("C1", &ts)
            })
            .collect()
    }

    fn agent_alive(agent: &FakeAgent, n: usize) -> bool {
        let name = crate::agent::SessionId::from(format!("18e90000-0000-4000-8000-{n:012}")).window_name();
        crate::agent::Agent::pid_of(agent, None, &name).is_some()
    }

    /// **Over the cap, only an agent known to be done gives way.** One in a turn, one that acknowledged
    /// and still owes its asker the answer, and one not seen since this Bridge started all stay; the
    /// one whose turn ended goes.
    #[tokio::test]
    async fn over_the_cap_only_a_finished_agent_is_taken_down() {
        let (d, _slack, agent, _clock) = flow_deps("evict-busy");
        let (mut b, _fx) = Bridge::for_test(d);
        let keys = seated(&mut b, &agent, 11);
        let now = b.deps.clock.now_ms();
        {
            let mut a = b.activity.lock().unwrap();
            for k in &keys[..8] {
                a.turn_start(k, now); // at work
            }
            a.turn_end(&keys[8], now); // finished, but owes its asker
            a.turn_end(&keys[9], now); // finished
            // keys[10]: nothing seen since start
        }
        b.threads.entries.get_mut(&keys[8].split().1.unwrap()).unwrap().ask_owed = vec!["9.9".into()];

        // Asked, not done: tearing one down in a test would signal a real pid
        let (snaps, _) = b.idle_snapshots(&b.live_windows());
        let free: Vec<ThreadKey> = snaps.iter().filter(|s| s.eligible).map(|s| s.key.clone()).collect();
        assert_eq!(free, vec![keys[9].clone()], "only the finished agent may give way");
        assert_eq!(
            crate::bridge::worker::select_cleanup_keys(snaps, &crate::bridge::worker::CLEANUP),
            vec![keys[9].clone()]
        );
    }

    /// **An agent waiting for the answer to its own ask is not taken down**, and one whose ask was
    /// answered but is still open goes only after every other free agent.
    #[tokio::test]
    async fn over_the_cap_an_agent_waiting_on_its_ask_stays() {
        let (d, _slack, agent, _clock) = flow_deps("evict-asking");
        let (mut b, _fx) = Bridge::for_test(d);
        let keys = seated(&mut b, &agent, 11);
        let now = b.deps.clock.now_ms();
        {
            let mut a = b.activity.lock().unwrap();
            for k in &keys[..8] {
                a.turn_start(k, now); // at work
            }
            for k in &keys[8..] {
                a.turn_end(k, now); // finished
            }
        }
        let ask = |k: &ThreadKey, outstanding: bool| {
            let (channel, ts) = k.split();
            crate::bridge::state::AskedFrom {
                channel: channel.to_string(),
                thread_ts: ts.unwrap().to_string(),
                state: crate::bridge::state::AskState::Approved,
                outstanding,
                missed: 0,
                origin_closed: false,
                line: None,
                title: None,
                stop_owed: None,
                reopenable: false,
                issue: None,
                exit_closed: None,
                last_kind: None,
            }
        };
        // keys[8] asked another channel and waits; keys[9]'s ask was answered, still open.
        // The asked threads' rows carry the record (as on the gateway)
        b.threads.set_asked("7.1", "C_ASKED", Some(ask(&keys[8], true)));
        b.threads.set_asked("7.2", "C_ASKED", Some(ask(&keys[9], false)));

        let (snaps, _) = b.idle_snapshots(&b.live_windows());
        let free: Vec<ThreadKey> = snaps.iter().filter(|s| s.eligible).map(|s| s.key.clone()).collect();
        assert!(!free.contains(&keys[8]), "waiting for its answer: kept");
        assert!(free.contains(&keys[9]) && free.contains(&keys[10]));
        // One over the cap: the one with no ask goes, the open ask is spared
        assert_eq!(
            crate::bridge::worker::select_cleanup_keys(snaps, &crate::bridge::worker::CLEANUP)[0],
            keys[10]
        );
        // Ended: no longer protected
        let mut done = ask(&keys[8], true);
        done.state = crate::bridge::state::AskState::Ended;
        b.threads.set_asked("7.1", "C_ASKED", Some(done));
        let (snaps, _) = b.idle_snapshots(&b.live_windows());
        assert!(snaps.iter().any(|s| s.key == keys[8] && s.eligible));
    }

    /// **An agent running without the current output style is restarted when free**, one per round,
    /// so its next message wakes it with the style. One at work, one that spoke a minute ago, one
    /// already on the style and one whose record can't be read stay.
    #[tokio::test]
    async fn a_free_agent_without_the_style_is_taken_down_to_take_it() {
        let (d, _slack, agent, _clock) = flow_deps("restyle");
        let (mut b, _fx) = Bridge::for_test(d);
        let keys = seated(&mut b, &agent, 2);
        let now = b.deps.clock.now_ms();
        b.activity.lock().unwrap().turn_start(&keys[0], now); // at work
        b.activity.lock().unwrap().turn_end(&keys[1], now); // free, quiet for 5 minutes
        let style = Some("Answer first.".to_string());

        // The record can't be read: left alone
        b.restyle_idle_worker(&b.live_windows(), style.clone()).await;
        assert!(agent_alive(&agent, 0) && agent_alive(&agent, 1));
        // Already on the style: left alone
        *agent.style_in_use.lock().unwrap() = Some(Some("Answer first.".into()));
        b.restyle_idle_worker(&b.live_windows(), style.clone()).await;
        assert!(agent_alive(&agent, 1));
        // No style configured: nothing to do
        b.style_checked.clear();
        *agent.style_in_use.lock().unwrap() = Some(None);
        b.restyle_idle_worker(&b.live_windows(), None).await;
        assert!(agent_alive(&agent, 1));
        // Spoke a minute ago: not yet
        *agent.last_activity.lock().unwrap() = Some(now - 60_000);
        b.restyle_idle_worker(&b.live_windows(), style.clone()).await;
        assert!(agent_alive(&agent, 1));
        // Free, quiet, without the style: taken down; the one at work stays. The thread is kept for --resume
        *agent.last_activity.lock().unwrap() = Some(now - 6 * 60_000);
        b.restyle_idle_worker(&b.live_windows(), style.clone()).await;
        // The kill runs in its own task
        for _ in 0..50 {
            if !agent_alive(&agent, 1) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(agent_alive(&agent, 0), "an agent at work was taken down");
        assert!(!agent_alive(&agent, 1), "the free agent without the style was kept");
        assert!(b.threads.entries.get("1782000000.000101").and_then(|e| e.agent_id.as_ref()).is_some());
    }

    /// **Every agent at work: run over the cap** rather than take one down, and say so once.
    #[tokio::test]
    async fn over_the_cap_with_everyone_at_work_nobody_is_taken_down() {
        let (d, _slack, agent, _clock) = flow_deps("evict-none");
        let (mut b, _fx) = Bridge::for_test(d);
        let keys = seated(&mut b, &agent, 12);
        let now = b.deps.clock.now_ms();
        for k in &keys {
            b.activity.lock().unwrap().turn_start(k, now);
        }

        let live = b.live_windows();
        b.evict_idle_worker(&live).await;

        assert!((0..12).all(|n| agent_alive(&agent, n)));
        assert_eq!(b.over_cap_logged, 12, "the over-cap line was not said");
    }

    /// **A turn the agent woke for on its own is not a quiet end.** After it answered, a background
    /// task it left running finishes and starts a turn with nothing owed: ending that turn without a
    /// word must not tell the asker. A turn started by a message still must answer it.
    #[tokio::test]
    async fn a_turn_with_nothing_owed_counts_as_answered() {
        let (d, _slack, _agent, _clock) = flow_deps("woke-on-its-own");
        let (mut b, _fx) = Bridge::for_test(d);
        let k = ThreadKey::new("C_ASKED", "7.1");
        let ctx = LogCtx::default();

        b.on_turn_start(Some(&k), &ctx);
        assert!(b.activity.lock().unwrap().answered_in_turn(&k), "woke on its own, yet counted as owing an answer");
        b.note_activity(|a, now| a.turn_end(&k, now));

        b.ledger.track(&k, "m1");
        b.on_turn_start(Some(&k), &ctx);
        assert!(!b.activity.lock().unwrap().answered_in_turn(&k), "a message came in, yet counted as answered");
    }

    /// An agent not seen since start is unknown: kept while warm, taken once cold past the absolute
    /// limit — so one inherited and forgotten cannot stay forever.
    #[tokio::test]
    async fn an_agent_unseen_since_start_is_taken_only_when_long_cold() {
        let (d, _slack, agent, _clock) = flow_deps("evict-unknown");
        let (mut b, _fx) = Bridge::for_test(d);
        seated(&mut b, &agent, 1);
        let free = |b: &Bridge| b.idle_snapshots(&b.live_windows()).0[0].eligible;
        assert!(!free(&b), "warm and unknown may be taken down");
        *agent.last_activity.lock().unwrap() = Some(b.deps.clock.now_ms() - 61 * 60_000);
        assert!(free(&b), "cold for an hour and still kept");
    }

    /// **Once only.** A second reboot before the answer tells instead of waking the same request again.
    #[tokio::test]
    async fn a_cut_off_request_is_resumed_only_once() {
        let (mut b, slack, agent, clock, _up, _sid) = rebooted("reboot-twice", None, true).await;
        b.restore_pending(&LogCtx::default());
        assert_eq!(agent.spawned.lock().unwrap().len(), 1);

        let (mut b, _slack, agent, _clock, mut up, _sid) =
            rebooted("reboot-twice", Some((b, slack, agent, clock)), true).await;
        b.restore_pending(&LogCtx::default());
        settle().await;

        assert!(agent.spawned.lock().unwrap().is_empty(), "woken a second time");
        assert!(replies_up(&mut up).iter().any(|(o, _)| o == "failed"));
    }

    /// **Deleting the thread's root deletes the conversation, so the agent goes with it.** Slack takes
    /// the replies along, leaving nowhere to post and nobody waiting; the seat would otherwise be held
    /// until the idle rules reached it, up to an hour later. The thread entry goes too, which no other
    /// teardown does: every other one keeps it so the next message can resume.
    #[tokio::test]
    async fn deleting_the_thread_root_ends_its_agent() {
        let (d, _slack, agent, _clock) = flow_deps("root-deleted");
        let ((mut b, _fx), _deliv) = Bridge::for_test_with_deliveries(d);
        let sid = running_thread(&mut b, &agent).await;
        assert!(b.threads.get(ROOT).is_some(), "the thread is on the books");

        let mut gone = in_thread(ROOT, "");
        gone.ts = ROOT.into();
        gone.deleted_ts = Some(ROOT.into());
        b.on_inbound(&gone).await;

        let name = crate::agent::SessionId::from(sid.clone()).window_name();
        assert!(
            crate::agent::Agent::pid_of(&*agent, None, &name).is_none(),
            "the window was left open"
        );
        assert!(b.threads.get(ROOT).is_none(), "the thread stayed on the books");
    }

    /// **A transcript is one JSON object per line, so a slice never ends mid-line.** Joining is the
    /// only thing the receiver does, and a half line would leave it holding something unreadable.
    #[test]
    fn a_conversation_is_sliced_between_lines() {
        let text = "aaaa\nbbbb\ncccc\n";
        // Budget smaller than the whole: cut back to the last break inside it
        let parts = split_on_lines(text, 7);
        assert_eq!(parts, vec!["aaaa\n", "bbbb\n", "cccc\n"]);
        assert_eq!(parts.concat(), text, "joining gives back exactly what was sent");

        // Fits in one
        assert_eq!(split_on_lines(text, 999), vec![text]);

        // **A single line longer than the budget goes whole**, since cutting it would corrupt it
        let long = "xxxxxxxxxxxxxxxxxxxx\nyy\n";
        let parts = split_on_lines(long, 4);
        assert_eq!(parts, vec!["xxxxxxxxxxxxxxxxxxxx\n", "yy\n"]);
        assert_eq!(parts.concat(), long);

        // **A budget that ends inside a character** (3 bytes each here) is not a place to cut:
        // it used to panic, which took the process down while moving a Japanese conversation
        let ja = "書書\n書書\n";
        for max in 1..ja.len() {
            assert_eq!(split_on_lines(ja, max).concat(), ja, "budget {max}");
        }
    }

    /// The conversation lands under **the new folder's** name. `--resume` looks only where it is
    /// started, so under the old name it would find nothing and quietly begin a blank conversation.
    #[test]
    fn a_moved_conversation_is_filed_under_the_new_folder() {
        use crate::agent::claude::Transcript;
        let home = std::env::var("HOME").unwrap();
        assert_eq!(
            Transcript::project_dir("/mnt/dev/agentgw").unwrap(),
            std::path::Path::new(&home).join(".claude/projects/-mnt-dev-agentgw")
        );
        // Dots go the same way as slashes — measured against real directories
        assert_eq!(
            Transcript::project_dir("/Users/t/.config").unwrap(),
            std::path::Path::new(&home).join(".claude/projects/-Users-t--config")
        );
    }

    /// **Nothing is visible until the last slice lands, and the row comes after the conversation.**
    /// A move cut off half-way must not leave something that would be resumed as if it were whole:
    /// the thread only becomes this machine's once the file is complete.
    #[tokio::test]
    async fn a_conversation_appears_only_once_all_of_it_has_arrived() {
        let (d, _slack, _agent, _clock) = flow_deps("thread-arriving");
        let (mut b, _fx) = Bridge::for_test(d);
        let home = std::env::var("HOME").unwrap();
        let work = format!("{home}/.agentgw-arrive-test-{}", std::process::id());
        std::fs::create_dir_all(&work).unwrap();
        let dir = crate::agent::claude::Transcript::project_dir(&work).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let sid = "18d7aaaa-0000-4000-8000-000000000001";
        let part = |seq: u32, last: bool, data: &str| ArrivingThread {
            channel: "C1".into(),
            thread_ts: ROOT.into(),
            session_id: sid.into(),
            path: work.clone(),
            from_machine: "desk".into(),
            from_path: "/home/me/app".into(),
            entry: (seq == 0).then(|| serde_json::json!({"session_id": sid})),
            seq,
            last,
            data: data.into(),
        };

        b.take_thread_chunk(part(0, false, "{\"a\":1}\n")).await;
        assert!(b.threads.get(ROOT).is_none(), "claimed the thread before it was whole");
        assert!(!dir.join(format!("{sid}.jsonl")).exists(), "a partial conversation was left in place");

        b.take_thread_chunk(part(1, true, "{\"b\":2}\n")).await;
        let whole = dir.join(format!("{sid}.jsonl"));
        assert_eq!(
            std::fs::read_to_string(&whole).unwrap(),
            "{\"a\":1}\n{\"b\":2}\n",
            "the slices were not joined in order"
        );
        let entry = b.threads.get(ROOT).expect("the thread is ours now");
        assert_eq!(entry.agent_id.as_deref(), Some(sid));
        assert_eq!(entry.repo_path.as_deref(), Some(work.as_str()));
        // Where it came from, to tell the agent when it wakes
        let from = entry.moved_from.clone().expect("where it came from was dropped");
        assert_eq!((from.machine.as_str(), from.path.as_str()), ("desk", "/home/me/app"));
        // **This machine owns it now.** The row that arrived named the machine it left
        assert_eq!(entry.bridge.as_deref(), Some("test-machine"));

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&work);
    }

    /// **Where it came from is the row's folder, not the transcript's.** A conversation moved twice
    /// was written on the machine before last, so reading its transcript names that folder and the
    /// agent is told it came from the place it is standing in — which is what happened on a real
    /// move back from the gateway (2026-09-23): "was on dock in /Users/…" while standing in
    /// /Users/… on the Mac.
    #[tokio::test]
    async fn a_second_move_says_the_folder_it_actually_left() {
        let (d, _slack, agent, _clock) = flow_deps("moved-twice");
        let ((mut b, _fx), _deliv) = Bridge::for_test_with_deliveries(d);
        let sid = running_thread(&mut b, &agent).await;
        // It is being handled in the folder its row names...
        if let Some(e) = b.threads.entries.get_mut(ROOT) {
            e.repo_path = Some("/mnt/dev/agentgw".into());
        }
        // ...while the transcript still says where it was written, one machine ago
        *agent.cwd.lock().unwrap() = Some("/Users/t/dev/agentgw".into());
        agent
            .sessions
            .lock()
            .unwrap()
            .insert(sid.clone(), "{}\n".into());
        b.ask_gateway = Some(tokio::sync::mpsc::unbounded_channel().0);

        b.send_thread_after("C1", ROOT, "tyo-mpv5l", "/Users/t/dev/agentgw")
            .await;
        // Nothing to assert on the channel (it is dropped); the value is read back the same way
        let sent = b
            .threads
            .get(ROOT)
            .and_then(|e| e.repo_path.clone())
            .unwrap();
        assert_eq!(sent, "/mnt/dev/agentgw", "the row is what names the folder it left");
    }

    /// **A thread's own folder outranks its channel's** — the same rule as which machine handles it.
    /// A moved thread carries the folder it was moved into; starting it in the channel's folder is a
    /// path on the machine it just left, and the agent refuses to start at all.
    #[tokio::test]
    async fn a_thread_works_in_its_own_folder_not_its_channels() {
        let (d, _slack, _agent, _clock) = flow_deps("thread-cwd");
        let (mut b, _fx) = Bridge::for_test(d);
        let home = Host::home();

        // No row yet: the channel decides, as it always did
        assert_eq!(b.thread_cwd(ROOT, "C1").0, b.access.repo_path("C1", &home).0);

        // Once the thread has a folder of its own, that is where its agent works
        b.threads.upsert(
            ROOT,
            crate::bridge::state::ThreadEntry {
                repo_path: Some("/mnt/dev/agentgw".into()),
                ..Default::default()
            },
        );
        assert_eq!(
            b.thread_cwd(ROOT, "C1"),
            ("/mnt/dev/agentgw".to_string(), false),
            "the channel's folder was used for a thread that has its own"
        );

        // An empty folder on the row is not a folder
        if let Some(e) = b.threads.entries.get_mut(ROOT) {
            e.repo_path = Some(String::new());
        }
        assert_eq!(b.thread_cwd(ROOT, "C1").0, b.access.repo_path("C1", &home).0);
    }

    /// **A thread handed to another machine is let go of here.** Keeping the row would leave two
    /// machines answering one conversation, which is worse than losing the agent: the person sees
    /// two replies and neither side knows about the other.
    #[tokio::test]
    async fn a_thread_given_to_another_machine_is_let_go_of() {
        let (d, _slack, agent, _clock) = flow_deps("thread-left");
        let ((mut b, _fx), _deliv) = Bridge::for_test_with_deliveries(d);
        let sid = running_thread(&mut b, &agent).await;
        assert!(b.threads.get(ROOT).is_some(), "the thread is on the books");

        b.give_up_thread("C1", ROOT, "", "").await;

        let name = crate::agent::SessionId::from(sid).window_name();
        assert!(
            crate::agent::Agent::pid_of(&*agent, None, &name).is_none(),
            "the agent was left running, so both machines would answer"
        );
        assert!(b.threads.get(ROOT).is_none(), "the row stayed behind");
    }

    /// A channel deleted in Slack takes every thread it had here with it, and only those.
    #[tokio::test]
    async fn a_gone_channel_ends_its_threads_and_no_others() {
        let (d, _slack, agent, _clock) = flow_deps("channel-gone");
        let ((mut b, _fx), _deliv) = Bridge::for_test_with_deliveries(d);
        let sid = running_thread(&mut b, &agent).await;
        b.threads.entries.insert(
            "1782000000.000900".into(),
            crate::bridge::state::ThreadEntry {
                channel_id: Some("C_OTHER".into()),
                ..Default::default()
            },
        );

        b.forget_channel("C1").await;

        let name = crate::agent::SessionId::from(sid).window_name();
        assert!(crate::agent::Agent::pid_of(&*agent, None, &name).is_none(), "the agent was left running");
        assert!(b.threads.get(ROOT).is_none(), "the row stayed behind");
        assert!(b.threads.get("1782000000.000900").is_some(), "another channel's thread went too");
    }

    /// A renamed machine's threads follow it in threads.json, and nothing else on them changes.
    #[tokio::test]
    async fn a_renamed_machine_takes_its_threads_along() {
        let (d, _slack, agent, _clock) = flow_deps("rename-threads");
        let ((mut b, _fx), _deliv) = Bridge::for_test_with_deliveries(d);
        let sid = running_thread(&mut b, &agent).await;
        b.threads.set_bridge(ROOT, "old");
        b.threads.set_bridge("2.2", "pve");

        b.note_thread_routes(crate::bridge::gateway::RouteNote::Renamed {
            from: "old".into(),
            to: "mac".into(),
        });

        let on_disk = crate::bridge::state::Threads::load(&b.deps.dir);
        assert_eq!(on_disk.bridges().get(ROOT).map(String::as_str), Some("mac"));
        assert_eq!(on_disk.bridges().get("2.2").map(String::as_str), Some("pve"));
        assert_eq!(on_disk.get(ROOT).and_then(|e| e.agent_id.clone()), Some(sid));
    }

    /// A machine told its new name writes it into `.env` and leaves every other line alone.
    #[test]
    fn a_machine_writes_its_new_name_down() {
        let dir = crate::state_dir::StateDir::at(
            std::env::temp_dir().join(format!("agentgw-new-name-{}", std::process::id())),
        );
        let _ = std::fs::remove_dir_all(dir.path());
        std::fs::create_dir_all(dir.path()).unwrap();
        std::fs::write(
            dir.join(".env"),
            "AGENTGW_RELAY_URL=wss://hub\nAGENTGW_BRIDGE_ID=tyo-mpv5l\nAGENTGW_RELAY_TOKEN=k\n",
        )
        .unwrap();

        take_new_name(&dir, "mac").unwrap();

        let env = std::fs::read_to_string(dir.join(".env")).unwrap();
        assert_eq!(env, "AGENTGW_RELAY_URL=wss://hub\nAGENTGW_BRIDGE_ID=mac\nAGENTGW_RELAY_TOKEN=k\n");
        assert!(take_new_name(&dir, "a/b").is_err(), "a name the gateway would never send");
    }

    /// **A thread handed to a named machine keeps its destination on disk.** On a gateway this row is
    /// also the forwarding table, and a restart reads it back; a dropped row sent the thread home to
    /// the gateway, where follow-ups and `exit` were dropped as unaddressed.
    #[tokio::test]
    async fn a_thread_given_to_another_machine_keeps_where_it_went() {
        let (d, _slack, agent, _clock) = flow_deps("thread-left-to");
        let ((mut b, _fx), _deliv) = Bridge::for_test_with_deliveries(d);
        let sid = running_thread(&mut b, &agent).await;

        b.give_up_thread("C1", ROOT, "mac", "/Users/me/repo").await;

        let name = crate::agent::SessionId::from(sid).window_name();
        assert!(
            crate::agent::Agent::pid_of(&*agent, None, &name).is_none(),
            "the agent was left running, so both machines would answer"
        );
        let row = b.threads.get(ROOT).expect("the destination went with the row");
        assert_eq!(row.agent_id, None, "the row still holds the agent that was let go");
        let after_restart = crate::bridge::state::Threads::load(&b.deps.dir).bridges();
        assert_eq!(after_restart.get(ROOT).map(String::as_str), Some("mac"));
    }

    /// **The worktree goes with the conversation that was using it.** Deleting the thread is a person
    /// saying the work is over, and nothing ever comes back for that checkout.
    #[tokio::test]
    async fn deleting_the_thread_root_takes_its_worktree() {
        let (d, _slack, agent, _clock) = flow_deps("root-deleted-worktree");
        let ((mut b, _fx), _deliv) = Bridge::for_test_with_deliveries(d);
        running_thread(&mut b, &agent).await;
        let wt = "/repo/.claude/worktrees/feat/thing";
        *agent.cwd.lock().unwrap() = Some(wt.into());
        agent.worktrees.lock().unwrap().push(wt.into());

        let mut gone = in_thread(ROOT, "");
        gone.ts = ROOT.into();
        gone.deleted_ts = Some(ROOT.into());
        b.on_inbound(&gone).await;

        assert_eq!(
            *agent.removed_worktrees.lock().unwrap(),
            vec![wt.to_string()],
            "the worktree outlived the thread"
        );
    }

    /// **Never the checkout the work was done in.** An agent usually works in the repository itself,
    /// and that is the one directory removal must never reach — the agent answers `None` for it.
    #[tokio::test]
    async fn deleting_the_thread_root_leaves_a_plain_checkout_alone() {
        let (d, _slack, agent, _clock) = flow_deps("root-deleted-checkout");
        let ((mut b, _fx), _deliv) = Bridge::for_test_with_deliveries(d);
        running_thread(&mut b, &agent).await;
        // The repository itself: never registered as a worktree, so `remove_worktree` says None
        *agent.cwd.lock().unwrap() = Some("/repo".into());

        let mut gone = in_thread(ROOT, "");
        gone.ts = ROOT.into();
        gone.deleted_ts = Some(ROOT.into());
        b.on_inbound(&gone).await;

        assert!(
            agent.removed_worktrees.lock().unwrap().is_empty(),
            "the checkout itself was removed"
        );
    }

    /// **Work left in the worktree keeps it, and someone is told.** git's refusal is the whole safety
    /// check. The thread that would have carried the news is the one that was deleted, so it goes to
    /// the home notice — otherwise the folder sits there with nobody aware of it.
    #[tokio::test]
    async fn a_worktree_with_work_in_it_is_kept_and_reported() {
        let (d, slack, agent, _clock) = flow_deps("root-deleted-dirty");
        let ((mut b, _fx), _deliv) = Bridge::for_test_with_deliveries(d);
        running_thread(&mut b, &agent).await;
        let wt = "/repo/.claude/worktrees/feat/unfinished";
        *agent.cwd.lock().unwrap() = Some(wt.into());
        agent.worktrees.lock().unwrap().push(wt.into());
        agent.dirty_worktrees.lock().unwrap().push(wt.into());

        let mut gone = in_thread(ROOT, "");
        gone.ts = ROOT.into();
        gone.deleted_ts = Some(ROOT.into());
        b.on_inbound(&gone).await;
        settle().await;

        assert!(
            agent.removed_worktrees.lock().unwrap().is_empty(),
            "removed a worktree git had refused"
        );
        assert!(
            slack.calls().iter().any(|c| c.contains(wt)),
            "kept it and told nobody: {:?}",
            slack.calls()
        );
    }

    /// **A body that turns up nowhere is told once, and never typed in again.** Delivery stopped
    /// judging submission by the screen (a busy TUI is only slow, not stuck), so the ledger is what
    /// stands between a body that never got in and silence. Retyping is the other half of the lesson:
    /// it is how one input box collected four copies of the same request.
    #[tokio::test]
    async fn a_body_that_never_reaches_the_agent_is_told_once() {
        use std::sync::atomic::Ordering::SeqCst;
        let (d, slack, agent, clock) = flow_deps("unreceived");
        let ((mut b, _fx), mut deliv) = Bridge::for_test_with_deliveries(d);
        running_thread(&mut b, &agent).await;

        b.on_inbound(&in_thread("1782000000.000200", "hello")).await;
        settle_deliveries(&mut b, &mut deliv).await;
        assert_eq!(b.awaiting_receipt.len(), 1, "typed in, not proven yet");
        let told = |s: &FakeChat| {
            s.calls()
                .iter()
                .filter(|c| c.contains("never reached the agent"))
                .count()
        };

        b.warn_unreceived(&LogCtx::default());
        settle().await;
        assert_eq!(told(&slack), 0, "steering is only recorded when the turn reaches it");

        clock.advance(200_000);
        b.warn_unreceived(&LogCtx::default());
        settle().await;
        assert_eq!(told(&slack), 1, "{:?}", slack.calls());
        assert_eq!(agent.deliver_attempts.load(SeqCst), 1, "typed in again");

        b.warn_unreceived(&LogCtx::default());
        settle().await;
        assert_eq!(told(&slack), 1, "said again: {:?}", slack.calls());
    }

    /// A body still sitting in the input box: a resend would only be added behind it, so the notice
    /// says to write `stop`, which empties the box — **and `stop` does**, though nothing is unanswered
    /// any more by then. The stop button it used to name sent Escape, which leaves the text in place
    /// (measured 2026-12-20).
    #[tokio::test]
    async fn a_body_left_in_the_input_box_is_told_as_such() {
        use std::sync::atomic::Ordering::SeqCst;
        let (d, slack, agent, clock) = flow_deps("left-in-box");
        let ((mut b, _fx), mut deliv) = Bridge::for_test_with_deliveries(d);
        running_thread(&mut b, &agent).await;
        b.on_inbound(&in_thread("1782000000.000200", "hello")).await;
        settle_deliveries(&mut b, &mut deliv).await;
        agent.input_left.store(true, SeqCst);
        clock.advance(200_000);
        b.warn_unreceived(&LogCtx::default());
        settle().await;
        let calls = slack.calls();
        assert!(calls.iter().any(|c| c.contains("still in Claude's input box") && c.contains("`stop`")), "{calls:?}");
        assert!(!calls.iter().any(|c| c.contains("Send it again if") || c.contains("press stop")), "{calls:?}");

        b.on_inbound(&in_thread("1782000000.000300", "stop")).await;
        settle().await;
        assert_eq!(agent.cleared.lock().unwrap().len(), 1, "the box was not emptied");
    }

    /// **A screen that covers the box is named by what it shows**, and `stop` presses Escape on it.
    #[tokio::test]
    async fn a_body_lost_under_an_unknown_screen_is_told_with_stop() {
        use std::sync::atomic::Ordering::SeqCst;
        let (d, slack, agent, clock) = flow_deps("covered");
        let ((mut b, _fx), mut deliv) = Bridge::for_test_with_deliveries(d);
        running_thread(&mut b, &agent).await;
        b.on_inbound(&in_thread("1782000000.000200", "hello")).await;
        settle_deliveries(&mut b, &mut deliv).await;
        agent.covered.store(true, SeqCst);
        clock.advance(200_000);
        b.warn_unreceived(&LogCtx::default());
        settle().await;
        let calls = slack.calls();
        assert!(calls.iter().any(|c| c.contains("takes no messages") && c.contains("`stop`")), "{calls:?}");
        let before = agent.interrupted.lock().unwrap().len();
        b.on_inbound(&in_thread("1782000000.000300", "stop")).await;
        settle().await;
        assert_eq!(agent.interrupted.lock().unwrap().len(), before + 1, "no Escape for the screen");
    }

    /// A dialog took the body: the thread is told to answer it, not to clear anything.
    #[tokio::test]
    async fn a_body_taken_by_a_dialog_says_to_answer_it() {
        let (d, slack, agent, clock) = flow_deps("unreceived-dialog");
        let ((mut b, _fx), mut deliv) = Bridge::for_test_with_deliveries(d);
        running_thread(&mut b, &agent).await;
        b.on_inbound(&in_thread("1782000000.000200", "hello")).await;
        settle_deliveries(&mut b, &mut deliv).await;
        *agent.dialog.lock().unwrap() = Some(crate::agent::screen::Pane::new(SIGN_IN_SCREEN).dialog().unwrap());
        clock.advance(200_000);
        b.warn_unreceived(&LogCtx::default());
        settle().await;
        let calls = slack.calls();
        assert!(calls.iter().any(|c| c.contains("a confirmation on Claude's screen took it")), "{calls:?}");
    }

    /// The sign-in wait of 2026-12-20 as the screen showed it (the log of the thread it held).
    const SIGN_IN_SCREEN: &str = "  \u{23bf}  $ cd ~/dev/3d-it && git log --oneline -8\n\
        \u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n  \
        Sign in to claude.ai Plaud\n  \
        \u{2722} Waiting for you to sign in with your browser\u{2026}\n  \
        \u{26a0} Not signed in yet. Finish in your browser.\n  \
        Use the URL below to sign in (c to copy)\n\
        https://claude.ai/api/organizations/o-1/mcp/start-auth/mcpsrv_01X\n";

    /// **A sign-in wait is offered as buttons, with its link whole, and goes into the Owner's
    /// To-do list where those are on** (2026-12-20: one held an agent ten hours, nobody told).
    #[tokio::test]
    async fn a_sign_in_wait_is_offered_with_its_link() {
        let (d, slack, agent, clock) = flow_deps("sign-in-wait");
        let (mut b, _fx) = Bridge::for_test(d);
        running_thread(&mut b, &agent).await;
        *agent.dialog.lock().unwrap() = Some(crate::agent::screen::Pane::new(SIGN_IN_SCREEN).dialog().unwrap());
        clock.advance(120_000);
        b.dialog_watch_at_ms = 0;
        b.dialog_tick().await;
        settle().await;
        let calls = slack.calls();
        let prompt = calls.iter().find(|c| c.contains("Sign in to claude.ai Plaud")).unwrap_or_else(|| panic!("{calls:?}"));
        assert!(prompt.contains("[Signed in (Enter)]"), "{prompt}");
        let snap = b.activity.lock().unwrap().snapshot(&ThreadKey::new("C1", ROOT), true, crate::clock::Clock::now_ms(&*clock));
        assert_eq!(snap["state"], "waiting_for_person", "{snap}");
    }

    /// **A thread the Owner started that sits an hour mid-turn gets one line to the Owner**, and no
    /// more until it moves. Before, nobody above it heard anything (2026-12-20: ten hours).
    #[tokio::test]
    async fn an_owner_thread_stuck_for_an_hour_tells_the_owner_once() {
        let (d, slack, agent, clock) = flow_deps("owner-wait");
        let (mut b, _fx) = Bridge::for_test(d);
        b.access.owner = "U_OWNER".into();
        running_thread(&mut b, &agent).await;
        let key = ThreadKey::new("C1", ROOT);
        let now = crate::clock::Clock::now_ms(&*clock);
        b.activity.lock().unwrap().tool_start(&key, "t1", "mcp__claude_ai_Plaud__authenticate", "", now);
        let told = |s: &FakeChat| s.calls().iter().filter(|c| c.contains("<@U_OWNER>") && c.contains("no activity")).count();

        clock.advance(59 * 60_000);
        b.owner_wait_at_ms = 0;
        b.stall_tick();
        settle().await;
        assert_eq!(told(&slack), 0, "too soon");

        clock.advance(2 * 60_000);
        b.owner_wait_at_ms = 0;
        b.stall_tick();
        settle().await;
        assert_eq!(told(&slack), 1, "{:?}", slack.calls());
        assert!(slack.calls().iter().any(|c| c.contains("signing in to Plaud") && c.contains("`stop`") && !c.contains("mcp__")), "{:?}", slack.calls());

        clock.advance(60 * 60_000);
        b.owner_wait_at_ms = 0;
        b.stall_tick();
        settle().await;
        assert_eq!(told(&slack), 1, "told twice for the same stop");

        // `stop` then reaches the agent, though its request was answered long ago
        b.ledger.disposed(&key, &b.ledger.pending(&key));
        let before = agent.interrupted.lock().unwrap().len();
        b.on_inbound(&in_thread("1782000000.000300", "stop")).await;
        settle().await;
        assert_eq!(agent.interrupted.lock().unwrap().len(), before + 1, "stop did nothing");
    }

    /// **A body still in the input box gets Enter pressed again, never typed again.** Every 20s, three
    /// times at most, and only while the box holds text (2026-11-30: a body sat unsent on a Windows
    /// machine until the 3-minute notice, with nothing pressing it).
    #[tokio::test]
    async fn a_body_left_in_the_input_box_gets_enter_again() {
        use std::sync::atomic::Ordering::SeqCst;
        let (d, _slack, agent, clock) = flow_deps("nudge-unsent");
        let ((mut b, _fx), mut deliv) = Bridge::for_test_with_deliveries(d);
        running_thread(&mut b, &agent).await;
        b.on_inbound(&in_thread("1782000000.000200", "hello")).await;
        settle_deliveries(&mut b, &mut deliv).await;
        agent.input_left.store(true, SeqCst);
        let presses = || agent.submits.lock().unwrap().len();

        clock.advance(10_000);
        b.warn_unreceived(&LogCtx::default());
        assert_eq!(presses(), 0, "too soon: the delivery's own retries cover the first seconds");
        for want in 1..=3 {
            clock.advance(20_000);
            b.warn_unreceived(&LogCtx::default());
            assert_eq!(presses(), want);
        }
        clock.advance(20_000);
        b.warn_unreceived(&LogCtx::default());
        assert_eq!(presses(), 3, "pressed past the cap");
        assert_eq!(agent.deliver_attempts.load(SeqCst), 1, "typed in again");
    }

    /// An empty box (the body went in, or its receipt is merely slow) is not pressed.
    #[tokio::test]
    async fn an_empty_input_box_is_not_pressed() {
        let (d, _slack, agent, clock) = flow_deps("nudge-empty");
        let ((mut b, _fx), mut deliv) = Bridge::for_test_with_deliveries(d);
        running_thread(&mut b, &agent).await;
        b.on_inbound(&in_thread("1782000000.000200", "hello")).await;
        settle_deliveries(&mut b, &mut deliv).await;
        for _ in 0..4 {
            clock.advance(20_000);
            b.warn_unreceived(&LogCtx::default());
        }
        assert!(agent.submits.lock().unwrap().is_empty());
    }

    /// An asked thread with deliveries running off the loop, its first request answered. Returns the
    /// frames going up to the gateway, the delivery reports, and the fakes.
    async fn asked_thread_with_deliveries(
        name: &str,
    ) -> (Bridge, mpsc::UnboundedReceiver<crate::bridge::gateway::link::LinkFrame>, mpsc::Receiver<DeliveryDone>, Arc<FakeAgent>, Arc<FakeClock>) {
        let (d, _slack, agent, clock) = flow_deps(name);
        let ((mut b, _fx), mut deliv) = Bridge::for_test_with_deliveries(d);
        let (tx, mut up) = mpsc::unbounded_channel();
        b.ask_gateway = Some(tx);
        b.on_inbound(&agent_msg(ROOT, ROOT, "check it", crate::chat::DeliveryKind::Ask)).await;
        let sid = b.threads.get(ROOT).and_then(|e| e.agent_id.clone()).expect("an agent");
        on_hook_user_prompt_for_test(&mut b, &sid).await;
        settle_deliveries(&mut b, &mut deliv).await;
        b.on_disposition(dispo("reply", &[ROOT], Some("first done"), &sid)).await;
        assert_eq!(replies_up(&mut up).iter().map(|(o, _)| o.as_str()).collect::<Vec<_>>(), vec!["reply"]);
        (b, up, deliv, agent, clock)
    }

    /// **A follow-up that keeps being refused reaches the asker once, and only once it stays.** A
    /// refusal that clears within a retry or two says nothing to the asking thread; one still there
    /// after two minutes does, as "not through yet" — the request stays owed, so the answer that comes
    /// once it goes in is passed on as usual, and nothing more is said when it does.
    #[tokio::test]
    async fn a_follow_up_refused_for_a_while_tells_the_asker_once() {
        use std::sync::atomic::Ordering::SeqCst;
        let (mut b, mut up, mut deliv, agent, clock) = asked_thread_with_deliveries("ask-refused").await;
        agent.fail_deliver.store(true, SeqCst);
        b.on_inbound(&agent_msg(ROOT, "1782000000.000950", "one more thing", crate::chat::DeliveryKind::Ask)).await;
        settle_deliveries(&mut b, &mut deliv).await;
        let mut said = Vec::new();
        for _ in 0..3 {
            clock.advance(30_000);
            b.retry_pending(&LogCtx::default());
            settle_deliveries(&mut b, &mut deliv).await;
            said.extend(replies_up(&mut up));
        }
        assert!(said.is_empty(), "a passing refusal reached the asker: {said:?}");
        for _ in 0..4 {
            clock.advance(30_000);
            b.retry_pending(&LogCtx::default());
            settle_deliveries(&mut b, &mut deliv).await;
            said.extend(replies_up(&mut up));
        }
        assert_eq!(said.len(), 1, "{said:?}");
        assert_eq!(said[0].0, "delayed");
        assert!(said[0].1.contains("stays queued"), "{said:?}");
        assert!(!b.ledger.from_agent_ids(&ThreadKey::new("C_ADMIN", ROOT)).is_empty(), "the request is still owed");

        // It goes in at last: no further word to the asker
        agent.fail_deliver.store(false, SeqCst);
        clock.advance(30_000);
        b.retry_pending(&LogCtx::default());
        settle_deliveries(&mut b, &mut deliv).await;
        assert!(agent.delivered.lock().unwrap().iter().any(|(_, t)| t.contains("one more thing")));
        assert!(replies_up(&mut up).is_empty());
    }

    /// A follow-up typed in that never turns up reaches the asker as **not delivered** (with when and
    /// why), not as "its turn failed" — and nothing is said to it before the grace is over.
    #[tokio::test]
    async fn a_follow_up_that_never_reaches_the_agent_tells_the_asker_it_was_not_delivered() {
        use std::sync::atomic::Ordering::SeqCst;
        let (mut b, mut up, mut deliv, agent, clock) = asked_thread_with_deliveries("ask-unreceived").await;
        b.on_inbound(&agent_msg(ROOT, "1782000000.000950", "one more thing", crate::chat::DeliveryKind::Ask)).await;
        settle_deliveries(&mut b, &mut deliv).await;
        b.warn_unreceived(&LogCtx::default());
        assert!(replies_up(&mut up).is_empty(), "told within the grace");

        agent.input_left.store(true, SeqCst);
        clock.advance(200_000);
        {
            // The time is written in the Owner's zone, the way the agent will quote it to the Owner
            let _zone = crate::clock::OWNER_ZONE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            crate::clock::set_owner_zone("Asia/Tokyo");
            b.warn_unreceived(&LogCtx::default());
        }
        let said = replies_up(&mut up);
        assert_eq!(said.iter().map(|(o, _)| o.as_str()).collect::<Vec<_>>(), vec!["undelivered"], "{said:?}");
        assert!(said[0].1.contains("still sitting there unsent") && said[0].1.contains(" JST"), "{said:?}");
        assert!(!said[0].1.contains("UTC"), "{said:?}");
    }

    #[tokio::test]
    async fn a_failed_delivery_to_a_pool_agent_is_kept_and_reported() {
        use crate::agent::{SessionId, SpawnReq};
        use crate::agent::Agent;
        let (d, slack, agent, _clock) = flow_deps("pool-fail");
        let ((mut b, _fx), mut deliv) = Bridge::for_test_with_deliveries(d);
        let sid = "pool-sid".to_string();
        let home = Host::home();
        let req = SpawnReq {
            session_id: SessionId::from(sid.clone()),
            cwd: home.clone(),
            prompt: None,
            resume_from: None,
            fork: false,
            window: SessionId::from(sid.clone()).window_name(),
            state: crate::agent::WorkerState::Absent,
            hooks_file: String::new(),
            mcp_config: String::new(),
            moved_from: None,
            config_dir: None,
        };
        let w = agent.spawn(&req).unwrap();
        b.workers.insert_pool(
            bridge::PoolKey::of_cwd(&home),
            worker::PoolWorker { session_id: sid.clone(), spawned_at_ms: 0, cwd: home, resumed: false },
        );
        let warm = b.workers.warm_mut(&sid);
        warm.mcp_ready = true;
        warm.window_id = Some(w.as_str().to_string());
        agent.fail_deliver.store(true, std::sync::atomic::Ordering::SeqCst);

        b.on_inbound(&channel_msg("1.0", "U_OWNER", "<@U_BOT> start")).await;

        assert_eq!(
            b.threads.get("1.0").and_then(|e| e.agent_id.clone()).as_deref(),
            Some("pool-sid"),
            "the thread went to the warm pool agent"
        );
        settle_deliveries(&mut b, &mut deliv).await;
        assert_eq!(b.pending.get("1.0").map(Vec::len), Some(1), "the message waits for the retry");
        settle().await;
        assert!(
            slack.calls().iter().any(|c| c.contains("Couldn't hand this to the agent")),
            "{:?}",
            slack.calls()
        );
    }

    #[test]
    fn startup_summary_lists_pools_and_omits_zero_pending() {
        let out = startup_notice(&["/home/orchestrator".into(), "/repo/one".into()], 0);
        assert!(out.contains("Started 2 warm agent(s)"));
        assert!(out.contains("/home/orchestrator"));
        assert!(!out.contains("unfinished"));
    }

    /// Warming is opt-in: a channel without a folder of its own says `warm on`, so home keeps an agent.
    fn warm_home(b: &mut Bridge) {
        b.access
            .routes
            .insert("C_HOME".into(), bridge::Route { warm: Some(true), ..Default::default() });
    }

    /// A warm-pool nomination whose conversation was never saved can't be resumed: `claude
    /// --resume` exits at once ("No conversation found"). Seen on a machine where that exit
    /// and the re-launch 5 s later repeated for weeks. Start a fresh session and nominate it.
    #[tokio::test]
    async fn a_pool_nomination_without_history_is_replaced_not_resumed() {
        let (d, _slack, agent, _clock) = flow_deps("pool-nohistory");
        let (mut b, _fx) = Bridge::for_test(d);
        let home = Host::home();
        warm_home(&mut b);
        b.pools.nominate(&home, "gone-sid");
        b.start_missing_pool_workers(&LogCtx::default());
        let spawned = agent.spawned.lock().unwrap();
        assert_eq!(spawned.len(), 1);
        assert!(spawned[0].resume_from.is_none(), "there is nothing to resume");
        let sid = spawned[0].session_id.as_str().to_string();
        assert_ne!(sid, "gone-sid");
        assert_eq!(b.pools.session_of(&home), Some(sid.as_str()), "the new session is nominated");
    }

    #[tokio::test]
    async fn a_pool_nomination_with_history_is_resumed() {
        let (d, _slack, agent, _clock) = flow_deps("pool-history");
        agent.histories.lock().unwrap().push("kept-sid".to_string());
        let (mut b, _fx) = Bridge::for_test(d);
        let home = Host::home();
        warm_home(&mut b);
        b.pools.nominate(&home, "kept-sid");
        b.start_missing_pool_workers(&LogCtx::default());
        let spawned = agent.spawned.lock().unwrap();
        assert_eq!(spawned.len(), 1);
        assert_eq!(spawned[0].resume_from.as_ref().map(|s| s.as_str()), Some("kept-sid"));
        assert_eq!(b.pools.session_of(&home), Some("kept-sid"));
    }

    /// Starts a window under `sid`'s name straight through the fake, the way a previous Bridge left it.
    fn window_for(agent: &FakeAgent, sid: &str) -> crate::agent::Window {
        use crate::agent::{Agent, SessionId, SpawnReq};
        agent
            .spawn(&SpawnReq {
                session_id: SessionId::from(sid.to_string()),
                cwd: Host::home(),
                prompt: None,
                resume_from: None,
                fork: false,
                window: SessionId::from(sid.to_string()).window_name(),
                state: crate::agent::WorkerState::Absent,
                hooks_file: String::new(),
                mcp_config: String::new(),
                moved_from: None,
                config_dir: None,
            })
            .unwrap()
    }

    fn windows_named(agent: &FakeAgent, sid: &str) -> usize {
        use crate::agent::{Agent, SessionId};
        let name = SessionId::from(sid.to_string()).window_name();
        agent.windows().iter().filter(|w| w.name == name).count()
    }

    /// Resuming reuses the session id, so the `session_end` of the process it replaced can arrive
    /// after the new one is in the pool and drop it, window and all still running. The next sweep
    /// must take that window back, not start the same session beside it: two windows under one name
    /// made every delivery fail with "can't find window" (2026-11-30, all four pools after a sign-out).
    #[tokio::test]
    async fn a_pool_agent_dropped_by_a_stale_session_end_is_taken_back_not_started_twice() {
        let (d, _slack, agent, _clock) = flow_deps("pool-stale-end");
        agent.histories.lock().unwrap().push("kept-sid".to_string());
        let (mut b, _fx) = Bridge::for_test(d);
        let home = Host::home();
        warm_home(&mut b);
        b.pools.nominate(&home, "kept-sid");
        b.start_missing_pool_workers(&LogCtx::default());
        assert_eq!(agent.spawned.lock().unwrap().len(), 1);
        b.workers.drop_pool_of_session("kept-sid"); // the stale session_end
        b.start_missing_pool_workers(&LogCtx::default());
        assert_eq!(agent.spawned.lock().unwrap().len(), 1, "no second start");
        assert_eq!(windows_named(&agent, "kept-sid"), 1);
        assert!(b.workers.has_pool(&bridge::PoolKey::of_cwd(&home)), "back in the pool");
        assert_eq!(b.workers.window_of("kept-sid").as_deref(), Some("@0"));
    }

    /// Two windows under one pool agent's name are not inherited: both close, and the session is
    /// started again once.
    #[tokio::test]
    async fn a_pool_agent_with_two_windows_is_not_inherited() {
        let (d, _slack, agent, _clock) = flow_deps("pool-dup-restore");
        agent.histories.lock().unwrap().push("kept-sid".to_string());
        let (mut b, _fx) = Bridge::for_test(d);
        let home = Host::home();
        warm_home(&mut b);
        b.pools.nominate(&home, "kept-sid");
        window_for(&agent, "kept-sid");
        window_for(&agent, "kept-sid");
        b.restore_pools(&LogCtx::default()).await;
        assert!(!b.workers.has_pool(&bridge::PoolKey::of_cwd(&home)), "not inherited");
        assert_eq!(windows_named(&agent, "kept-sid"), 0, "both closed");
        b.start_missing_pool_workers(&LogCtx::default());
        let spawned = agent.spawned.lock().unwrap();
        assert_eq!(spawned.len(), 3, "two left behind, one started again");
        assert_eq!(spawned[2].resume_from.as_ref().map(|s| s.as_str()), Some("kept-sid"));
        drop(spawned);
        assert_eq!(windows_named(&agent, "kept-sid"), 1);
    }

    /// A pool agent left at the sign-in screen is alive but can do nothing: not inherited.
    #[tokio::test]
    async fn a_pool_agent_at_the_sign_in_screen_is_not_inherited() {
        let (d, _slack, agent, _clock) = flow_deps("pool-login-restore");
        let (mut b, _fx) = Bridge::for_test(d);
        let home = Host::home();
        warm_home(&mut b);
        b.pools.nominate(&home, "kept-sid");
        window_for(&agent, "kept-sid");
        agent.login_screen.store(true, std::sync::atomic::Ordering::SeqCst);
        b.restore_pools(&LogCtx::default()).await;
        assert!(!b.workers.has_pool(&bridge::PoolKey::of_cwd(&home)));
        assert_eq!(windows_named(&agent, "kept-sid"), 0);
    }

    /// A warm agent that comes up at the sign-in screen leaves the pool, its window closes, and the
    /// slot waits for the next sign-in instead of being started into the same screen every sweep.
    #[tokio::test]
    async fn a_pool_agent_at_the_sign_in_screen_is_dropped_until_the_next_login() {
        use crate::agent::SpawnOutcome;
        let (d, _slack, agent, _clock) = flow_deps("pool-login-spawn");
        let (mut b, _fx) = Bridge::for_test(d);
        let home = Host::home();
        warm_home(&mut b);
        b.start_missing_pool_workers(&LogCtx::default());
        let sid = agent.spawned.lock().unwrap()[0].session_id.as_str().to_string();
        b.on_cmd_fx(CmdFx::SpawnScreen {
            outcome: SpawnOutcome::LoginRequired,
            what: format!("pool session={sid}"),
            key: None,
            session_id: sid.clone(),
        })
        .await;
        let key = bridge::PoolKey::of_cwd(&home);
        assert!(!b.workers.has_pool(&key));
        assert!(b.workers.gave_up_on(&key));
        assert_eq!(windows_named(&agent, &sid), 0);
        b.start_missing_pool_workers(&LogCtx::default());
        assert_eq!(agent.spawned.lock().unwrap().len(), 1, "not refilled before sign-in");
    }

    /// A delivery refused with "can't find window" while two windows share the agent's name is not
    /// retried every 30 seconds forever (2026-11-30: 50 minutes): the windows close and the
    /// conversation is started again with the message it was handed.
    #[tokio::test]
    async fn a_delivery_to_a_duplicated_window_starts_the_conversation_again() {
        use std::sync::atomic::Ordering::SeqCst;
        let (d, slack, agent, _clock) = flow_deps("deliver-lost-window");
        let ((mut b, _fx), mut deliv) = Bridge::for_test_with_deliveries(d);
        let sid = running_thread(&mut b, &agent).await;
        settle_deliveries(&mut b, &mut deliv).await;
        agent.histories.lock().unwrap().push(sid.clone());
        window_for(&agent, &sid); // a second window under the same name
        agent.lose_window.store(true, SeqCst);
        b.on_inbound(&in_thread("1782000000.000200", "are you there?")).await;
        settle_deliveries(&mut b, &mut deliv).await;
        let spawned = agent.spawned.lock().unwrap();
        let last = spawned.last().unwrap();
        assert_eq!(spawned.len(), 3, "the original, the duplicate, and the restart");
        assert_eq!(last.resume_from.as_ref().map(|s| s.as_str()), Some(sid.as_str()));
        assert!(last.prompt.as_deref().is_some_and(|p| p.contains("are you there?")), "{:?}", last.prompt);
        drop(spawned);
        assert_eq!(windows_named(&agent, &sid), 1, "only the new window");
        assert!(b.pending.get(ROOT).is_none(), "the message rides in the restart, not the queue");
        settle().await;
        assert!(slack.calls().iter().any(|c| c.contains("could not be reached")), "{:?}", slack.calls());
    }

    /// At the usage limit Claude Code retries the turn about once a minute, and every retry fails
    /// again. The thread hears about the limit once per reset time (seen 2026-11-29: 45 notices in
    /// one thread in 45 minutes). A person who writes while the limit holds still gets the notice
    /// as the answer to that message.
    #[tokio::test]
    async fn the_limit_notice_is_given_once_per_reset_not_per_retry() {
        let (d, slack, agent, clock) = flow_deps("limit-once");
        let (mut b, _fx) = Bridge::for_test(d);
        let sid = running_thread(&mut b, &agent).await;
        let now = crate::clock::Clock::now_ms(clock.as_ref());
        let reset = now + 45 * 60_000;
        let hit = |reset_ms: u64| crate::agent::LimitHit {
            detail: "You've hit your 5-hour limit · resets 9:40am (UTC) · out of usage credits".into(),
            reset_ms,
        };
        *agent.limit_hit.lock().unwrap() = Some(hit(reset));
        let notices = |slack: &crate::chat::fake::FakeChat| {
            // The turn's notice, or (for a message while the limit holds) the "kept" one
            slack.calls().iter().filter(|c| c.contains("reached your Claude Code usage limit") || c.contains("reached its Claude Code usage limit")).count()
        };
        async fn fail(b: &mut Bridge, sid: &str) {
            b.on_hook(HookEvent {
                kind: "error".into(),
                session_id: sid.to_string(),
                payload: serde_json::json!({ "hook_event_name": "StopFailure", "error_type": null }),
                respond: None,
            })
            .await
        }
        // The turn hits the limit, then Claude Code's retry fails every minute until just before the reset
        for _ in 0..40 {
            fail(&mut b, &sid).await;
            settle().await;
            clock.advance(60_000);
        }
        assert_eq!(notices(&slack), 1, "{:?}", slack.calls());
        assert_eq!(b.limited_until_ms, reset, "the gate is up all the same");

        // A record of the same window a minute apart is the same reset
        *agent.limit_hit.lock().unwrap() = Some(hit(reset - 60_000));
        fail(&mut b, &sid).await;
        settle().await;
        assert_eq!(notices(&slack), 1, "{:?}", slack.calls());

        // A person writes while the limit holds: that message is kept, and the thread is told
        let mut reply = channel_msg("1782000000.000500", "U_OWNER", "are you there?");
        reply.thread_ts = Some(ROOT.to_string());
        b.on_inbound(&reply).await;
        settle().await;
        assert_eq!(notices(&slack), 2, "{:?}", slack.calls());

        // The next window (a new reset time): told once more
        clock.advance(5 * 3_600_000);
        *agent.limit_hit.lock().unwrap() = Some(hit(crate::clock::Clock::now_ms(clock.as_ref()) + 3_600_000));
        fail(&mut b, &sid).await;
        settle().await;
        fail(&mut b, &sid).await;
        settle().await;
        assert_eq!(notices(&slack), 3, "{:?}", slack.calls());
    }

    /// Claude Code sometimes reports a failed turn with no `error_type`. When its own record
    /// says the sign-in expired, re-sending can't help: say so instead of "send it again".
    #[tokio::test]
    async fn a_signed_out_agent_is_reported_not_retried() {
        let (d, slack, agent, clock) = flow_deps("signed-out");
        let (mut b, _fx) = Bridge::for_test(d);
        let sid = running_thread(&mut b, &agent).await;
        *agent.failure_type.lock().unwrap() = Some(crate::agent::RecordedFailure {
            kind: "authentication_failed".into(),
            said: "Login expired · Please run /login".into(),
        });
        let delivered_before = agent.delivered.lock().unwrap().len();
        b.on_hook(HookEvent {
            kind: "error".into(),
            session_id: sid,
            payload: serde_json::json!({ "hook_event_name": "StopFailure", "error_type": null }),
            respond: None,
        })
        .await;
        settle().await;
        assert_eq!(agent.delivered.lock().unwrap().len(), delivered_before, "no re-send");
        assert!(
            slack.calls().iter().any(|c| c.contains("signed out")),
            "{:?}",
            slack.calls()
        );
        // Names the machine and sends the person to `login` in this very thread: the thread's
        // messages reach this machine, so `login` here signs this machine in
        assert!(
            slack.calls().iter().any(|c| c.contains("*test-machine*") && c.contains("Send `login` here")),
            "{:?}",
            slack.calls()
        );
        // Telling the person is the answer: the thread settles, and the silence watchdog
        // doesn't put "is thinking…" back on a turn that is already over
        assert!(b.ledger.pending(&ThreadKey::new("C1", ROOT)).is_empty());
        clock.advance(slack::SILENCE_MS + 1);
        b.stall_tick();
        settle().await;
        // The thread went busy when the message arrived, as any turn does. What matters is that
        // the watch does not put it **back** after the turn is over.
        let busy = format!("status C1 {ROOT} busy");
        assert_eq!(
            slack.calls().iter().filter(|c| **c == busy).count(),
            1,
            "{:?}",
            slack.calls()
        );
        // …and the thread is not left looking busy. Either nothing was ever shown (a status that
        // never went up needs no clear — the guard only sends changes), or the last word was the clear
        let last_status = slack.calls().into_iter().rev().find(|c| c.starts_with("status C1"));
        assert!(
            last_status.is_none() || last_status == Some(format!("status C1 {ROOT} idle")),
            "{:?}",
            slack.calls()
        );
    }

    /// A model provider's credentials expiring (Microsoft Foundry here) is not claude.ai's sign-in:
    /// `login` would not fix it and re-sending can't either. Say what the agent was told.
    #[tokio::test]
    async fn a_providers_refused_sign_in_is_reported_with_its_own_words() {
        let (d, slack, agent, _clock) = flow_deps("provider-auth");
        let (mut b, _fx) = Bridge::for_test(d);
        let sid = running_thread(&mut b, &agent).await;
        *agent.failure_type.lock().unwrap() = Some(crate::agent::RecordedFailure {
            kind: "authentication_failed".into(),
            said: "API Error: 401 Access token has expired".into(),
        });
        let delivered_before = agent.delivered.lock().unwrap().len();
        b.on_hook(HookEvent {
            kind: "error".into(),
            session_id: sid,
            payload: serde_json::json!({ "hook_event_name": "StopFailure", "error_type": null }),
            respond: None,
        })
        .await;
        settle().await;
        assert_eq!(agent.delivered.lock().unwrap().len(), delivered_before, "no re-send");
        let calls = slack.calls();
        assert!(
            calls.iter().any(|c| c.contains("model provider") && c.contains("Access token has expired")),
            "{calls:?}"
        );
        assert!(!calls.iter().any(|c| c.contains("Send `login`")), "{calls:?}");
    }

    /// The machine slept mid-response (Claude Code files it as `server_error`; its record says
    /// `computer_slept`). Every message was already answered, so the same agent is asked to carry
    /// on, and the thread says the machine slept — not that Claude broke.
    #[tokio::test]
    async fn a_machine_that_slept_mid_response_asks_the_agent_to_carry_on() {
        let (d, slack, agent, _clock) = flow_deps("slept-carry-on");
        let (mut b, _fx) = Bridge::for_test(d);
        let sid = running_thread(&mut b, &agent).await;
        b.on_disposition(bridge::Disposition {
            kind: "reply",
            channel_id: "C1".into(),
            thread_ts: Some(ROOT.to_string()),
            message_ids: vec![ROOT.to_string()],
            session_id: sid.clone(),
            title: None,
            body: Some(bridge::DispoBody { text: "on it".into(), ts: "1782000000.000900".into(), ..Default::default() }),
        })
        .await;
        assert!(b.ledger.undisposed(&ThreadKey::new("C1", ROOT)).is_empty(), "answered before the sleep");
        *agent.failure_type.lock().unwrap() = Some(crate::agent::RecordedFailure {
            kind: crate::agent::COMPUTER_SLEPT.into(),
            said: "API Error: Your computer went to sleep mid-response.".into(),
        });
        b.on_hook(HookEvent {
            kind: "error".into(),
            session_id: sid,
            payload: serde_json::json!({ "hook_event_name": "StopFailure", "error_type": null }),
            respond: None,
        })
        .await;
        settle().await;
        let delivered = agent.delivered.lock().unwrap().clone();
        assert!(
            delivered.iter().any(|(_, text)| text == crate::bridge::turn::CARRY_ON_AFTER_SLEEP),
            "the agent is asked to carry on: {delivered:?}"
        );
        let calls = slack.calls();
        let said = "⚠️ The machine test-machine went offline and the reply stopped. It has resumed.";
        assert!(calls.iter().any(|c| c.contains(said)), "{calls:?}");
        assert!(!calls.iter().any(|c| c.contains("temporary problem")), "not a Claude fault: {calls:?}");
    }

    /// A Bridge with Owner To-dos on for C1, calling a fake instead of Slack.
    fn with_owner_todos(b: &mut Bridge) -> Arc<crate::bridge::owner_todos::fake::FakeApi> {
        let web = Arc::new(crate::bridge::owner_todos::fake::FakeApi::default());
        b.owner_todos = Some(Arc::new(crate::bridge::owner_todos::OwnerTodos::new(
            vec!["C1".into()],
            web.clone(),
            b.deps.slack.clone(),
            b.deps.dir.clone(),
        )));
        web
    }

    fn todo_calls(web: &crate::bridge::owner_todos::fake::FakeApi) -> Vec<(crate::bridge::owner_todos::Call, String)> {
        web.calls.lock().unwrap().iter().map(|(c, i)| (*c, i.as_ref().map(|i| i.ts.clone()).unwrap_or_default())).collect()
    }

    fn reply_dispo(sid: &str, ts: &str, needs_human: bool, owner_todo: bool) -> bridge::Disposition {
        bridge::Disposition {
            kind: "reply",
            channel_id: "C1".into(),
            thread_ts: Some(ROOT.to_string()),
            message_ids: vec![],
            session_id: sid.to_string(),
            title: None,
            body: Some(bridge::DispoBody { text: "please do X".into(), ts: ts.into(), needs_human, owner_todo, ..Default::default() }),
        }
    }

    /// A post marked `owner_todo` goes into the Owner's To-dos, and is completed when the Owner
    /// writes in the thread after it. A post that is not marked — `needs_human` included — does not.
    #[tokio::test]
    async fn owner_todo_posts_go_into_the_owners_todos_and_the_owners_reply_completes_them() {
        use crate::bridge::owner_todos::Call;
        let (d, _slack, agent, _clock) = flow_deps("owner-todo-flow");
        let (mut b, _fx) = Bridge::for_test(d);
        let web = with_owner_todos(&mut b);
        let sid = running_thread(&mut b, &agent).await;
        b.on_disposition(reply_dispo(&sid, "1782000000.000300", true, false)).await;
        b.on_disposition(reply_dispo(&sid, "1782000000.000400", false, false)).await;
        settle().await;
        assert!(todo_calls(&web).is_empty(), "not marked: no To-do: {:?}", todo_calls(&web));
        b.on_disposition(reply_dispo(&sid, "1782000000.000500", false, true)).await;
        settle().await;
        assert_eq!(todo_calls(&web), vec![(Call::Add, "1782000000.000500".to_string())]);
        // Someone else writing does not complete it
        let mut other = in_thread("1782000000.000600", "ok");
        other.user = Some("U_SOMEONE".into());
        b.on_inbound(&other).await;
        settle().await;
        assert_eq!(todo_calls(&web).len(), 1);
        b.on_inbound(&in_thread("1782000000.000700", "done that")).await;
        settle().await;
        assert_eq!(todo_calls(&web)[1], (Call::Complete, "1782000000.000500".to_string()));
        assert!(b.owner_todos.as_ref().unwrap().open_items().is_empty());
    }

    /// A post that starts a new thread (no thread_ts) is recorded under that thread — its own ts —
    /// not under the session's thread: the Owner writing there checks it off, writing in the session's
    /// thread does not.
    #[tokio::test]
    async fn an_owner_todo_that_starts_a_thread_is_recorded_under_that_thread() {
        use crate::bridge::owner_todos::{Call, Item};
        let (d, _slack, agent, _clock) = flow_deps("owner-todo-new-thread");
        let (mut b, _fx) = Bridge::for_test(d);
        let web = with_owner_todos(&mut b);
        let sid = running_thread(&mut b, &agent).await;
        let mut top = reply_dispo(&sid, "1782000000.000500", false, true);
        top.thread_ts = None;
        b.on_disposition(top).await;
        settle().await;
        let item = Item::new("C1", "1782000000.000500", "1782000000.000500");
        assert_eq!(b.owner_todos.as_ref().unwrap().open_items(), vec![item]);
        // The Owner writing in the session's thread does not check it off
        b.on_inbound(&in_thread("1782000000.000700", "done that")).await;
        settle().await;
        assert_eq!(todo_calls(&web), vec![(Call::Add, "1782000000.000500".to_string())]);
    }

    /// A thread that ends completes what is still open there.
    #[tokio::test]
    async fn owner_todos_are_completed_when_the_thread_ends() {
        use crate::bridge::owner_todos::Call;
        let (d, _slack, agent, _clock) = flow_deps("owner-todo-exit");
        let (mut b, _fx) = Bridge::for_test(d);
        let web = with_owner_todos(&mut b);
        let sid = running_thread(&mut b, &agent).await;
        b.on_disposition(reply_dispo(&sid, "1782000000.000500", false, true)).await;
        settle().await;
        let key = ThreadKey::new("C1", ROOT);
        // A plain exit (the agent restarts on the next message) leaves the To-do open
        b.agent_exit("C1", &key, ROOT, false, &LogCtx::default()).await;
        settle().await;
        assert_eq!(todo_calls(&web).last().cloned(), Some((Call::Add, "1782000000.000500".to_string())));
        b.agent_exit("C1", &key, ROOT, true, &LogCtx::default()).await;
        settle().await;
        assert_eq!(todo_calls(&web).last().cloned(), Some((Call::Complete, "1782000000.000500".to_string())));
    }

    /// The agent hears whether its post went into the To-dos, and why when it did not.
    #[tokio::test]
    async fn the_agent_hears_whether_the_owner_todo_went_in() {
        let (d, _slack, agent, _clock) = flow_deps("owner-todo-answer");
        let (mut b, _fx) = Bridge::for_test(d);
        let web = with_owner_todos(&mut b);
        let sid = running_thread(&mut b, &agent).await;
        assert_eq!(todo_said(&mut b, &sid, "C1", Some(ROOT), "1782000000.000500").await, "It is in the Owner's To-do list.");
        // Slack refuses it
        *web.answer.lock().unwrap() = Some(crate::bridge::owner_todos::TodoError::Failed("ratelimited".into()));
        let said = todo_said(&mut b, &sid, "C1", Some(ROOT), "1782000000.000600").await;
        assert!(said.contains("NOT in the Owner's To-do list") && said.contains("ratelimited"), "{said}");
        // A channel they are not on for, and a Bridge without them
        let said = todo_said(&mut b, &sid, "C_ELSEWHERE", Some(ROOT), "1782000000.000700").await;
        assert!(said.contains("not on for this channel"), "{said}");
        b.owner_todos = None;
        let said = todo_said(&mut b, &sid, "C1", Some(ROOT), "1782000000.000800").await;
        assert!(said.contains("not on for this channel"), "{said}");
    }

    /// Only the thread at the top adds To-dos: a post in a thread another channel's agent asked for does
    /// not go in, nor does one that thread's agent starts a thread with. The agent is told why. What it
    /// writes into the asking thread is a post there.
    #[tokio::test]
    async fn an_asked_thread_adds_no_owner_todo() {
        use crate::bridge::owner_todos::Call;
        let (d, _slack, agent, _clock) = flow_deps("owner-todo-asked");
        let (mut b, _fx) = Bridge::for_test(d);
        let web = with_owner_todos(&mut b);
        let sid = running_thread(&mut b, &agent).await;
        for state in ["approved", "ended"] {
            b.threads.entries.get_mut(ROOT).unwrap().asked_from =
                serde_json::from_value(serde_json::json!({ "channel": "C1", "thread_ts": "1781000000.000100", "state": state })).unwrap();
            for thread in [Some(ROOT), None] {
                let said = todo_said(&mut b, &sid, "C1", thread, "1782000000.000500").await;
                assert!(said.contains("only the thread that asked adds To-dos"), "{state} {thread:?}: {said}");
            }
        }
        assert!(todo_calls(&web).is_empty(), "{:?}", todo_calls(&web));
        b.threads.entries.get_mut(ROOT).unwrap().asked_from.as_mut().unwrap().state = bridge::AskState::Approved;
        let said = todo_said(&mut b, &sid, "C1", Some("1781000000.000100"), "1782000000.000600").await;
        assert_eq!(said, "It is in the Owner's To-do list.");
        assert_eq!(todo_calls(&web), vec![(Call::Add, "1782000000.000600".to_string())]);
    }

    /// Posts a reply marked `owner_todo` and returns what the agent is told.
    async fn todo_said(b: &mut Bridge, sid: &str, channel: &str, thread: Option<&str>, ts: &str) -> String {
        let (answer, rx) = bridge::ToolAnswer::new();
        let mut d = reply_dispo(sid, ts, false, true);
        d.channel_id = channel.into();
        d.thread_ts = thread.map(str::to_string);
        d.body.as_mut().unwrap().todo_answer = answer;
        b.on_disposition(d).await;
        turn::todo_outcome(rx, Duration::from_secs(2)).await
    }

    /// Off (the default): a marked post changes nothing.
    #[tokio::test]
    async fn owner_todo_does_nothing_when_off() {
        let (d, slack, agent, _clock) = flow_deps("owner-todo-off");
        let (mut b, _fx) = Bridge::for_test(d);
        let sid = running_thread(&mut b, &agent).await;
        let before = slack.calls().len();
        b.on_disposition(reply_dispo(&sid, "1782000000.000500", false, true)).await;
        settle().await;
        assert!(b.owner_todos.is_none());
        assert!(!slack.calls()[before..].iter().any(|c| c.contains("To-do")), "{:?}", slack.calls());
    }

    /// The machine slept, but the agent can't hear yet: the person is told to send it again.
    #[tokio::test]
    async fn a_machine_that_slept_on_a_starting_agent_asks_for_the_message_again() {
        let (d, slack, agent, _clock) = flow_deps("slept-starting");
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_inbound(&channel_msg(ROOT, "U_OWNER", "<@U_BOT> fix the tests")).await;
        let sid = agent.spawned.lock().unwrap()[0].session_id.as_str().to_string();
        *agent.failure_type.lock().unwrap() = Some(crate::agent::RecordedFailure {
            kind: crate::agent::COMPUTER_SLEPT.into(),
            said: "API Error: Your computer went to sleep mid-response.".into(),
        });
        b.on_hook(HookEvent {
            kind: "error".into(),
            session_id: sid,
            payload: serde_json::json!({ "hook_event_name": "StopFailure", "error_type": null }),
            respond: None,
        })
        .await;
        settle().await;
        let calls = slack.calls();
        let said = "⚠️ The machine test-machine went offline and the reply stopped. Send your last message again.";
        assert!(calls.iter().any(|c| c.contains(said)), "{calls:?}");
        // The message is still owed, so the recovery paths can deliver it once the agent is up
        assert!(!b.ledger.pending(&ThreadKey::new("C1", ROOT)).is_empty());
    }

    /// **In an asked thread the asking agent is told, not the thread.** Nobody reads the asked thread:
    /// the machine reports up what agentgw did, and posts nothing there.
    #[tokio::test]
    async fn a_reply_cut_off_in_an_asked_thread_is_reported_to_the_gateway_not_posted() {
        let (d, slack, agent, _clock) = flow_deps("slept-asked");
        let (mut b, _fx) = Bridge::for_test(d);
        let (tx, mut up) = mpsc::unbounded_channel();
        b.ask_gateway = Some(tx);
        b.on_inbound(&agent_msg(ROOT, ROOT, "check it", crate::chat::DeliveryKind::Ask)).await;
        let sid = b.threads.get(ROOT).and_then(|e| e.agent_id.clone()).expect("an agent");
        b.on_hook(HookEvent {
            kind: "user_prompt".into(),
            session_id: sid.clone(),
            payload: serde_json::json!({ "hook_event_name": "UserPromptSubmit", "prompt": "check it" }),
            respond: None,
        })
        .await;
        b.on_disposition(dispo("reply", &[ROOT], Some("on it"), &sid)).await;
        while up.try_recv().is_ok() {}
        let before = slack.calls().len();
        *agent.failure_type.lock().unwrap() = Some(crate::agent::RecordedFailure {
            kind: crate::agent::COMPUTER_SLEPT.into(),
            said: "API Error: Your computer went to sleep mid-response.".into(),
        });
        b.on_hook(HookEvent {
            kind: "error".into(),
            session_id: sid,
            payload: serde_json::json!({ "hook_event_name": "StopFailure", "error_type": null }),
            respond: None,
        })
        .await;
        settle().await;
        let frames: Vec<_> = std::iter::from_fn(|| up.try_recv().ok()).collect();
        assert!(
            frames.iter().any(|f| matches!(f, crate::bridge::gateway::link::LinkFrame::AgentReply { outcome, thread_ts, .. }
                if outcome == crate::bridge::turn::CUT_OFF_RESUMED && thread_ts == ROOT)),
            "{frames:?}"
        );
        let posted = &slack.calls()[before..];
        assert!(!posted.iter().any(|c| c.contains("went offline")), "nothing posted in the asked thread: {posted:?}");
        let delivered = agent.delivered.lock().unwrap().clone();
        assert!(delivered.iter().any(|(_, t)| t == crate::bridge::turn::CARRY_ON_AFTER_SLEEP), "{delivered:?}");
    }

    /// The Japanese wording, as the Lead approved it.
    #[test]
    fn the_slept_notices_in_japanese() {
        crate::i18n::with(crate::i18n::Lang::Ja, || {
            assert_eq!(
                crate::bridge::turn::slept_notice("3dm-mbpti", true),
                "マシン 3dm-mbpti がオフラインになり、返事が止まっていました。再開しました。"
            );
            assert_eq!(
                crate::bridge::turn::slept_notice("3dm-mbpti", false),
                "マシン 3dm-mbpti がオフラインになり、返事が止まっていました。最後の依頼をもう一度送ってください。"
            );
        });
    }

    /// A failure that re-sending can fix, on an agent that isn't ready yet: the message stays
    /// unanswered so the recovery paths can still deliver it.
    #[tokio::test]
    async fn a_retryable_failure_on_a_starting_agent_keeps_the_message() {
        let (d, _slack, agent, _clock) = flow_deps("retry-starting");
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_inbound(&channel_msg(ROOT, "U_OWNER", "<@U_BOT> fix the tests")).await;
        let sid = agent.spawned.lock().unwrap()[0].session_id.as_str().to_string();
        b.on_hook(HookEvent {
            kind: "error".into(),
            session_id: sid,
            payload: serde_json::json!({ "hook_event_name": "StopFailure", "error_type": "server_error" }),
            respond: None,
        })
        .await;
        settle().await;
        assert!(!b.ledger.pending(&ThreadKey::new("C1", ROOT)).is_empty());
    }

    /// Once the re-sends are spent the person is told, and the thread settles like any other
    /// reported failure.
    #[tokio::test]
    async fn a_failure_past_the_retry_budget_settles_the_thread() {
        let (d, _slack, agent, _clock) = flow_deps("retry-spent");
        let (mut b, _fx) = Bridge::for_test(d);
        let sid = running_thread(&mut b, &agent).await;
        for _ in 0..=crate::bridge::turn::TURN_FAILURE_RETRY_CAP {
            b.on_hook(HookEvent {
                kind: "error".into(),
                session_id: sid.clone(),
                payload: serde_json::json!({ "hook_event_name": "StopFailure", "error_type": "server_error" }),
                respond: None,
            })
            .await;
        }
        settle().await;
        assert!(b.ledger.pending(&ThreadKey::new("C1", ROOT)).is_empty());
    }

    /// An agent that exits before it reads its first message (a start-up screen it couldn't pass, a
    /// crash) must not leave the thread silent. The next message starts a fresh agent: the session
    /// never began, so there is nothing to resume.
    #[tokio::test]
    async fn an_agent_that_exits_before_its_first_message_is_reported() {
        use crate::agent::{Agent, SpawnOutcome, Window};
        let (d, slack, agent, _clock) = flow_deps("exit-before-prompt");
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_inbound(&channel_msg(ROOT, "U_OWNER", "<@U_BOT> fix the tests")).await;
        let sid = agent.spawned.lock().unwrap()[0].session_id.as_str().to_string();
        agent.terminate(&Window::of("@0")).unwrap(); // the window is gone
        let key = ThreadKey::new("C1", ROOT);
        b.on_cmd_fx(CmdFx::SpawnScreen {
            outcome: SpawnOutcome::Exited,
            what: format!("thread={key}"),
            key: Some(key.clone()),
            session_id: sid,
        })
        .await;
        settle().await;
        assert!(
            slack.calls().iter().any(|c| c.contains("stopped before it could read")),
            "{:?}",
            slack.calls()
        );
        assert!(b.ledger.pending(&key).is_empty());
        b.on_inbound(&in_thread("1782000000.000200", "again")).await;
        let spawned = agent.spawned.lock().unwrap();
        assert_eq!(spawned.len(), 2, "a new agent for the next message");
        assert!(spawned[1].resume_from.is_none(), "nothing to resume");
    }

    /// An agent that sits at a start-up screen nobody can answer is alive, so nothing else notices it:
    /// the thread is told, its window is closed, and the next message starts a fresh one.
    #[tokio::test]
    async fn an_agent_stuck_at_a_start_up_screen_is_reported() {
        let (d, slack, agent, _clock) = flow_deps("stuck-at-start");
        agent.stuck_at_start.store(true, std::sync::atomic::Ordering::SeqCst);
        let (mut b, mut fx) = Bridge::for_test(d);
        b.on_inbound(&channel_msg(ROOT, "U_OWNER", "<@U_BOT> fix the tests")).await;
        // The watch itself reports it
        let told = tokio::time::timeout(std::time::Duration::from_secs(5), fx.recv()).await.unwrap().unwrap();
        assert!(matches!(told, CmdFx::SpawnScreen { outcome: crate::agent::SpawnOutcome::Stuck, .. }));
        b.on_cmd_fx(told).await;
        settle().await;
        assert!(slack.calls().iter().any(|c| c.contains("It stopped at its first screen")), "{:?}", slack.calls());
        assert!(crate::agent::Agent::windows(&*agent).is_empty(), "its window is closed");
        assert!(b.ledger.pending(&ThreadKey::new("C1", ROOT)).is_empty());
        b.on_inbound(&in_thread("1782000000.000200", "again")).await;
        assert_eq!(agent.spawned.lock().unwrap().len(), 2, "a new agent for the next message");
    }

    /// A window that is still there when the watch loses sight of it (a tmux hiccup) is not an exit.
    #[tokio::test]
    async fn a_live_agent_is_not_reported_as_exited() {
        use crate::agent::SpawnOutcome;
        let (d, slack, agent, _clock) = flow_deps("exit-but-alive");
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_inbound(&channel_msg(ROOT, "U_OWNER", "<@U_BOT> fix the tests")).await;
        let sid = agent.spawned.lock().unwrap()[0].session_id.as_str().to_string();
        let key = ThreadKey::new("C1", ROOT);
        b.on_cmd_fx(CmdFx::SpawnScreen {
            outcome: SpawnOutcome::Exited,
            what: format!("thread={key}"),
            key: Some(key.clone()),
            session_id: sid,
        })
        .await;
        settle().await;
        assert!(!slack.calls().iter().any(|c| c.contains("stopped before")), "{:?}", slack.calls());
        assert!(!b.ledger.pending(&key).is_empty());
    }

    /// When the agent can't even be started, the person is told the same way.
    #[tokio::test]
    async fn a_failed_spawn_is_reported() {
        let (d, slack, agent, _clock) = flow_deps("spawn-fails");
        agent.fail_spawn.store(true, std::sync::atomic::Ordering::SeqCst);
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_inbound(&channel_msg(ROOT, "U_OWNER", "<@U_BOT> fix the tests")).await;
        settle().await;
        assert!(
            slack.calls().iter().any(|c| c.contains("stopped before it could read")),
            "{:?}",
            slack.calls()
        );
        assert!(b.ledger.pending(&ThreadKey::new("C1", ROOT)).is_empty());
    }

    /// `route` and `pwd <machine>` are the gateway's to answer, and a follow-up in a running thread
    /// never reaches it (no mention). The machine that owns the thread passes them up.
    #[tokio::test]
    async fn the_machine_passes_gateway_commands_up() {
        use crate::bridge::gateway::link::LinkFrame;
        let (d, slack, _agent, _clock) = flow_deps("ask-gateway");
        let (mut b, _fx) = Bridge::for_test(d);
        let (up, mut up_rx) = mpsc::unbounded_channel();
        b.ask_gateway = Some(up);

        b.on_inbound(&channel_msg("1782000001.000100", "U_OWNER", "<@U_BOT> route")).await;
        b.on_inbound(&channel_msg("1782000001.000200", "U_OWNER", "<@U_BOT> route hub:~/x")).await;
        b.on_inbound(&channel_msg("1782000001.000300", "U_OWNER", "<@U_BOT> set-home")).await;
        b.on_inbound(&channel_msg("1782000001.000400", "U_OWNER", "<@U_BOT> machines")).await;
        settle().await;

        assert_eq!(
            up_rx.try_recv(),
            Ok(LinkFrame::Routes { channel: "C1".into(), thread_ts: "1782000001.000100".into() })
        );
        assert_eq!(
            up_rx.try_recv(),
            Ok(LinkFrame::PwdOn {
                channel: "C1".into(),
                thread_ts: "1782000001.000200".into(),
                machine: "hub".into(),
                path: Some("~/x".into()),
                // Typed straight into the channel, so the channel is what moves
                thread_only: false,
            })
        );
        assert_eq!(
            up_rx.try_recv(),
            Ok(LinkFrame::SetHome { channel: "C1".into(), thread_ts: "1782000001.000300".into() }),
            "one notice channel for the whole fleet, so the gateway decides"
        );
        assert_eq!(
            up_rx.try_recv(),
            Ok(LinkFrame::Machines { channel: "C1".into(), thread_ts: "1782000001.000400".into() }),
            "only the gateway knows the machines"
        );
        // The gateway answers in the thread; the machine says nothing of its own
        assert!(slack.calls().is_empty(), "{:?}", slack.calls());
    }

    /// On connecting, a machine says where it works for each of its channels — the gateway may have
    /// started with no copy at all, and `route` would then show machines with no folders.
    #[test]
    fn a_machine_reports_its_folders_when_it_connects() {
        use crate::bridge::gateway::link::LinkFrame;
        let dir = crate::state_dir::StateDir::at(
            std::env::temp_dir().join(format!("sc-report-{}", std::process::id())),
        );
        let _ = std::fs::remove_dir_all(dir.path());
        std::fs::create_dir_all(dir.path()).unwrap();
        std::fs::write(
            dir.join("access.json"),
            r#"{"owner":"U1","routes":{"C_WORK":{"repo_path":"/srv/app"},"C_NONE":{"warm":true}}}"#,
        )
        .unwrap();
        let (up, mut up_rx) = mpsc::unbounded_channel();

        report_folders(&dir, &up, "build-box", Some("ws://hub.lan:8787"));

        assert_eq!(
            up_rx.try_recv(),
            Ok(LinkFrame::MachineHome { path: Host::home() }),
            "where a channel with no folder of its own works"
        );
        // …and where it can be reached. With no tailnet at hand, the hostname is still something —
        // and **the URL it dialled**, which the gateway has no way of seeing for itself
        let (host, url) = match up_rx.try_recv() {
            Ok(LinkFrame::MachineHost { host, url, .. }) => (host, url),
            other => panic!("{other:?}"),
        };
        assert!(!host.is_empty(), "a machine always knows its own name");
        assert_eq!(url, "ws://hub.lan:8787");
        // …and what it runs, so `machines` can show it and `update` can tell when it came back
        assert_eq!(
            up_rx.try_recv(),
            Ok(version_frame())
        );
        assert_eq!(
            up_rx.try_recv(),
            Ok(LinkFrame::ProjectSet {
                channel: "C_WORK".into(),
                thread_ts: String::new(),
                result: Ok("/srv/app".into()),
                thread_only: false,
                missing: None,
                created: false,
            })
        );
        assert_eq!(up_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty), "nothing to say for a channel with no folder");
        let _ = std::fs::remove_dir_all(dir.path());
    }

    /// A folder set on the machine itself is reported up, so the gateway's `route` doesn't go stale.
    #[tokio::test]
    async fn a_folder_set_here_is_reported_to_the_gateway() {
        use crate::bridge::gateway::link::LinkFrame;
        let (d, _slack, _agent, _clock) = flow_deps("pwd-report");
        let (mut b, _fx) = Bridge::for_test(d);
        let (up, mut up_rx) = mpsc::unbounded_channel();
        b.ask_gateway = Some(up);
        b.on_inbound(&channel_msg("1782000001.000100", "U_OWNER", "<@U_BOT> route /work/app")).await;
        settle().await;
        assert_eq!(
            up_rx.try_recv(),
            Ok(LinkFrame::ProjectSet {
                channel: "C1".into(),
                thread_ts: String::new(),
                result: Ok("/work/app".into()),
                thread_only: false,
                missing: None,
                created: false,
            })
        );
    }

    /// When Slack has no link for the newest message a thread remembers (an older record may hold a
    /// notice's made-up ts: three rows of the Owner's `status` lost their links, 2026-12-06), the row
    /// links the thread's first message instead, which opens the same thread.
    #[tokio::test]
    async fn status_links_the_thread_when_its_newest_message_has_no_link() {
        let (d, slack, agent, _clock) = flow_deps("status-no-link");
        let (mut b, _fx) = Bridge::for_test(d);
        running_thread(&mut b, &agent).await;
        let made_up = "1782000000.000900";
        slack.no_link.lock().unwrap().push(made_up.to_string());
        b.threads.entries.get_mut(ROOT).unwrap().last_ts = Some(made_up.to_string());
        b.on_inbound(&channel_msg("1782000001.000100", "U_OWNER", "<@U_BOT> status")).await;
        settle().await;
        let out = slack.calls().join("\n");
        assert!(out.contains(&format!("permalink C1 {made_up}")), "the newest message is tried first: {out}");
        assert!(out.contains(&format!("<https://slack/C1/{ROOT}|")), "the row links the thread's first message: {out}");
    }

    /// Status lists only channels with something running (Owner, 2026-12-06), so the gateway no longer
    /// asks Slack for every channel the bot is in: those idle channels would only be dropped again.
    #[tokio::test]
    async fn the_gateway_status_does_not_ask_for_the_bots_channels() {
        let (d, slack, _agent, _clock) = flow_deps("status-bot-channels");
        // What Slack says the bot is a member of
        let (mut b, _fx) = Bridge::for_test(d);
        b.machines_now = Some(Arc::new(Vec::new));
        b.access.home_channel = Some("C_ADMIN".into());
        b.access.routes.insert(
            "C_THEIRS".into(),
            bridge::Route { bridge: Some("build-box".into()), ..Default::default() },
        );
        b.on_inbound(&channel_msg("1782000001.000100", "U_OWNER", "<@U_BOT> status")).await;
        settle().await;
        let out = slack.calls().join("\n");
        assert!(out.contains("*Sessions on this machine* — none yet"), "{out}");
        assert!(!out.contains("bot_channels"), "no list of the bot's channels is asked for: {out}");
        assert!(!out.contains("<#C_LAN"), "an idle channel is left out: {out}");
        assert!(!out.contains("C_THEIRS"), "a channel handed to another machine is not ours: {out}");
    }

    /// A thread keeps its session id after its agent is gone. `effort` (and `model` / `mode` / `context` /
    /// `compact`, which share the guard) typed into the window anyway and answered with tmux's own error.
    #[tokio::test]
    async fn a_tui_command_says_so_when_the_agent_is_gone() {
        use crate::agent::{Agent, Window};
        let (d, slack, agent, _clock) = flow_deps("effort-gone");
        let (mut b, _fx) = Bridge::for_test(d);
        running_thread(&mut b, &agent).await;
        agent.terminate(&Window::of("@0")).unwrap(); // the agent's window is gone
        b.on_inbound(&in_thread("1782000000.000200", "<@U_BOT> effort")).await;
        settle().await;
        assert!(
            slack.calls().iter().any(|c| c.contains("no agent running")),
            "{:?}",
            slack.calls()
        );
    }

    /// `pwd` names the machine in front of the path — the same path is a different folder elsewhere.
    #[tokio::test]
    async fn pwd_says_which_machine_the_folder_is_on() {
        let (d, slack, _agent, _clock) = flow_deps("pwd-machine");
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_inbound(&channel_msg("1782000001.000100", "U_OWNER", "<@U_BOT> pwd")).await;
        settle().await;
        assert!(
            slack.calls().iter().any(|c| c.contains(&format!("`test-machine:{}`", Host::home()))),
            "{:?}",
            slack.calls()
        );
    }

    /// **After a move, `pwd` answers for where the thread is now** — this machine and this thread's
    /// folder. It named the channel's machine instead, so a thread moved to the gateway still
    /// reported the machine it had left (measured 2026-09-24: `tyo-mpv5l:/mnt/dev/agentgw`, a folder
    /// that only exists on the other one).
    #[tokio::test]
    async fn pwd_answers_for_the_thread_after_it_has_moved() {
        let (d, slack, _agent, _clock) = flow_deps("pwd-after-move");
        let (mut b, _fx) = Bridge::for_test(d);
        // The channel still points at the machine this thread came from...
        b.access
            .routes
            .entry("C1".into())
            .or_default()
            .bridge = Some("somewhere-else".into());
        // ...while the thread itself was moved here, into its own folder
        b.threads.upsert(
            "1782000001.000100",
            crate::bridge::state::ThreadEntry {
                repo_path: Some("/mnt/dev/agentgw".into()),
                ..Default::default()
            },
        );

        b.on_inbound(&channel_msg("1782000001.000100", "U_OWNER", "<@U_BOT> pwd")).await;
        settle().await;

        assert!(
            slack.calls().iter().any(|c| c.contains("`test-machine:/mnt/dev/agentgw`")),
            "answered for the channel, not the thread: {:?}",
            slack.calls()
        );
        assert!(
            !slack.calls().iter().any(|c| c.contains("somewhere-else")),
            "named the machine the thread had left: {:?}",
            slack.calls()
        );
    }

    /// A message that starts with `pwd` but isn't the bare command goes to the agent as a sentence:
    /// a message that does not fit a command's form is not a command (Owner, 2026-12-06).
    #[tokio::test]
    async fn a_pwd_in_no_known_shape_goes_to_the_agent() {
        let (d, slack, agent, _clock) = flow_deps("pwd-usage");
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_inbound(&channel_msg("1782000001.000100", "U_OWNER", "<@U_BOT> pwd 何か変な値")).await;
        settle().await;
        assert_eq!(agent.spawned.lock().unwrap().len(), 1, "handed to an agent");
        assert!(!slack.calls().iter().any(|c| c.contains("`cd …`")), "no usage: {:?}", slack.calls());
    }

    /// `login した` / `account を見せて` are sentences for the agent, not account commands with a
    /// bad name (seen 2026-12-06: "login した" was answered with the account-name rule).
    #[tokio::test]
    async fn words_that_are_not_an_account_name_go_to_the_agent() {
        for text in ["<@U_BOT> login した", "<@U_BOT> account を見せて"] {
            let (d, slack, agent, _clock) = flow_deps("not-an-account-name");
            let (mut b, _fx) = Bridge::for_test(d);
            b.on_inbound(&channel_msg("1782000001.000100", "U_OWNER", text)).await;
            settle().await;
            assert_eq!(agent.spawned.lock().unwrap().len(), 1, "{text}: handed to an agent");
            assert!(!slack.calls().iter().any(|c| c.contains("Account names use")), "{text}: {:?}", slack.calls());
        }
    }

    /// A gateway that answers `schedule_list` with the given tasks for any label, and posts nothing.
    fn gateway_with_tasks(b: &mut Bridge, tasks: serde_json::Value) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let ask = crate::bridge::machine::GatewayAsk::new(tx.clone());
        b.accounts.ask = Some(ask.clone());
        b.ask_gateway = Some(tx);
        tokio::spawn(async move {
            while let Some(f) = rx.recv().await {
                if let crate::bridge::gateway::link::LinkFrame::Schedule { req_id, .. } = f {
                    ask.answer(&req_id, Ok(serde_json::json!({ "tasks": tasks.clone() })));
                }
            }
        });
    }

    /// `schedules を見せて` is a sentence for the agent: no scheduled task has that word as a label,
    /// so it is not answered with "no tasks have this label" (Lead, 2026-12-06).
    #[tokio::test]
    async fn schedules_with_a_word_no_task_carries_goes_to_the_agent() {
        let (d, slack, agent, _clock) = flow_deps("schedules-sentence");
        let (mut b, _fx) = Bridge::for_test(d);
        gateway_with_tasks(&mut b, serde_json::json!([]));
        b.on_inbound(&channel_msg("1782000001.000100", "U_OWNER", "<@U_BOT> schedules を見せて")).await;
        settle().await;
        assert_eq!(agent.spawned.lock().unwrap().len(), 1, "handed to an agent");
        assert!(!slack.calls().iter().any(|c| c.contains("定期タスク")), "{:?}", slack.calls());
    }

    /// A label some task carries is still the command: the gateway posts that label's list.
    #[tokio::test]
    async fn schedules_with_a_known_label_asks_the_gateway() {
        let (d, _slack, agent, _clock) = flow_deps("schedules-label");
        let (mut b, _fx) = Bridge::for_test(d);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let ask = crate::bridge::machine::GatewayAsk::new(tx.clone());
        b.accounts.ask = Some(ask.clone());
        b.ask_gateway = Some(tx);
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let s = seen.clone();
        tokio::spawn(async move {
            while let Some(f) = rx.recv().await {
                match f {
                    crate::bridge::gateway::link::LinkFrame::Schedule { req_id, .. } => {
                        ask.answer(&req_id, Ok(serde_json::json!({ "tasks": [{"task_id": "S1", "labels": ["followup"]}] })))
                    }
                    crate::bridge::gateway::link::LinkFrame::Schedules { label, .. } => s.lock().unwrap().push(label),
                    _ => {}
                }
            }
        });
        b.on_inbound(&channel_msg("1782000001.000100", "U_OWNER", "<@U_BOT> schedules followup")).await;
        settle().await;
        assert_eq!(agent.spawned.lock().unwrap().len(), 0, "not handed to an agent");
        assert_eq!(*seen.lock().unwrap(), vec!["followup".to_string()]);
    }

    /// `pwd ~/…` is stored as the absolute path on this machine (no shell ever expands `~` later).
    #[tokio::test]
    async fn pwd_expands_the_home_directory() {
        let (d, slack, _agent, _clock) = flow_deps("pwd-home");
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_inbound(&channel_msg("1782000001.000100", "U_OWNER", "<@U_BOT> route ~/dev/proj")).await;
        settle().await;
        let want = format!("{}/dev/proj", Host::home());
        assert_eq!(b.access.repo_path("C1", "/home").0, want, "{:?}", slack.calls());
    }

    /// A folder that isn't there is refused at `pwd`. Otherwise tmux quietly starts the agent in the
    /// home directory and it works somewhere nobody asked for.
    #[tokio::test]
    async fn pwd_refuses_a_folder_that_does_not_exist() {
        let (d, slack, agent, _clock) = flow_deps("pwd-missing");
        agent.missing_dirs.lock().unwrap().push("/nope/proj".into());
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_inbound(&channel_msg("1782000001.000100", "U_OWNER", "<@U_BOT> route /nope/proj")).await;
        settle().await;
        assert!(b.access.repo_path("C1", "/home").1, "nothing registered");
        assert!(
            slack.calls().iter().any(|c| c.contains("/nope/proj") && c.contains("*test-machine*")),
            "{:?}",
            slack.calls()
        );
    }

    /// No warm agent for a folder that isn't there (it would sit in the home directory instead).
    #[tokio::test]
    async fn no_warm_agent_for_a_missing_folder() {
        let (d, _slack, agent, _clock) = flow_deps("pool-missing");
        agent.missing_dirs.lock().unwrap().push(Host::home());
        let (mut b, _fx) = Bridge::for_test(d);
        b.start_missing_pool_workers(&LogCtx::default());
        assert!(agent.spawned.lock().unwrap().is_empty());
    }

    /// The press on a folder offer, as it arrives from Slack.
    fn folder_click(action: &str, by: &str, channel: &str, thread: &str, path: &str, for_thread: bool) -> slack::PermClick {
        slack::PermClick {
            req_id: "folder".into(),
            action: action.into(),
            by: by.into(),
            state: serde_json::Value::Null,
            value: bridge::FolderOffer {
                channel: channel.into(),
                thread_ts: thread.into(),
                path: path.into(),
                for_thread,
                machine: None,
            }
            .encode(),
            message_ts: "9.9".into(),
        }
    }

    #[tokio::test]
    async fn a_missing_folder_is_offered_with_buttons_and_changes_nothing_yet() {
        let (d, slack, agent, _clock) = flow_deps("offer");
        agent.missing_dirs.lock().unwrap().push("/nope/proj".into());
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_inbound(&channel_msg("1782000001.000100", "U_OWNER", "<@U_BOT> route /nope/proj")).await;
        settle().await;
        let calls = slack.calls();
        assert!(
            calls.iter().any(|c| c.starts_with("post_blocks") && c.contains("perm:mkdir-yes:folder") && c.contains("perm:mkdir-no:folder")),
            "{calls:?}"
        );
        assert!(!crate::agent::Agent::workdir_exists(&*agent, "/nope/proj"), "nothing is made before the answer");
        assert!(b.access.repo_path("C1", "/home").1, "nothing registered");
    }

    /// A DM can have a folder of its own, so `route` there works as in a channel: a missing folder is offered.
    #[tokio::test]
    async fn route_in_a_dm_offers_a_missing_folder_like_a_channel() {
        let (d, slack, agent, _clock) = flow_deps("offer-dm");
        agent.missing_dirs.lock().unwrap().push("/nope/proj".into());
        let (mut b, _fx) = Bridge::for_test(d);
        let mut msg = channel_msg("1782000001.000100", "U_OWNER", "route /nope/proj");
        msg.channel = "D1".into();
        msg.channel_kind = crate::chat::ChannelKind::Dm;
        b.on_inbound(&msg).await;
        settle().await;
        assert!(slack.calls().iter().any(|c| c.contains("mkdir-yes")), "{:?}", slack.calls());
    }

    /// `route <folder>` in a DM gives the DM that folder: its next thread's Claude starts there.
    #[tokio::test]
    async fn route_in_a_dm_sets_the_dms_folder() {
        let (d, _slack, _agent, _clock) = flow_deps("route-dm");
        let (mut b, _fx) = Bridge::for_test(d);
        let mut msg = channel_msg("1782000001.000100", "U_OWNER", "route /srv/app");
        msg.channel = "D1".into();
        msg.channel_kind = crate::chat::ChannelKind::Dm;
        b.on_inbound(&msg).await;
        settle().await;
        assert_eq!(b.access.repo_path("D1", "/home"), ("/srv/app".to_string(), false));
    }

    #[tokio::test]
    async fn yes_makes_the_folder_and_routes_the_channel_with_no_agent_to_move() {
        let (d, slack, agent, _clock) = flow_deps("offer-yes");
        agent.missing_dirs.lock().unwrap().push("/new/proj".into());
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_perm_click(folder_click(slack::FOLDER_YES, "U_OWNER", "C1", ROOT, "/new/proj", false)).await;
        settle().await;
        assert!(crate::agent::Agent::workdir_exists(&*agent, "/new/proj"), "the folder was made");
        assert_eq!(b.access.repo_path("C1", "/home").0, "/new/proj");
        assert!(agent.cd_to.lock().unwrap().is_empty(), "no agent, nothing to move");
        assert!(slack.calls().iter().any(|c| c.starts_with("update_md C1 9.9")), "{:?}", slack.calls());
    }

    #[tokio::test]
    async fn yes_on_route_also_moves_the_session_running_in_this_thread() {
        let (d, _slack, agent, _clock) = flow_deps("offer-yes-move");
        let ((mut b, _fx), _deliv) = Bridge::for_test_with_deliveries(d);
        running_thread(&mut b, &agent).await;
        b.ledger.disposed(&ThreadKey::new("C1", ROOT), &[ROOT.to_string()]);
        agent.missing_dirs.lock().unwrap().push("/new/proj".into());

        b.on_perm_click(folder_click(slack::FOLDER_YES, "U_OWNER", "C1", ROOT, "/new/proj", false)).await;
        settle().await;

        assert_eq!(b.access.repo_path("C1", "/home").0, "/new/proj");
        assert_eq!(*agent.cd_to.lock().unwrap(), vec!["/new/proj".to_string()]);
    }

    #[tokio::test]
    async fn yes_on_cd_moves_the_thread_and_leaves_the_channel_alone() {
        let (d, _slack, agent, _clock) = flow_deps("offer-yes-cd");
        let ((mut b, _fx), _deliv) = Bridge::for_test_with_deliveries(d);
        running_thread(&mut b, &agent).await;
        b.ledger.disposed(&ThreadKey::new("C1", ROOT), &[ROOT.to_string()]);
        agent.missing_dirs.lock().unwrap().push("/new/proj".into());

        b.on_perm_click(folder_click(slack::FOLDER_YES, "U_OWNER", "C1", ROOT, "/new/proj", true)).await;
        settle().await;

        assert_eq!(*agent.cd_to.lock().unwrap(), vec!["/new/proj".to_string()]);
        assert!(b.access.repo_path("C1", "/home").1, "the channel's folder is untouched");
    }

    #[tokio::test]
    async fn no_changes_nothing_and_says_so() {
        let (d, slack, agent, _clock) = flow_deps("offer-no");
        agent.missing_dirs.lock().unwrap().push("/new/proj".into());
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_perm_click(folder_click(slack::FOLDER_NO, "U_OWNER", "C1", ROOT, "/new/proj", false)).await;
        settle().await;
        assert!(!crate::agent::Agent::workdir_exists(&*agent, "/new/proj"));
        assert!(b.access.repo_path("C1", "/home").1);
        assert!(slack.calls().iter().any(|c| c.starts_with("update_md C1 9.9") && c.contains("not created")), "{:?}", slack.calls());
    }

    #[tokio::test]
    async fn only_the_owners_press_counts() {
        let (d, slack, agent, _clock) = flow_deps("offer-stranger");
        agent.missing_dirs.lock().unwrap().push("/new/proj".into());
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_perm_click(folder_click(slack::FOLDER_YES, "U_OTHER", "C1", ROOT, "/new/proj", false)).await;
        settle().await;
        assert!(!crate::agent::Agent::workdir_exists(&*agent, "/new/proj"));
        assert!(b.access.repo_path("C1", "/home").1);
        assert!(!slack.calls().iter().any(|c| c.starts_with("update_md")), "{:?}", slack.calls());
    }

    /// The machine named in `route <machine>:<path>` makes the folder once the Owner has agreed, and
    /// says whether the refusal was only a missing folder so the gateway knows to offer.
    #[tokio::test]
    async fn a_machine_offers_up_a_missing_folder_and_makes_it_when_told_to() {
        let base = std::env::temp_dir().join(format!("sc-setproject-create-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dir = crate::state_dir::StateDir::at(base.join("state"));
        let (up, mut up_rx) = mpsc::unbounded_channel();
        let sinks = RelaySinks { msg_tx: mpsc::channel(4).0, click_tx: mpsc::channel(4).0, dir: dir.clone(), reload: mpsc::channel(4).0, relink: mpsc::channel(4).0, up, machine: "desk".into(), gateway_url: String::new(), left: mpsc::channel(4).0, arriving: mpsc::channel(4).0, updated: mpsc::channel(4).0, asker: None, activity: Default::default(), agent: None };
        let target = base.join("a/b").to_string_lossy().to_string();
        let ask = |create| machine::FromRelay::SetProject {
            channel: "C1".into(),
            thread_ts: "1.1".into(),
            path: target.clone(),
            thread_only: true,
            create,
        };

        pump_relay(ask(false), &sinks).await;
        let crate::bridge::gateway::link::LinkFrame::ProjectSet { result, missing, created, .. } = up_rx.try_recv().unwrap() else {
            panic!("an answer goes up")
        };
        assert!(result.is_err());
        assert_eq!(missing.as_deref(), Some(target.as_str()));
        assert!(!created);
        assert!(!std::path::Path::new(&target).exists(), "not before the Owner says so");

        pump_relay(ask(true), &sinks).await;
        let crate::bridge::gateway::link::LinkFrame::ProjectSet { result, missing, created, .. } = up_rx.try_recv().unwrap() else {
            panic!("an answer goes up")
        };
        assert_eq!(result, Ok(target.clone()));
        assert_eq!(missing, None);
        assert!(created);
        assert!(std::path::Path::new(&target).is_dir());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// **`cd` within one machine asks the agent to move itself.** Claude Code's `/cd` keeps the
    /// conversation and files the session where `--resume` finds it; copying the record by hand
    /// would mean guessing the directory name it lives under, and tearing the agent down to do it.
    #[tokio::test]
    async fn cd_on_this_machine_moves_the_running_agent() {
        let (d, _slack, agent, _clock) = flow_deps("cd-here");
        let ((mut b, _fx), _deliv) = Bridge::for_test_with_deliveries(d);
        running_thread(&mut b, &agent).await;
        // The opening turn has been answered — `cd` waits for a busy agent, like every TUI command
        let key = ThreadKey::new("C1", ROOT);
        b.ledger.disposed(&key, &[ROOT.to_string()]);

        b.on_inbound(&in_thread("1782000009.000100", "<@U_BOT> cd /work/app")).await;
        settle().await;

        assert_eq!(
            *agent.cd_to.lock().unwrap(),
            vec!["/work/app".to_string()],
            "the agent was not asked to move"
        );
        assert_eq!(
            b.threads.get(ROOT).and_then(|e| e.repo_path.clone()).as_deref(),
            Some("/work/app"),
            "the row did not follow the agent"
        );
    }

    /// **A refused `/cd` changes nothing.** An untrusted folder, or one a `Cd` rule forbids, leaves
    /// the agent where it is — so the record has to stay too, or it would point at a folder the
    /// agent is not in and the next start would go somewhere nobody chose.
    #[tokio::test]
    async fn a_refused_cd_leaves_the_record_alone() {
        let (d, slack, agent, _clock) = flow_deps("cd-refused");
        let ((mut b, _fx), _deliv) = Bridge::for_test_with_deliveries(d);
        running_thread(&mut b, &agent).await;
        b.ledger.disposed(&ThreadKey::new("C1", ROOT), &[ROOT.to_string()]);
        let before = b.threads.get(ROOT).and_then(|e| e.repo_path.clone());
        agent
            .refuse_cd
            .store(true, std::sync::atomic::Ordering::SeqCst);

        b.on_inbound(&in_thread("1782000009.000200", "<@U_BOT> cd /work/app")).await;
        settle().await;

        assert_eq!(
            b.threads.get(ROOT).and_then(|e| e.repo_path.clone()),
            before,
            "the record moved although the agent did not"
        );
        assert!(
            slack.calls().iter().any(|c| c.contains("did not move") || c.contains("移らなかった")),
            "{:?}",
            slack.calls()
        );
    }

    /// **`cd` under the channel names `route` instead of doing anything.** There is no thread there
    /// to move, and the person who typed it wants this channel pointed somewhere — which is the
    /// other verb. Writing a row for a thread that does not exist yet would be the silent version.
    #[tokio::test]
    async fn cd_outside_a_thread_points_at_route() {
        let (d, slack, agent, _clock) = flow_deps("cd-no-thread");
        let ((mut b, _fx), _deliv) = Bridge::for_test_with_deliveries(d);
        running_thread(&mut b, &agent).await;
        let before = b.threads.get(ROOT).and_then(|e| e.repo_path.clone());

        b.on_inbound(&channel_msg("1782000009.000400", "U_OWNER", "<@U_BOT> cd /work/app")).await;
        settle().await;

        assert!(agent.cd_to.lock().unwrap().is_empty(), "an agent was asked to move");
        assert_eq!(
            b.threads.get(ROOT).and_then(|e| e.repo_path.clone()),
            before,
            "a row moved although nothing was in a thread"
        );
        assert!(
            slack.calls().iter().any(|c| c.contains("`route`")),
            "the reply did not name the verb that does this: {:?}",
            slack.calls()
        );
    }

    /// `route` sets the channel's default and **leaves running threads alone** — that separation is
    /// the whole reason the two verbs exist.
    #[tokio::test]
    async fn route_sets_the_channel_and_leaves_threads_alone() {
        let (d, _slack, agent, _clock) = flow_deps("route-only-channel");
        let ((mut b, _fx), _deliv) = Bridge::for_test_with_deliveries(d);
        running_thread(&mut b, &agent).await;
        let before = b.threads.get(ROOT).and_then(|e| e.repo_path.clone());

        b.on_inbound(&channel_msg("1782000009.000300", "U_OWNER", "<@U_BOT> route /work/app"))
            .await;
        settle().await;

        assert_eq!(b.access.repo_path("C1", &Host::home()).0, "/work/app");
        assert_eq!(
            b.threads.get(ROOT).and_then(|e| e.repo_path.clone()),
            before,
            "route moved a thread that was already running"
        );
        assert!(
            agent.cd_to.lock().unwrap().is_empty(),
            "route told an agent to move"
        );
    }

    /// A registered folder that has since gone away: say so instead of starting in the home directory.
    #[tokio::test]
    async fn a_missing_project_folder_stops_the_start() {
        let (d, slack, agent, _clock) = flow_deps("repo-gone");
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_inbound(&channel_msg("1782000001.000100", "U_OWNER", "<@U_BOT> route /work/proj")).await;
        agent.missing_dirs.lock().unwrap().push("/work/proj".into());
        b.on_inbound(&channel_msg(ROOT, "U_OWNER", "<@U_BOT> fix the tests")).await;
        settle().await;
        let spawned = agent.spawned.lock().unwrap();
        assert!(spawned.iter().all(|r| r.prompt.is_none()), "no agent for the message");
        assert!(agent.delivered.lock().unwrap().is_empty(), "nor handed to a warm one");
        drop(spawned);
        assert!(
            slack.calls().iter().any(|c| c.contains("/work/proj") && c.contains("pwd")),
            "{:?}",
            slack.calls()
        );
        assert!(b.ledger.pending(&ThreadKey::new("C1", ROOT)).is_empty());
    }

    #[tokio::test]
    async fn login_on_a_signed_out_machine_starts_the_sign_in_here() {
        let (d, slack, agent, _clock) = flow_deps("login-signed-out");
        *agent.signed_in.lock().unwrap() = Some(Some(false));
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_inbound(&channel_msg("1782000001.000100", "U_OWNER", "<@U_BOT> login")).await;
        settle().await;
        let calls = slack.calls();
        // The sign-in started here (the link follows after the first poll of the sign-in screen)
        assert!(calls.iter().any(|c| c.starts_with("status C1") && c.ends_with("busy")), "{calls:?}");
        assert!(!calls.iter().any(|c| c.contains("Already signed in")), "{calls:?}");
    }

    /// No Owner on the gateway: only the setup code leads anywhere. `login` and chatter don't start a
    /// sign-in; a wrong code is told so; the right one starts a Claude sign-in (even on a machine that
    /// is already signed in), and only when that succeeds does the sender become the Owner — after
    /// which the code is gone.
    #[tokio::test]
    async fn without_an_owner_the_setup_code_and_a_sign_in_make_the_owner() {
        let (d, slack, agent, _clock) = flow_deps("owner-setup-code");
        let dir = d.dir.clone();
        let (mut b, _fx) = Bridge::for_test(d);
        b.access.owner.clear();
        let code = crate::owner_code::ensure(&dir).unwrap();
        let said = |slack: &FakeChat, what: &str| slack.calls().iter().filter(|c| c.contains(what)).count();
        let in_thread = |ts: &str, text: &str| {
            let mut m = channel_msg(ts, "U_ALICE", text);
            m.thread_ts = Some("1782000000.000100".into());
            m
        };

        b.on_inbound(&channel_msg("1782000001.000100", "U_ALICE", "hello")).await;
        settle().await;
        assert!(slack.calls().is_empty(), "chatter stays dropped: {:?}", slack.calls());

        b.on_inbound(&in_thread("1782000002.000100", "login")).await;
        settle().await;
        assert_eq!(said(&slack, "setup code"), 1, "{:?}", slack.calls());
        assert!(!b.sign_in.awaiting_code("C1"), "login alone starts no sign-in");

        b.on_inbound(&in_thread("1782000003.000100", "AAAA-BBBB")).await;
        settle().await;
        assert_eq!(said(&slack, "doesn't match"), 1, "{:?}", slack.calls());

        // Already signed in on this machine: the sign-in is done again all the same
        *agent.signed_in.lock().unwrap() = Some(Some(true));
        b.on_inbound(&in_thread("1782000004.000100", &code.to_lowercase())).await;
        settle().await;
        assert!(b.sign_in.awaiting_code("C1"), "the right code starts the sign-in: {:?}", slack.calls());
        assert!(b.access.owner.is_empty(), "no Owner before the sign-in succeeds");

        b.on_cmd_fx(CmdFx::LoginFinished { channel: "C1".into(), seat: "000001".into(), bound: Some("U_ALICE".into()) }).await;
        assert_eq!(b.access.owner, "U_ALICE");
        assert_eq!(crate::owner_code::load(&dir), None, "the code is used up");
    }

    /// A machine takes the gateway's Owner from the handshake: a new one replaces its own, and a
    /// gateway that sends none (none yet, or an older one) changes nothing.
    #[test]
    fn a_machine_takes_the_owner_the_gateway_sends() {
        let dir = crate::state_dir::StateDir::at(std::env::temp_dir().join(format!("agentgw-adopt-owner-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(dir.path());
        std::fs::create_dir_all(dir.path()).unwrap();
        assert!(!adopt_owner(&dir, None));
        assert!(adopt_owner(&dir, Some("U_OWNER".into())));
        assert_eq!(bridge::Access::load(&dir).owner, "U_OWNER");
        assert!(!adopt_owner(&dir, Some("U_OWNER".into())), "the same Owner is no change");
        assert!(!adopt_owner(&dir, None), "none sent keeps it");
        assert_eq!(bridge::Access::load(&dir).owner, "U_OWNER");
        let _ = std::fs::remove_dir_all(dir.path());
    }

    /// A DM with no Owner is asked for the setup code too.
    #[tokio::test]
    async fn a_dm_without_an_owner_is_asked_for_the_setup_code() {
        let (d, slack, _agent, _clock) = flow_deps("owner-setup-code-dm");
        let (mut b, _fx) = Bridge::for_test(d);
        b.access.owner.clear();
        let mut m = channel_msg("1782000001.000100", "U_ALICE", "hi");
        m.channel = "D1".into();
        m.channel_kind = crate::chat::ChannelKind::Dm;
        b.on_inbound(&m).await;
        settle().await;
        assert!(slack.calls().iter().any(|c| c.starts_with("post D1") && c.contains("setup code")), "{:?}", slack.calls());
    }

    /// A machine never decides an Owner: with none from the gateway yet it says so, asks for no code,
    /// and a sign-in finished there binds nobody.
    #[tokio::test]
    async fn a_machine_without_an_owner_waits_for_the_gateways() {
        let (d, slack, _agent, _clock) = flow_deps("owner-machine");
        let dir = d.dir.clone();
        let (mut b, _fx) = Bridge::for_test(d);
        b.access.owner.clear();
        b.link = Some(LinkStatus { gateway: Some("gw".into()), address: "ws://gw".into(), up: Default::default() });
        b.on_inbound(&channel_msg("1782000001.000100", "U_ALICE", "<@U_BOT> login")).await;
        settle().await;
        assert!(slack.calls().iter().any(|c| c.contains("hasn't got its owner from the gateway")), "{:?}", slack.calls());
        assert_eq!(crate::owner_code::load(&dir), None, "a machine has no setup code");
        b.on_cmd_fx(CmdFx::LoginFinished { channel: "C1".into(), seat: "000001".into(), bound: Some("U_ALICE".into()) }).await;
        assert!(b.access.owner.is_empty());
    }

    #[tokio::test]
    async fn login_on_a_signed_in_machine_says_so() {
        let (d, slack, _agent, _clock) = flow_deps("login-signed-in");
        // Bare `login` is `login default` where sign-ins are kept apart: its folder is the one asked
        let default = crate::accounts::folder(d.dir.path(), "U_OWNER", crate::accounts::DEFAULT);
        std::fs::create_dir_all(&default).unwrap();
        crate::accounts::mark_signed_in(&default);
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_inbound(&channel_msg("1782000001.000100", "U_OWNER", "<@U_BOT> login")).await;
        settle().await;
        let said = if crate::accounts::separate_sign_ins() { "is already signed in" } else { "Already signed in" };
        assert!(slack.calls().iter().any(|c| c.contains(said)), "{:?}", slack.calls());
    }

    /// **`login` agrees with `account` about a `default` signed in outside `login`** (2026-12-11, on
    /// Windows: `account` said "not yet" and `login` began a sign-in). With no sign-in of agentgw's
    /// in `default`'s folder, `login` asks the sign-in it runs on: signed in, it says so and starts
    /// nothing; signed out, it starts the sign-in as before.
    #[tokio::test]
    async fn login_of_a_default_signed_in_outside_login_says_so() {
        if !crate::accounts::separate_sign_ins() {
            return; // a Mac's bare `login` asks `signed_in` instead
        }
        for signed_in in [true, false] {
            let (d, slack, agent, _clock) = flow_deps(&format!("login-default-ordinary-{signed_in}"));
            *agent.signed_in.lock().unwrap() = Some(Some(signed_in));
            let (mut b, _fx) = Bridge::for_test(d);
            b.on_inbound(&channel_msg("1782000001.000100", "U_OWNER", "<@U_BOT> login")).await;
            settle().await;
            let said = slack.calls().iter().any(|c| c.contains("is already signed in") && c.contains("already had there"));
            assert_eq!(said, signed_in, "signed_in={signed_in}: {:?}", slack.calls());
        }
    }

    /// Every text the account commands post goes by the thread's language, including what `login`
    /// posts from a task of its own while it waits for the URL and the code. (Seen 2026-12-06: in a
    /// Japanese thread `account` answered in Japanese, and `login` posted its link and its "signed in"
    /// in English.)
    #[tokio::test]
    async fn every_account_text_is_in_the_threads_language() {
        let (d, slack, agent, _clock) = flow_deps("account-texts-lang");
        *agent.signed_in.lock().unwrap() = Some(Some(false));
        let eu = crate::accounts::folder(d.dir.path(), "U_OWNER", "acc-eu");
        std::fs::create_dir_all(&eu).unwrap();
        crate::accounts::mark_signed_in(&eu);
        let (mut b, mut fx) = Bridge::for_test(d);
        let root = "1782000001.000100";
        crate::bridge::thread_lang::set("C1", root, crate::i18n::Lang::Ja);
        let mut n = 1;
        let mut said = |text: &str| {
            n += 1;
            let mut m = channel_msg(&format!("17820000{n:02}.000100"), "U_OWNER", text);
            if n > 2 {
                m.thread_ts = Some(root.into());
            } else {
                m.ts = root.into();
            }
            m
        };
        let mut msgs = vec![said("<@U_BOT> login")];
        msgs.push(said("abc-123_4567890defghij#xyz-890")); // the code pasted after the link
        for t in ["account", "account acc-eu", "account default", "account nope", "logout acc-eu"] {
            msgs.push(said(t));
        }
        let posts = |slack: &FakeChat| slack.calls().into_iter().filter(|c| c.starts_with("post ")).collect::<Vec<_>>();
        for m in &msgs {
            crate::bridge::thread_lang::scoped_inbound(m, b.on_inbound(m)).await;
            settle().await;
            if m.text.ends_with("login") || m.text.contains('#') {
                // `login` posts from its own task, after polling the sign-in screen once a second
                let before = posts(&slack).len();
                for _ in 0..50 {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    if posts(&slack).len() > before {
                        break;
                    }
                }
            }
            // What the commands hand back to the receive loop is said there, in the thread's language
            while let Ok(f) = fx.try_recv() {
                let key = f.thread_key();
                crate::bridge::thread_lang::scoped_key(key.as_ref(), b.on_cmd_fx(f)).await;
            }
            settle().await;
        }
        let posts = posts(&slack);
        for want in ["サインインします", "サインインしました", "のアカウント", "acc-eu", "`nope` というアカウントはありません", "サインアウトしました"] {
            assert!(posts.iter().any(|p| p.contains(want)), "{want}: {posts:#?}");
        }
        let japanese = |p: &str| p.chars().any(|c| ('\u{3040}'..='\u{30ff}').contains(&c) || ('\u{4e00}'..='\u{9fff}').contains(&c));
        let english: Vec<_> = posts.iter().filter(|p| !japanese(p)).collect();
        assert!(english.is_empty(), "posted in English: {english:#?}");
        let broken: Vec<_> = posts.iter().filter(|p| marks_touch_japanese(p)).collect();
        assert!(broken.is_empty(), "a mark touches a Japanese letter: {broken:#?}");
    }

    /// `logout` signs this machine's Claude Code out; the Owner stays, so later messages and `login`
    /// are still served. (Seen 2026-11-28: clearing it made everything drop as `no-owner`.)
    #[tokio::test]
    async fn logout_keeps_the_owner() {
        let (d, slack, _agent, _clock) = flow_deps("logout-keeps-owner");
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_cmd_fx(CmdFx::LogoutFinished { result: Ok(()), folder: None, channel: "C1".into(), thread_ts: ROOT.into() })
            .await;
        settle().await;
        assert_eq!(b.access.owner, "U_OWNER");
        assert!(slack.calls().iter().any(|c| c.contains("Signed out of Claude Code on *test-machine*")), "{:?}", slack.calls());
    }

    /// Lets the conversation of `sid` finish its turn, as the stopping pass needs.
    fn end_turn(b: &mut Bridge, clock: &FakeClock) {
        let key = ThreadKey::new("C1", ROOT);
        b.ledger.dispose_all(&key);
        b.activity.lock().unwrap().turn_end(&key, crate::clock::Clock::now_ms(clock));
    }

    /// A conversation that outlived a Bridge restart has no window id until its next hook. It is
    /// still running, so `account <name>` restarts it too. (Seen 2026-12-06 13:28 JST: the switch
    /// counted 0 running conversations right after a deploy, and none moved.)
    #[tokio::test]
    async fn switching_restarts_a_conversation_that_outlived_a_bridge_restart() {
        let (d, _slack, agent, clock) = flow_deps("account-switch-inherited");
        let eu = crate::accounts::folder(d.dir.path(), "U_OWNER", "eu");
        std::fs::create_dir_all(&eu).unwrap();
        crate::accounts::mark_signed_in(&eu);
        let (mut b, _fx) = Bridge::for_test(d);
        let sid = running_thread(&mut b, &agent).await;
        b.workers.warm_mut(&sid).window_id = None; // as after a restart
        assert!(b.conversation_alive(&sid));
        b.on_inbound(&channel_msg("1782000009.000100", "U_OWNER", "<@U_BOT> account eu")).await;
        settle().await;
        assert_eq!(b.accounts.switching, vec![ThreadKey::new("C1", ROOT)], "queued");
        end_turn(&mut b, &clock);
        b.stop_switched().await;
        settle().await;
        assert!(!b.conversation_alive(&sid), "stopped once quiet");
    }

    /// Restarting is decided by the folder, not the name: a conversation started on `~/.claude`
    /// (no `CLAUDE_CONFIG_DIR`) moves when its channel picks `default` and `default` has its own
    /// folder now, though the name it is recorded under is `default` both times.
    #[tokio::test]
    async fn the_same_account_name_on_another_folder_restarts() {
        let (d, _slack, agent, clock) = flow_deps("account-switch-same-name");
        let (mut b, _fx) = Bridge::for_test(d.clone());
        let sid = running_thread(&mut b, &agent).await;
        assert_eq!(b.threads.get(ROOT).and_then(|e| e.config_dir.clone()), None, "started on ~/.claude");
        let own = crate::accounts::folder(d.dir.path(), "U_OWNER", crate::accounts::DEFAULT);
        std::fs::create_dir_all(&own).unwrap();
        crate::accounts::mark_signed_in(&own);
        b.on_inbound(&channel_msg("1782000009.000100", "U_OWNER", "<@U_BOT> account default")).await;
        settle().await;
        assert_eq!(b.accounts.switching, vec![ThreadKey::new("C1", ROOT)], "queued by folder");
        end_turn(&mut b, &clock);
        b.stop_switched().await;
        settle().await;
        assert!(!b.conversation_alive(&sid));
        let mut next = channel_msg("1782000010.000100", "U_OWNER", "go on");
        next.thread_ts = Some(ROOT.into());
        b.on_inbound(&next).await;
        settle().await;
        let last = agent.spawned.lock().unwrap().last().cloned().unwrap();
        assert_eq!(last.resume_from.as_ref().map(|s| s.as_str().to_string()), Some(sid), "the same conversation");
        assert_eq!(last.config_dir.as_deref(), Some(own.to_str().unwrap()), "on default's own folder");
        assert_eq!(b.threads.get(ROOT).and_then(|e| e.config_dir.clone()).as_deref(), Some(own.to_str().unwrap()), "recorded");
    }

    /// The first `login` to `default` moves it from `~/.claude` to its own folder: the conversations
    /// still running on `~/.claude` restart there once quiet. A conversation already on the right
    /// folder is left alone.
    #[tokio::test]
    async fn signing_in_to_default_restarts_the_conversations_on_the_old_folder() {
        let (d, _slack, agent, clock) = flow_deps("account-login-moves");
        let (mut b, _fx) = Bridge::for_test(d.clone());
        let sid = running_thread(&mut b, &agent).await;
        // Not signed in yet: nothing to move
        b.on_cmd_fx(CmdFx::AccountSignedIn { name: crate::accounts::DEFAULT.into(), signed_in: true, email: "a@example.com".into() }).await;
        assert!(b.accounts.switching.is_empty(), "same folder: left alone");
        let own = crate::accounts::folder(d.dir.path(), "U_OWNER", crate::accounts::DEFAULT);
        std::fs::create_dir_all(&own).unwrap();
        crate::accounts::mark_signed_in(&own);
        b.on_cmd_fx(CmdFx::AccountSignedIn { name: crate::accounts::DEFAULT.into(), signed_in: true, email: "a@example.com".into() }).await;
        assert_eq!(b.accounts.switching, vec![ThreadKey::new("C1", ROOT)], "mid-turn: waits");
        end_turn(&mut b, &clock);
        b.stop_switched().await;
        settle().await;
        assert!(!b.conversation_alive(&sid), "stopped once quiet");
    }

    /// A pool agent on another folder than `default`'s is never claimed, so it is closed and the
    /// refill starts one on the right folder. One already on it stays.
    #[tokio::test]
    async fn pool_agents_off_defaults_folder_are_closed() {
        let (d, _slack, agent, _clock) = flow_deps("account-pool-moved");
        let (mut b, _fx) = Bridge::for_test(d.clone());
        let mut put = |b: &mut Bridge, sid: &str, cwd: &str| {
            let req = crate::agent::SpawnReq {
                session_id: crate::agent::SessionId::from(sid.to_string()),
                cwd: cwd.into(),
                prompt: None,
                resume_from: None,
                fork: false,
                window: crate::agent::SessionId::from(sid.to_string()).window_name(),
                state: crate::agent::WorkerState::Absent,
                hooks_file: String::new(),
                mcp_config: String::new(),
                moved_from: None,
                config_dir: None,
            };
            crate::agent::Agent::spawn(agent.as_ref(), &req).unwrap();
            b.workers.insert_pool(bridge::PoolKey::of_cwd(cwd), worker::PoolWorker { session_id: sid.into(), spawned_at_ms: 0, cwd: cwd.into(), resumed: false });
        };
        put(&mut b, "pool-a", "/a");
        b.retire_moved_pools().await;
        assert!(b.conversation_alive("pool-a"), "on ~/.claude, as default is: kept");
        let own = crate::accounts::folder(d.dir.path(), "U_OWNER", crate::accounts::DEFAULT);
        std::fs::create_dir_all(&own).unwrap();
        crate::accounts::mark_signed_in(&own);
        b.retire_moved_pools().await;
        assert!(!b.conversation_alive("pool-a"), "default moved to its own folder: closed");
        assert!(!b.workers.has_pool(&bridge::PoolKey::of_cwd("/a")), "dropped, so the refill starts one");
    }

    /// `account <name>` restarts the channel's running conversations on the new account: each is
    /// stopped once it has finished its turn (not in the middle of one), and the next message carries
    /// it on, as the same conversation, on the new account.
    #[tokio::test]
    async fn switching_account_restarts_the_channels_conversations_once_quiet() {
        let (d, slack, agent, clock) = flow_deps("account-switch-restart");
        let eu = crate::accounts::folder(d.dir.path(), "U_OWNER", "eu");
        std::fs::create_dir_all(&eu).unwrap();
        crate::accounts::mark_signed_in(&eu);
        let (mut b, _fx) = Bridge::for_test(d);
        let sid = running_thread(&mut b, &agent).await;
        let key = ThreadKey::new("C1", ROOT);
        b.on_inbound(&channel_msg("1782000009.000100", "U_OWNER", "<@U_BOT> account eu")).await;
        settle().await;
        assert!(slack.calls().iter().any(|c| c.contains("restart on it")), "{:?}", slack.calls());
        // In the middle of its turn: left running, and its thread now says `eu`
        assert!(b.workers.window_of(&sid).is_some(), "not stopped mid-turn");
        assert_eq!(b.threads.get(ROOT).and_then(|e| e.account.clone()).as_deref(), Some("eu"));
        b.stop_switched().await;
        assert!(b.workers.window_of(&sid).is_some(), "still mid-turn");
        // The turn ends: stopped on the next pass
        b.ledger.dispose_all(&key);
        b.activity.lock().unwrap().turn_end(&key, crate::clock::Clock::now_ms(clock.as_ref()));
        b.stop_switched().await;
        settle().await;
        assert!(b.workers.window_of(&sid).is_none(), "stopped once quiet");
        assert!(b.accounts.switching.is_empty());
        // The next message carries the same conversation on, on `eu`
        let mut next = channel_msg("1782000010.000100", "U_OWNER", "go on");
        next.thread_ts = Some(ROOT.into());
        b.on_inbound(&next).await;
        settle().await;
        let spawned = agent.spawned.lock().unwrap();
        let last = spawned.last().unwrap();
        assert_eq!(last.resume_from.as_ref().map(|s| s.as_str().to_string()), Some(sid.clone()), "the same conversation");
        assert_eq!(last.config_dir.as_deref(), Some(eu.to_str().unwrap()), "on the new account");
    }

    /// A channel on `eu` with a conversation started on `default` (as before the switch), its
    /// first request answered, mid-turn. Returns (the bridge, its fixtures, the agent's session,
    /// eu's folder).
    async fn switched_off_default(name: &str) -> (Bridge, mpsc::Receiver<CmdFx>, Arc<FakeChat>, Arc<FakeAgent>, Arc<FakeClock>, String, std::path::PathBuf) {
        let (d, slack, agent, clock) = flow_deps(name);
        let eu = crate::accounts::folder(d.dir.path(), "U_OWNER", "eu");
        std::fs::create_dir_all(&eu).unwrap();
        crate::accounts::mark_signed_in(&eu);
        let (mut b, fx) = Bridge::for_test(d);
        let sid = running_thread(&mut b, &agent).await;
        b.ledger.dispose_all(&ThreadKey::new("C1", ROOT));
        b.on_inbound(&channel_msg("1782000009.000100", "U_OWNER", "<@U_BOT> account eu")).await;
        settle().await;
        assert_eq!(b.accounts.switching, vec![ThreadKey::new("C1", ROOT)], "queued, mid-turn");
        assert_eq!(b.threads.get(ROOT).and_then(|e| e.account.clone()).as_deref(), Some("eu"), "the record says eu already");
        assert_eq!(b.running_account(ROOT), "default", "but it runs on default");
        (b, fx, slack, agent, clock, sid, eu)
    }

    /// The old account's limit, met by a conversation still running on it after the channel
    /// switched, is recorded (and told to the Owner) as the old account's, not the new one's. What
    /// that turn could not answer goes to the new account instead of being given up.
    /// (Seen 2026-12-06 21:17 JST: `default`'s limit recorded and told as `personal`'s, and the
    /// request that hit it never sent again.)
    #[tokio::test]
    async fn a_limit_after_a_switch_is_the_old_accounts_and_its_request_goes_to_the_new_one() {
        let (mut b, _fx, slack, agent, clock, sid, eu) = switched_off_default("account-switch-limit-turn").await;
        let now = crate::clock::Clock::now_ms(clock.as_ref());
        let reset = now + 13 * 60_000;
        // A request reaches the old conversation before anyone knows default is at its limit
        let mut ask = channel_msg("1782000010.000100", "U_OWNER", "carry on please");
        ask.thread_ts = Some(ROOT.into());
        b.on_inbound(&ask).await;
        settle().await;
        assert!(b.ledger.pending(&ThreadKey::new("C1", ROOT)).contains(&ask.ts), "handed to the old conversation");
        *agent.limit_hit.lock().unwrap() = Some(crate::agent::LimitHit { detail: "You've hit your 5-hour limit · resets 9:30pm (Asia/Tokyo)".into(), reset_ms: reset });
        b.on_hook(HookEvent {
            kind: "error".into(),
            session_id: sid.clone(),
            payload: serde_json::json!({ "hook_event_name": "StopFailure", "error_type": null }),
            respond: None,
        })
        .await;
        settle().await;
        assert_eq!(b.limited_until_ms, reset, "default's limit");
        assert_eq!(b.limit_of("eu"), 0, "eu is not at its limit");
        let calls = slack.calls();
        assert!(!calls.iter().any(|c| c.contains("`eu`") && c.contains("usage limit")), "the Owner is not told eu stopped: {calls:?}");
        assert!(calls.iter().any(|c| c.contains("`default`") && c.contains("usage limit")), "the Owner is told default stopped: {calls:?}");
        assert!(!calls.iter().any(|c| c.contains("reached your Claude Code usage limit")), "the thread is not told to wait: {calls:?}");
        // Next tick: the old conversation is stopped though not quiet, and the request goes to eu
        b.stop_switched().await;
        settle().await;
        assert!(!b.conversation_alive(&sid), "stopped at once");
        b.release_held().await;
        settle().await;
        let spawned = agent.spawned.lock().unwrap();
        let last = spawned.last().unwrap();
        assert_eq!(last.resume_from.as_ref().map(|s| s.as_str().to_string()), Some(sid.clone()), "the same conversation");
        assert_eq!(last.config_dir.as_deref(), Some(eu.to_str().unwrap()), "on eu");
        assert!(last.prompt.as_deref().is_some_and(|p| p.contains("carry on please")), "with the request: {:?}", last.prompt);
        drop(spawned);
        let notice = crate::bridge::limits::switched_notice("eu");
        assert!(slack.calls().contains(&format!("post C1 {ROOT} {notice}")), "{:?}", slack.calls());
    }

    /// When the old account is known to be at its limit, its conversation is stopped at once (not
    /// once quiet), and a request arriving meanwhile is not handed to it: it goes to the new account
    /// right after, without a "kept until" notice.
    #[tokio::test]
    async fn a_conversation_left_on_an_account_at_its_limit_is_stopped_and_skipped() {
        let (mut b, _fx, slack, agent, clock, sid, eu) = switched_off_default("account-switch-limit-known").await;
        let now = crate::clock::Clock::now_ms(clock.as_ref());
        b.limited_until_ms = now + 13 * 60_000;
        let before = agent.spawned.lock().unwrap().len();
        let mut ask = channel_msg("1782000010.000100", "U_OWNER", "carry on please");
        ask.thread_ts = Some(ROOT.into());
        b.on_inbound(&ask).await;
        settle().await;
        assert!(!b.ledger.pending(&ThreadKey::new("C1", ROOT)).contains(&ask.ts), "not handed to the old conversation");
        assert!(!slack.calls().iter().any(|c| c.contains("This request is kept")), "no wait notice: {:?}", slack.calls());
        b.stop_switched().await;
        settle().await;
        assert!(!b.conversation_alive(&sid), "stopped mid-turn: it can do nothing on default");
        b.release_held().await;
        settle().await;
        let spawned = agent.spawned.lock().unwrap();
        assert_eq!(spawned.len(), before + 1);
        let last = spawned.last().unwrap();
        assert_eq!(last.config_dir.as_deref(), Some(eu.to_str().unwrap()), "on eu");
        assert!(last.prompt.as_deref().is_some_and(|p| p.contains("carry on please")), "{:?}", last.prompt);
    }

    /// A request kept for an account at its limit is handed over as soon as its channel switches
    /// to an account that is not, not at the old account's reset.
    #[tokio::test]
    async fn a_kept_request_goes_at_once_when_its_channel_switches() {
        let (d, slack, agent, clock) = flow_deps("limit-hold-switch");
        let eu = crate::accounts::folder(d.dir.path(), "U_OWNER", "eu");
        std::fs::create_dir_all(&eu).unwrap();
        crate::accounts::mark_signed_in(&eu);
        let (mut b, _fx) = Bridge::for_test(d);
        let until_ms = crate::clock::Clock::now_ms(clock.as_ref()) + 3_600_000;
        b.limited_until_ms = until_ms;
        b.on_inbound(&channel_msg(ROOT, "U_OWNER", "<@U_BOT> fix the tests")).await;
        settle().await;
        assert!(agent.spawned.lock().unwrap().is_empty(), "kept");
        b.release_held().await;
        assert!(agent.spawned.lock().unwrap().is_empty(), "still kept: nothing switched");
        b.on_inbound(&channel_msg("1782000009.000100", "U_OWNER", "<@U_BOT> account eu")).await;
        settle().await;
        b.release_held().await;
        settle().await;
        let spawned = agent.spawned.lock().unwrap();
        assert_eq!(spawned.len(), 1, "handed over before default's reset: {:?}", slack.calls());
        assert_eq!(spawned[0].config_dir.as_deref(), Some(eu.to_str().unwrap()), "on eu");
        drop(spawned);
        let notice = crate::bridge::limits::switched_notice("eu");
        assert!(slack.calls().contains(&format!("post C1 {ROOT} {notice}")), "{:?}", slack.calls());
        assert!(!std::fs::read_to_string(b.deps.dir.path().join("held-requests.json")).unwrap().contains("fix the tests"));
    }

    /// `logout <name>` signs out that account's folder and stops only its conversations.
    #[tokio::test]
    async fn logout_of_one_account_stops_only_its_conversations() {
        let (d, slack, agent, _clock) = flow_deps("logout-one-account");
        let dir = crate::accounts::folder(d.dir.path(), "U_OWNER", "eu");
        std::fs::create_dir_all(&dir).unwrap();
        crate::accounts::mark_signed_in(&dir);
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_inbound(&channel_msg("1782000001.000100", "U_OWNER", "<@U_BOT> logout eu")).await;
        settle().await;
        assert!(!crate::accounts::holds_sign_in(&dir), "the folder no longer counts as signed in");
        assert!(b.accounts.signed_out.contains("eu"), "{:?}", b.accounts.signed_out);
        assert!(slack.calls().iter().any(|c| c.contains("`eu`")), "{:?}", slack.calls());
        let _ = agent;
        // An account that was never made is said so, and nothing is signed out
        b.on_inbound(&channel_msg("1782000002.000100", "U_OWNER", "<@U_BOT> logout nope")).await;
        settle().await;
        assert!(slack.calls().iter().any(|c| c.contains("`nope`")), "{:?}", slack.calls());
    }

    /// **A bare `login` / `logout` in a channel is about that channel's account** (OPS-232, seen
    /// 2026-12-11: on a channel set to `personal`, `login` answered about `default`). Where the
    /// channel uses `default`, or has no account of its own (a direct message), it is `default`.
    #[tokio::test]
    async fn bare_login_and_logout_are_about_the_channels_account() {
        let (d, slack, agent, _clock) = flow_deps("bare-login-channel-account");
        let personal = crate::accounts::folder(d.dir.path(), "U_OWNER", "personal");
        std::fs::create_dir_all(&personal).unwrap();
        crate::accounts::mark_signed_in(&personal);
        let (mut b, _fx) = Bridge::for_test(d);
        b.accounts.map.insert("C1".into(), serde_json::json!({"name": "personal", "from": "", "from_name": "", "channel_name": "c1", "machine": b.machine_name}));
        b.on_inbound(&channel_msg("1782000001.000100", "U_OWNER", "<@U_BOT> login")).await;
        settle().await;
        assert!(slack.calls().iter().any(|c| c.contains("`personal`") && c.contains("already signed in")), "{:?}", slack.calls());
        assert!(!slack.calls().iter().any(|c| c.contains("`default`")), "{:?}", slack.calls());
        b.on_inbound(&channel_msg("1782000002.000100", "U_OWNER", "<@U_BOT> logout")).await;
        settle().await;
        assert_eq!(*agent.logged_out.lock().unwrap(), vec![Some(personal.to_string_lossy().into_owned())], "the channel's account only");
        // A direct message has no account of its own: `default`
        let mut dm = channel_msg("1782000003.000100", "U_OWNER", "login");
        dm.channel = "D1".into();
        dm.channel_kind = crate::chat::ChannelKind::Dm;
        assert_eq!(b.message_account(&dm.channel, &dm.ts), crate::accounts::DEFAULT);
    }

    /// **`logout default` signs out what `default` runs on** (OPS-232). Without a sign-in of
    /// agentgw's in its folder, that is the ordinary one, as the bare `logout`; signing out the empty
    /// folder said "signed out" while it went on working. With its own sign-in, its folder.
    #[tokio::test]
    async fn logout_default_signs_out_the_sign_in_it_runs_on() {
        let (d, _slack, agent, _clock) = flow_deps("logout-default-ordinary");
        let dir = crate::accounts::folder(d.dir.path(), "U_OWNER", crate::accounts::DEFAULT);
        std::fs::create_dir_all(&dir).unwrap();
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_inbound(&channel_msg("1782000001.000100", "U_OWNER", "<@U_BOT> logout default")).await;
        settle().await;
        assert_eq!(*agent.logged_out.lock().unwrap(), vec![None], "the ordinary sign-in");
        let (d, _slack, agent, _clock) = flow_deps("logout-default-own");
        let dir = crate::accounts::folder(d.dir.path(), "U_OWNER", crate::accounts::DEFAULT);
        std::fs::create_dir_all(&dir).unwrap();
        crate::accounts::mark_signed_in(&dir);
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_inbound(&channel_msg("1782000002.000100", "U_OWNER", "<@U_BOT> logout default")).await;
        settle().await;
        assert_eq!(*agent.logged_out.lock().unwrap(), vec![Some(dir.to_string_lossy().into_owned())], "its own folder");
    }

    /// **Another account is measured in its own folder, never the ordinary one** (OPS-232). One
    /// whose sign-in is gone showed as signed in under `default`'s email. One signed in outside
    /// `login` (no mark of agentgw's) shows signed in and gets the mark, so its conversations run
    /// as `account` says; `login` of it says it is signed in instead of starting a second sign-in.
    #[tokio::test]
    async fn another_account_is_measured_in_its_own_folder() {
        if !crate::accounts::separate_sign_ins() {
            return; // a Mac first checks that its folders keep sign-ins apart
        }
        let (d, slack, agent, _clock) = flow_deps("account-own-folder");
        let gone = crate::accounts::folder(d.dir.path(), "U_OWNER", "acc-gone");
        let outside = crate::accounts::folder(d.dir.path(), "U_OWNER", "acc-out");
        for f in [&gone, &outside] {
            std::fs::create_dir_all(f).unwrap();
        }
        agent.signed_out_dirs.lock().unwrap().push(Some(gone.to_string_lossy().into_owned()));
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_inbound(&channel_msg("1782000001.000100", "U_OWNER", "<@U_BOT> account")).await;
        settle().await;
        let asked = agent.auth_asked.lock().unwrap().clone();
        assert!(asked.contains(&Some(gone.to_string_lossy().into_owned())), "{asked:?}");
        let post = slack.calls().into_iter().find(|c| c.contains("acc-gone")).unwrap_or_else(|| panic!("{:?}", slack.calls()));
        let gone_block = post.split("\n\n").find(|b| b.contains("acc-gone")).unwrap();
        assert!(gone_block.starts_with("❌ *acc-gone*") && !gone_block.contains('%'), "signed out, no usage: {post}");
        assert!(!crate::accounts::holds_sign_in(&gone), "a signed-out folder gets no mark");
        assert!(crate::accounts::holds_sign_in(&outside), "signed in outside login: marked");
        assert_eq!(b.account_choice("acc-out"), crate::accounts::Choice::Folder(outside.clone()));
        // `login` of one signed in outside `login` says so and starts nothing
        crate::accounts::unmark_signed_in(&outside);
        b.on_inbound(&channel_msg("1782000002.000100", "U_OWNER", "<@U_BOT> login acc-out")).await;
        settle().await;
        assert!(slack.calls().iter().any(|c| c.contains("acc-out") && (c.contains("already signed in") || c.contains("既に"))), "{:?}", slack.calls());
        assert!(crate::accounts::holds_sign_in(&outside));
    }

    /// **The machine's sign-in watch does not ask the ordinary sign-in once `default` has its own**
    /// (OPS-232): the accounts' watch checks that folder, and the ordinary one may well be signed
    /// out while every agent works.
    #[tokio::test]
    async fn the_machine_watch_skips_the_ordinary_sign_in_once_default_has_its_own() {
        let (d, slack, agent, _clock) = flow_deps("sign-in-watch-own-default");
        let dir = crate::accounts::folder(d.dir.path(), "U_OWNER", crate::accounts::DEFAULT);
        std::fs::create_dir_all(&dir).unwrap();
        crate::accounts::mark_signed_in(&dir);
        *agent.signed_in.lock().unwrap() = Some(Some(false));
        let (mut b, _fx) = Bridge::for_test(d);
        b.sign_in_tick().await;
        assert!(!slack.calls().iter().any(|c| c.contains("signed out") || c.contains("切れています")), "{:?}", slack.calls());
    }

    /// `account` lists each account under its own heading, with its usage measured on the spot,
    /// in the language people write in when the command itself says none (seen 2026-12-06: a bare
    /// `account` came out in English on one line, with times as `Asia/Tokyo`).
    #[tokio::test]
    async fn the_account_list_is_one_heading_per_account_in_the_owners_language() {
        let (d, slack, agent, _clock) = flow_deps("account-list");
        // `default` has no sign-in of agentgw's, and the ordinary one is signed out too
        agent.signed_out_dirs.lock().unwrap().push(None);
        let eu = crate::accounts::folder(d.dir.path(), "U_OWNER", "acc-eu");
        std::fs::create_dir_all(&eu).unwrap();
        crate::accounts::mark_signed_in(&eu);
        *agent.usage.lock().unwrap() = Some(vec![
            crate::agent::UsageRow { label: "Current session".into(), pct: "14".into(), reset: "".into() },
            crate::agent::UsageRow { label: "Current week (all models)".into(), pct: "15".into(), reset: "".into() },
        ]);
        let (mut b, _fx) = Bridge::for_test(d);
        crate::bridge::thread_lang::set("C9", "1782000000.000900", crate::i18n::Lang::Ja);
        // As the receive loop does: the reply goes out in the thread's language
        let m = channel_msg("1782000001.000100", "U_OWNER", "<@U_BOT> account");
        crate::bridge::thread_lang::scoped_inbound(&m, b.on_inbound(&m)).await;
        settle().await;
        let post = slack.calls().into_iter().find(|c| c.contains("このチャンネルは")).unwrap_or_else(|| panic!("{:?}", slack.calls()));
        // One plain post (blocks were folded behind "Show more"), with no "accounts on <machine>,
        // as of <time>" line (the Owner, 2026-12-07): per account a heading and one indented line
        // per limit, the bars lined up
        assert_eq!(
            post,
            "post C1 1782000001.000100 👉 *このチャンネルは default を使っています*\n\
             \n\
             *default* サインイン: まだです\n\
             \n\
             *acc-eu*\n\u{2003}`5時間 ███░░░░░░░░░░░░░░░░  14%`\n\u{2003}`1週間 ███░░░░░░░░░░░░░░░░  15%`"
        );
        assert!(!post.contains("時点"), "{post}");
        assert!(!post.contains("login") && !post.contains("なし"), "{post}");
        assert!(!marks_touch_japanese(&post), "{post}");
        assert!(!post.contains("切り替えるには"), "{post}");
        assert!(!post.contains("used by") && !post.contains("Asia/Tokyo"), "{post}");
    }

    /// **The bars of one account line up** (seen 2026-12-06: the `1週間(Fable)` bar started left of
    /// the others). Each limit's name is inside the bar's code span, where Latin letters and spaces
    /// are one fixed width: the part before the bar has as many Japanese letters at the same places
    /// and the same number of other characters on every line, so the bars start in one column
    /// whatever width a Japanese letter has.
    #[test]
    fn the_bars_of_an_account_line_up() {
        crate::clock::set_owner_zone("Asia/Tokyo");
        let auth = crate::agent::AuthStatus { logged_in: true, email: "a@example.com".into(), ..Default::default() };
        let row = |l: &str, p: &str| crate::agent::UsageRow { label: l.into(), pct: p.into(), reset: "Dec 12, 12pm (Asia/Tokyo)".into() };
        let rows = vec![row("Current session", "17"), row("Current week (all models)", "19"), row("Current week (Fable)", "0")];
        for lang in [crate::i18n::Lang::Ja, crate::i18n::Lang::En] {
            let text = crate::i18n::with(lang, || crate::bridge::accounts::account_block_text("default", true, Some(&auth), true, Some(&rows), &mut Vec::new(), &[]));
            let fronts: Vec<&str> = text
                .lines()
                .skip(1)
                .map(|l| {
                    let span = l.split('`').nth(1).unwrap_or_else(|| panic!("a code span: {l}"));
                    &span[..span.find(['█', '░']).unwrap()]
                })
                .collect();
            assert_eq!(fronts.len(), 3, "{text}");
            // Japanese letters at the same places (`5時間` / `1週間`: a digit, then two kanji, which
            // share one width in a font), and the same number of Latin letters and spaces
            let japanese = |f: &str| f.chars().map(|c| !c.is_ascii()).collect::<Vec<bool>>()[..f.chars().take_while(|c| !c.is_ascii() || c.is_ascii_digit()).count()].to_vec();
            let others = |f: &str| f.chars().filter(char::is_ascii).count();
            for f in &fronts {
                assert_eq!(others(f), others(fronts[0]), "{lang:?}: {fronts:?}");
                assert_eq!(japanese(f), japanese(fronts[0]), "{lang:?}: {fronts:?}");
                assert_eq!(f.chars().filter(|c| !c.is_ascii()).count(), fronts[0].chars().filter(|c| !c.is_ascii()).count(), "{lang:?}: {fronts:?}");
                assert!(!f.contains(['\u{3000}', '\u{2002}', '\u{2003}']), "only plain spaces: {fronts:?}");
            }
        }
    }

    /// A limit's line in `account` is the Owner's sample (2026-12-07) character for character:
    /// percentage, two spaces, 🔄, the reset, and the time left, with the expected hit inside it.
    #[test]
    fn a_limits_line_is_the_owners_sample() {
        let limit = |pct: &str, hit: Option<&str>, reset_ms: Option<u64>| crate::bridge::command::agent::Limit {
            label: "1週間".into(),
            bar: String::new(),
            pct: pct.into(),
            full: false,
            reset: Some("12/12 12:00 JST".into()),
            hit: hit.map(str::to_string),
            reset_ms,
        };
        let now = 1_000_000_000_000;
        let (m, h, d) = (60_000, 3_600_000, 86_400_000);
        crate::i18n::with(crate::i18n::Lang::Ja, || {
            let tail = |l| crate::bridge::accounts::limit_tail(&l, now);
            assert_eq!(tail(limit("9", None, Some(now + h + 55 * m))), ":arrows_counterclockwise: 12/12 12:00 JST ( あと 1時間55分 )");
            // No "ごろ" (the Owner, 2026-12-07 00:59)
            assert_eq!(
                tail(limit("41", Some("12/09 05:09 JST"), Some(now + 4 * d + 11 * h + 20 * m))),
                ":arrows_counterclockwise: 12/12 12:00 JST ( あと 4日11時間 :warning: 12/09 05:09 JST に上限に達します)"
            );
            assert_eq!(tail(limit("3", None, Some(now + 12 * m))), ":arrows_counterclockwise: 12/12 12:00 JST ( あと 12分 )");
            // No reset time read: nothing after the percentage
            let mut none = limit("0", None, None);
            none.reset = None;
            assert_eq!(tail(none), "");
            // A reset written as text that could not be read as a moment: no time left
            assert_eq!(tail(limit("5", None, None)), ":arrows_counterclockwise: 12/12 12:00 JST");
        });
        crate::i18n::with(crate::i18n::Lang::En, || {
            assert_eq!(
                crate::bridge::accounts::limit_tail(&limit("41", Some("12/09 05:09 JST"), Some(now + 4 * d + 11 * h)), now),
                ":arrows_counterclockwise: 12/12 12:00 JST ( 4d 11h left :warning: expected to reach limit at 12/09 05:09 JST)"
            );
        });
    }

    /// The restart notice is in the language of the thread it goes to (seen 2026-12-06: English in a
    /// Japanese thread).
    #[tokio::test]
    async fn the_restart_notice_is_in_the_threads_language() {
        crate::bridge::thread_lang::set("C_RJA", "1782000000.000100", crate::i18n::Lang::Ja);
        crate::bridge::thread_lang::set("C_REN", "1782000000.000200", crate::i18n::Lang::En);
        assert_eq!(restart_notice_for("C_RJA", Some("1782000000.000100")).await, "🙏 agentgw を数秒だけ再起動します。動いている Claude は止まらず、作業は続きます。");
        assert!(restart_notice_for("C_REN", Some("1782000000.000200")).await.starts_with("🙏 agentgw is restarting"));
    }

    /// The account list's other headings: the same Claude account as one above, a used-up limit
    /// (⛔, and when it comes back), and a signed-out account on one line.
    #[test]
    fn account_headings_say_same_used_up_and_signed_out() {
        crate::clock::set_owner_zone("Asia/Tokyo");
        let auth = |e: &str| crate::agent::AuthStatus { logged_in: true, email: e.into(), ..Default::default() };
        // The reset is always two days ahead: a fixed date turns into a past one and the "( あと …"
        // part disappears (this test failed from 2026-12-08 on)
        let day = (chrono::Utc::now() + chrono::Duration::hours(9) + chrono::Duration::days(2)).date_naive();
        let reset = format!("{}, 2:59pm (Asia/Tokyo)", day.format("%b %-d"));
        let shown = format!(" 100%` :arrows_counterclockwise: {} 15:00 JST ( あと ", day.format("%m/%d"));
        let rows = |p: &str| vec![crate::agent::UsageRow { label: "Current week (all models)".into(), pct: p.into(), reset: reset.clone() }];
        crate::i18n::with(crate::i18n::Lang::Ja, || {
            let mut seen = Vec::new();
            let a = crate::bridge::accounts::account_block_text("default", true, Some(&auth("a@example.com")), true, Some(&rows("18")), &mut seen, &[]);
            assert!(a.starts_with("*default* a@example.com\n"), "{a}");
            let b = crate::bridge::accounts::account_block_text("work", true, Some(&auth("a@example.com")), true, Some(&rows("18")), &mut seen, &["<#C1>".into()]);
            assert_eq!(b, "*work* a@example.com — default と同じアカウントなので、利用量も同じです ・ 使用中: <#C1>");
            let full = crate::bridge::accounts::account_block_text("jp", true, Some(&auth("b@example.com")), true, Some(&rows("100")), &mut seen, &[]);
            // The mark after the name and email (the Owner, 2026-12-07)
            assert!(full.starts_with("*jp* b@example.com ⛔\n"), "{full}");
            // 2:59pm is shown as the next 5 minutes; a used-up limit takes the same form as the others
            assert!(full.contains(&shown), "{full}");
            let out = crate::bridge::accounts::account_block_text("jp", true, Some(&auth("b@example.com")), false, None, &mut seen, &[]);
            assert_eq!(out, "❌ *jp* b@example.com - サインインが切れています。 `login jp` と送ってください");
            for t in [&a, &b, &full, &out] {
                assert!(!marks_touch_japanese(t), "{t}");
            }
        });
    }

    /// **A `default` signed in outside `login` shows as signed in, on every OS** (seen 2026-12-11:
    /// "sign-in: not yet" under its own email on a Mac, then on Windows, while it worked). What
    /// `claude auth status` says of the sign-in it runs on is taken as is; a `default` signed in
    /// nowhere, or one the sign-in watch saw signed out, still shows "not yet".
    #[test]
    fn a_default_signed_in_outside_login_shows_as_signed_in() {
        use crate::bridge::accounts::{account_block_text, counts_as_signed_in};
        // (logged in, the watch saw it signed out) → shown signed in
        for ((l, o), want) in [((true, false), true), ((false, false), false), ((true, true), false), ((false, true), false)] {
            assert_eq!(counts_as_signed_in(l, o), want, "logged_in={l} out={o}");
        }
        crate::clock::set_owner_zone("Asia/Tokyo");
        let auth = |logged_in: bool| crate::agent::AuthStatus { logged_in, email: "tito@example.com".into(), ..Default::default() };
        let rows = |p: &str| vec![crate::agent::UsageRow { label: "Current session".into(), pct: p.into(), reset: "Dec 12, 12pm (Asia/Tokyo)".into() }];
        for lang in [crate::i18n::Lang::Ja, crate::i18n::Lang::En] {
            crate::i18n::with(lang, || {
                // No mark of agentgw's, signed in, at its limit — its email, ⛔ and the usage line
                let mac = account_block_text("default", false, Some(&auth(true)), true, Some(&rows("100")), &mut Vec::new(), &[]);
                assert!(mac.starts_with("*default* tito@example.com ⛔\n"), "{mac}");
                assert!(mac.contains(" 100%`"), "{mac}");
                assert!(!mac.contains("まだ") && !mac.contains("not yet"), "{mac}");
                // Signed in nowhere: "not yet", as before
                let want = crate::t!("*default* sign-in: not yet", "*default* サインイン: まだです");
                for (a, signed_in) in [(Some(auth(false)), false), (None, false), (Some(auth(true)), false)] {
                    assert_eq!(account_block_text("default", false, a.as_ref(), signed_in, None, &mut Vec::new(), &[]), want);
                }
            });
        }
    }

    /// Not a check: prints what the account commands post, built by the real code with **this
    /// machine's real accounts** (their sign-in and `/usage` are only read). Run on dock with
    /// `cargo test --lib show_the_account_texts -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore]
    async fn show_the_account_texts() {
        let home = std::path::PathBuf::from(std::env::var("HOME").unwrap());
        let real = home.join(".local/state/agentgw");
        let owner = serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(real.join("access.json")).unwrap()).unwrap()["owner"].as_str().unwrap().to_string();
        crate::clock::set_owner_zone("Asia/Tokyo");
        for (lang, ch) in [(crate::i18n::Lang::Ja, "C_JA"), (crate::i18n::Lang::En, "C_EN")] {
            let path = std::env::temp_dir().join(format!("agentgw-show-{ch}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("access.json"), format!(r#"{{"owner":"{owner}"}}"#)).unwrap();
            for name in crate::accounts::names(&real, &owner) {
                let from = crate::accounts::folder(&real, &owner, &name);
                std::os::unix::fs::symlink(&from, crate::accounts::folder(&path, &owner, &name)).unwrap();
            }
            let slack = Arc::new(FakeChat::in_channels(&[(ch, "agentgw")]));
            let agent: crate::agent::AgentRef = Arc::new(crate::agent::claude::Claude::new(crate::agent::tmux::Tmux::real()));
            let d = Deps { slack: slack.clone(), agent, clock: Arc::new(crate::clock::SystemClock), dir: crate::state_dir::StateDir::at(path) };
            let (mut b, _fx) = Bridge::for_test(d);
            b.machine_name = "dock".into();
            let root = "1796520108.790619";
            crate::i18n::scoped(lang, async {
                b.account_list(ch, root).await;
                b.account_set(ch, root, "acc-eu").await;
                b.account_set(ch, root, "default").await;
                b.account_set(ch, root, "nope").await;
                b.account_set(ch, root, "Bad_Name").await;
            }).await;
            crate::i18n::with(lang, || {
                for (what, text) in crate::bridge::accounts::sample_texts() {
                    println!("==== {lang:?} {what}\n{text}\n");
                }
                let help = crate::bridge::command::bridge::help(true, b.deps.agent.as_ref());
                let account = help.split("\n\n").find(|p| p.contains("`login [")).unwrap_or(&help).to_string();
                println!("==== {lang:?} help (the account section)\n{account}\n");
            });
            settle().await;
            for c in slack.calls() {
                if let Some(text) = c.strip_prefix(&format!("post {ch} {root} ")) {
                    println!("---- {lang:?}\n{text}\n");
                }
                if let Some(rest) = c.strip_prefix(&format!("post_blocks {ch} {root} "))
                    && let Some(i) = rest.rfind(" [{")
                {
                    println!("BLOCKS {lang:?} {}", serde_json::json!({"text": &rest[..i], "blocks": serde_json::from_str::<serde_json::Value>(&rest[i + 1..]).unwrap()}));
                }
            }
        }
    }

    #[test]
    fn a_full_limit_says_which_and_when_it_comes_back() {
        crate::clock::set_owner_zone("Asia/Tokyo");
        let now = 1_796_518_440_000u64; // 2026-12-06T01:34:00Z
        let rows = vec![
            crate::agent::UsageRow { label: "Current session".into(), pct: "0".into(), reset: "".into() },
            crate::agent::UsageRow { label: "Current week (all models)".into(), pct: "100".into(), reset: "Dec 8, 6am (UTC)".into() },
        ];
        let ja = crate::i18n::with(crate::i18n::Lang::Ja, || crate::bridge::accounts::usage_line(&rows, now));
        assert_eq!(ja, "1週間の上限に達しています。戻るのは 12/8 15:00 JST です");
        // Claude Code names it `2:59pm`: shown as the next 5 minutes, like the other notices
        let rows = vec![crate::agent::UsageRow { label: "Current week (all models)".into(), pct: "100".into(), reset: "Dec 8, 5:59am (UTC)".into() }];
        let ja = crate::i18n::with(crate::i18n::Lang::Ja, || crate::bridge::accounts::usage_line(&rows, now));
        assert_eq!(ja, "1週間の上限に達しています。戻るのは 12/8 15:00 JST です");
    }

    #[tokio::test]
    async fn signing_in_again_keeps_the_owner() {
        let (d, _slack, _agent, _clock) = flow_deps("login-keeps-owner");
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_cmd_fx(CmdFx::LoginFinished { channel: "C1".into(), seat: "000001".into(), bound: Some("U_SOMEONE".into()) })
            .await;
        assert_eq!(b.access.owner, "U_OWNER");
    }

    /// **Signing in lifts the usage-limit gate.** The gate belongs to the account that hit it; the
    /// usual way out is `logout` + `login` with another account, and the gate stayed up until the old
    /// account's reset, refusing every message with the limit notice (seen 2026-11-30). If the new
    /// account is at its limit too, the next refused turn or `/usage` check raises it again.
    #[tokio::test]
    async fn signing_in_lifts_the_usage_limit_gate() {
        let (d, _slack, _agent, clock) = flow_deps("login-lifts-limit");
        let (mut b, _fx) = Bridge::for_test(d);
        b.limited_until_ms = crate::clock::Clock::now_ms(clock.as_ref()) + 3_600_000;
        b.on_cmd_fx(CmdFx::LoginFinished { channel: "C1".into(), seat: "000001".into(), bound: None }).await;
        assert_ne!(b.limited_until_ms, 0, "a failed sign-in changes nothing");
        b.on_cmd_fx(CmdFx::LoginFinished { channel: "C1".into(), seat: "000001".into(), bound: Some("U_OWNER".into()) })
            .await;
        assert_eq!(b.limited_until_ms, 0);
    }

    /// Each machine checks its own Claude Code sign-in at start and every 12 hours, and says so
    /// once in the notice channel when it finds it signed out. Seen: a machine signed out for
    /// days while its gateway (and so its owner) was fine.
    #[tokio::test]
    async fn a_signed_out_machine_is_announced_once_until_it_signs_in_again() {
        const HOURS_12: u64 = 12 * 60 * 60 * 1000;
        let (d, slack, agent, clock) = flow_deps("sign-in-watch");
        let (mut b, _fx) = Bridge::for_test(d);
        let said = |slack: &FakeChat| slack.calls().iter().filter(|c| c.contains("is signed out")).count();
        let set = |v: Option<bool>| *agent.signed_in.lock().unwrap() = Some(v);

        set(Some(false));
        b.sign_in_tick().await; // the first check runs at start
        settle().await;
        assert_eq!(said(&slack), 1, "{:?}", slack.calls());
        assert!(slack.calls().iter().any(|c| c.contains("*test-machine*")), "names the machine");

        clock.advance(60 * 60 * 1000);
        b.sign_in_tick().await; // not due yet
        clock.advance(HOURS_12);
        b.sign_in_tick().await; // due, still signed out: no second notice
        settle().await;
        assert_eq!(said(&slack), 1);

        set(Some(true));
        clock.advance(HOURS_12);
        b.sign_in_tick().await; // signed in again: nothing to say
        set(None);
        clock.advance(HOURS_12);
        b.sign_in_tick().await; // couldn't tell: nothing changes
        settle().await;
        assert_eq!(said(&slack), 1);

        set(Some(false));
        clock.advance(HOURS_12);
        b.sign_in_tick().await; // signed out again: say it again
        settle().await;
        assert_eq!(said(&slack), 2);
    }

    /// With an owner set, `login` on a signed-out machine starts the sign-in; the code the owner
    /// pastes next in that channel must reach the sign-in, not the agent. (Seen 2026-09-18: the
    /// code went to the agent as a normal message and the sign-in never finished.)
    #[tokio::test]
    async fn the_code_pasted_after_login_goes_to_the_sign_in_when_an_owner_is_set() {
        let (d, _slack, agent, _clock) = flow_deps("login-code");
        *agent.signed_in.lock().unwrap() = Some(Some(false));
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_inbound(&channel_msg("1782000001.000100", "U_OWNER", "<@U_BOT> login")).await;
        let mut code = channel_msg("1782000002.000100", "U_OWNER", "abc-123_4567890defghij#xyz-890");
        code.thread_ts = Some("1782000001.000100".into());
        b.on_inbound(&code).await;
        settle().await;
        assert_eq!(*agent.submitted_codes.lock().unwrap(), ["abc-123_4567890defghij#xyz-890"]);
        assert!(
            !agent.delivered.lock().unwrap().iter().any(|(_, t)| t.contains("abc-123_4567890defghij#xyz-890")),
            "the code must not reach the agent"
        );
        assert!(agent.spawned.lock().unwrap().is_empty(), "no agent started for the code");
    }

    /// A `login` left open takes only its code: other messages in the channel start conversations,
    /// and a command in its own thread is still a command. (Seen 2026-12-28 on a real Claude Code:
    /// each later message was typed into the sign-in window and got no answer.)
    #[tokio::test]
    async fn a_sign_in_left_open_does_not_swallow_the_next_conversations() {
        let (d, slack, agent, _clock) = flow_deps("login-left-open");
        *agent.signed_in.lock().unwrap() = Some(Some(false));
        let (mut b, _fx) = Bridge::for_test(d);
        choose_account(&mut b, "eu");
        b.on_inbound(&channel_msg("1782000001.000100", "U_OWNER", "<@U_BOT> login eu")).await;
        settle().await;
        assert!(b.sign_in.awaiting_code("C1"));
        b.on_inbound(&channel_msg("1782000002.000100", "U_OWNER", "<@U_BOT> fix the tests")).await;
        settle().await;
        assert!(agent.submitted_codes.lock().unwrap().is_empty(), "{:?}", agent.submitted_codes);
        let spawned: Vec<_> = agent.spawned.lock().unwrap().iter().map(|s| s.config_dir.clone()).collect();
        assert_eq!(spawned, [None], "it runs on default");
        assert!(slack.calls().iter().any(|c| c.contains("`account default`")), "and says so: {:?}", slack.calls());
        // The code still gets through, wherever it is pasted
        b.on_inbound(&channel_msg("1782000003.000100", "U_OWNER", "abc-123_4567890defghij#xyz-890")).await;
        settle().await;
        assert_eq!(*agent.submitted_codes.lock().unwrap(), ["abc-123_4567890defghij#xyz-890"]);
    }

    /// Sign-ins in two channels run side by side: one left open does not refuse the other, and each
    /// code goes to the account its own channel is signing in to. (Seen 2026-12-28: a `login` left
    /// open refused every other channel until agentgw restarted, with "wait a moment".)
    #[tokio::test]
    async fn sign_ins_in_two_channels_do_not_meet() {
        let (d, slack, agent, _clock) = flow_deps("login-two-channels");
        *agent.signed_in.lock().unwrap() = Some(Some(false));
        let (mut b, mut fx) = Bridge::for_test(d);
        let at = |channel: &str, ts: &str, text: &str| {
            let mut m = channel_msg(ts, "U_OWNER", text);
            m.channel = channel.into();
            m
        };
        b.on_inbound(&at("C1", "1782000001.000100", "<@U_BOT> login eu")).await;
        b.on_inbound(&at("C2", "1782000002.000100", "<@U_BOT> login jp")).await;
        settle().await;
        assert_eq!(agent.logins.lock().unwrap().len(), 2, "{:?}", slack.calls());
        let code = |n: &str| format!("abc-123_4567890defghij#{n}");
        b.on_inbound(&at("C1", "1782000003.000100", &code("eu"))).await;
        while b.sign_in.awaiting_code("C1") {
            let f = tokio::time::timeout(std::time::Duration::from_secs(5), fx.recv()).await.expect("the sign-in ends");
            b.on_cmd_fx(f.unwrap()).await;
        }
        assert!(!b.sign_in.awaiting_code("C1") && b.sign_in.awaiting_code("C2"), "the other goes on");
        b.on_inbound(&at("C2", "1782000004.000100", &code("jp"))).await;
        settle().await;
        let took = agent.codes_by_folder.lock().unwrap().clone();
        for ((folder, c), name) in took.iter().zip(["eu", "jp"]) {
            assert!(folder.as_deref().unwrap().ends_with(&format!("-{name}")) && *c == code(name), "{took:?}");
        }
        assert_eq!(took.len(), 2);
    }

    /// Two channels signing in to one account: when the first is in, the other is stopped and told,
    /// so its code cannot sign the account over. A sign-in to another account goes on.
    #[tokio::test]
    async fn a_finished_sign_in_stops_the_other_ones_to_the_same_account() {
        let (d, slack, agent, _clock) = flow_deps("login-same-account");
        *agent.signed_in.lock().unwrap() = Some(Some(false));
        let (mut b, _fx) = Bridge::for_test(d);
        for (channel, ts, name) in [("C1", "1782000001.000100", "eu"), ("C2", "1782000002.000100", "eu"), ("C3", "1782000003.000100", "jp")] {
            let mut m = channel_msg(ts, "U_OWNER", &format!("<@U_BOT> login {name}"));
            m.channel = channel.into();
            b.on_inbound(&m).await;
            settle().await;
        }
        b.on_cmd_fx(CmdFx::LoginFinished { channel: "C1".into(), seat: "000001".into(), bound: Some("U_OWNER".into()) }).await;
        settle().await;
        assert!(!b.sign_in.awaiting_code("C2") && b.sign_in.awaiting_code("C3"));
        assert_eq!(agent.logins.lock().unwrap().keys().collect::<Vec<_>>(), ["000003"]);
        let told: Vec<_> = slack.calls().into_iter().filter(|c| c.contains("from another channel")).collect();
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].starts_with("post C2 1782000002.000100 `eu`"), "{told:?}");
    }

    /// A new `login` in the same channel takes the place of the one open there. That one's thread is
    /// told, its window closes, and its end does not end the new one.
    #[tokio::test]
    async fn a_new_login_in_the_channel_replaces_the_open_one_and_says_so() {
        let (d, slack, agent, _clock) = flow_deps("login-replaced");
        *agent.signed_in.lock().unwrap() = Some(Some(false));
        let (mut b, _fx) = Bridge::for_test(d);
        b.on_inbound(&channel_msg("1782000001.000100", "U_OWNER", "<@U_BOT> login eu")).await;
        settle().await;
        b.on_inbound(&channel_msg("1782000002.000100", "U_OWNER", "<@U_BOT> login jp")).await;
        settle().await;
        let told = super::command::agent::login_replaced_text(Some("eu"));
        assert!(slack.calls().contains(&format!("post C1 1782000001.000100 {told}")), "{:?}", slack.calls());
        assert_eq!(agent.logins.lock().unwrap().len(), 1);
        b.on_cmd_fx(CmdFx::LoginFinished { channel: "C1".into(), seat: "000001".into(), bound: None }).await;
        assert!(b.sign_in.awaiting_code("C1"), "the new one is still waiting for its code");
        b.on_inbound(&channel_msg("1782000003.000100", "U_OWNER", "abc-123_4567890defghij#xyz-890")).await;
        settle().await;
        assert!(agent.codes_by_folder.lock().unwrap()[0].0.as_deref().unwrap().ends_with("-jp"));
    }

    fn choose_account(b: &mut Bridge, name: &str) {
        b.accounts.map.insert("C1".into(), serde_json::json!({"name": name}));
    }

    /// The missing-account notice comes once per channel and account, also over a restart, and again
    /// only after the account had been signed in here.
    #[tokio::test]
    async fn a_restart_does_not_repeat_the_missing_account_notice() {
        let (d, _slack, _agent, _clock) = flow_deps("missing-told");
        let dir = d.dir.path().to_path_buf();
        let (mut b, _fx) = Bridge::for_test(d);
        choose_account(&mut b, "eu");
        assert!(b.first_time_missing("C1", "eu"));
        assert!(b.first_time_missing("C2", "eu") && b.first_time_missing("C1", "jp"));
        let (mut d, slack, _agent, _clock) = flow_deps("missing-told-2");
        d.dir = crate::state_dir::StateDir::at(dir);
        let (mut b, _fx) = Bridge::for_test(d);
        choose_account(&mut b, "eu");
        let key = ThreadKey::new("C1", ROOT);
        assert_eq!(b.new_conversation_account(&key, "C1"), Ok(("default".into(), None)));
        settle().await;
        assert!(slack.calls().is_empty(), "told again: {:?}", slack.calls());
        b.on_account_signed_in("eu", true, String::new());
        b.new_conversation_account(&key, "C1").unwrap();
        settle().await;
        assert_eq!(slack.calls().len(), 1, "{:?}", slack.calls());
        assert!(!b.first_time_missing("C1", "jp"), "the other account is still told");
    }

    /// A `logout` that failed says so, and nothing is stopped or marked signed out.
    #[tokio::test]
    async fn a_logout_that_failed_does_not_say_signed_out() {
        let (d, slack, agent, _clock) = flow_deps("logout-fails");
        *agent.logout_fails.lock().unwrap() = Some("program not found".into());
        let dir = crate::accounts::folder(d.dir.path(), "U_OWNER", "eu");
        std::fs::create_dir_all(&dir).unwrap();
        crate::accounts::mark_signed_in(&dir);
        let (mut b, mut fx) = Bridge::for_test(d);
        b.on_inbound(&channel_msg("1782000001.000100", "U_OWNER", "<@U_BOT> logout eu")).await;
        settle().await;
        assert!(crate::accounts::holds_sign_in(&dir) && !b.accounts.signed_out.contains("eu"));
        let said = |s: &str| slack.calls().iter().any(|c| c.contains(s));
        assert!(said("Couldn't sign `eu` out") && said("program not found") && said("auth logout"), "{:?}", slack.calls());
        // The machine's own sign-in answers the same way
        b.on_inbound(&channel_msg("1782000002.000100", "U_OWNER", "<@U_BOT> logout")).await;
        settle().await;
        while let Ok(f) = fx.try_recv() {
            b.on_cmd_fx(f).await;
        }
        settle().await;
        assert!(said("Couldn't sign Claude Code out") && said("`logout default`"), "{:?}", slack.calls());
        assert!(!said("Signed "), "{:?}", slack.calls());
        // The command failed, but nothing is signed in any more: that is signed out
        agent.signed_out_dirs.lock().unwrap().push(Some(dir.to_string_lossy().into_owned()));
        b.on_inbound(&channel_msg("1782000003.000100", "U_OWNER", "<@U_BOT> logout eu")).await;
        settle().await;
        assert!(said("Signed `eu` out"), "{:?}", slack.calls());
    }

    /// **Not a test of behaviour: a measurement.** Runs the start-up work on a copy of a real state
    /// directory and prints how long each step took. Ignored unless `AGENTGW_STARTUP_PROBE_DIR` names
    /// the copy; point `AGENTGW_TMUX_BIN` at a tmux of its own server first, so no window of a running
    /// agentgw is looked at. Chat is the fake one: nothing is posted.
    #[tokio::test]
    #[ignore]
    async fn start_up_times_on_a_copy_of_a_real_state_dir() {
        let Ok(dir) = std::env::var("AGENTGW_STARTUP_PROBE_DIR") else { return };
        assert!(
            std::env::var("AGENTGW_TMUX_BIN").is_ok_and(|b| !b.is_empty()),
            "AGENTGW_TMUX_BIN must point at a tmux of its own server"
        );
        let deps = Deps {
            slack: Arc::new(FakeChat::default()),
            agent: Arc::new(crate::agent::claude::Claude::real()),
            clock: Arc::new(crate::clock::SystemClock),
            dir: crate::state_dir::StateDir::at(dir),
        };
        let started = std::time::Instant::now();
        let (mut b, _cmd_rx) = Bridge::for_test(deps);
        println!("load: {}ms", started.elapsed().as_millis());
        let (before, stale) = b.start_up_before_posts().await;
        println!("before posts: {before}");
        let started = std::time::Instant::now();
        b.start_up_after_posts(stale).await.unwrap();
        println!("after posts: {}ms", started.elapsed().as_millis());
    }
}
