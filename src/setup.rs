//! Setup: everything that prepares a machine before `serve` runs — `install` / `uninstall`
//! (the role question, Slack tokens, the service definition), `link` (a connection string into
//! `.env`), and `add-machine` (install and connect another machine from the gateway).

pub mod add_machine;
pub mod slack;
pub mod ssh;
pub mod terminal;
pub mod todos;
pub mod update;

use crate::bridge::gateway::link;
use crate::state_dir::{StateDir, set_env_keys};
use crate::service::{Action, JobSpec, Service};
use std::io::Write;
use std::path::Path;

/// A bot/app token pair.
pub struct Tokens {
    pub bot: String,
    pub app: String,
}

impl Tokens {
    /// Writes the tokens into `.env` **by replacing**. If appended instead, `load_env` reads last-wins,
    /// so an old token you thought you removed keeps living. Values are written bare — the reader
    /// (bridge::state::parse_env) strips quotes, and the stripped value is what counts, so don't add them.
    pub fn apply_to_env(&self, env_text: &str) -> String {
        let mut out: Vec<String> = env_text
            .lines()
            .filter(|line| {
                let k = line.trim_start();
                !k.starts_with("SLACK_BOT_TOKEN=") && !k.starts_with("SLACK_APP_TOKEN=")
            })
            .map(str::to_string)
            .collect();
        while out.last().is_some_and(|l| l.trim().is_empty()) {
            out.pop();
        }
        out.push(format!("SLACK_BOT_TOKEN={}", self.bot));
        out.push(format!("SLACK_APP_TOKEN={}", self.app));
        out.push(String::new()); // one trailing newline
        out.join("\n")
    }
}

/// The Slack app settings (manifest) agentgw needs, and a creation link carrying them.
///
/// `slack-app-manifest.json` at the repo root is the single source of truth. The README's
/// one-click link is built from the same file (a test fails if they drift).
pub struct SlackApp;

impl SlackApp {
    pub const MANIFEST: &'static str = include_str!("../slack-app-manifest.json");

    /// `https://api.slack.com/apps?new_app=1&manifest_json=…` — opening it shows Slack's "create from
    /// a manifest" screen with these settings already filled in.
    pub fn create_url() -> String {
        // Strip whitespace and newlines before encoding (to keep the URL short)
        let compact = serde_json::from_str::<serde_json::Value>(Self::MANIFEST)
            .map(|v| v.to_string())
            .unwrap_or_default();
        format!(
            "https://api.slack.com/apps?new_app=1&manifest_json={}",
            percent_encoding::utf8_percent_encode(&compact, percent_encoding::NON_ALPHANUMERIC)
        )
    }

    /// Opens it in a browser if possible, and says so. If not (over ssh, where a Mac would open it on its
    /// own screen; Linux without a display), does nothing — the URL has already been printed.
    fn open_in_browser(url: &str) {
        if std::env::var_os("SSH_CONNECTION").is_some_and(|v| !v.is_empty()) {
            return;
        }
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else if std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some() {
            "xdg-open"
        } else {
            return;
        };
        let opened = std::process::Command::new(opener)
            .arg(url)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        if opened.is_ok() {
            println!("{}", crate::t!("  (Opening the link in your browser now.)", "  (このリンクを、今ブラウザで開いています)"));
        }
    }
}

/// Reads one line from the terminal. Over a pipe (non-interactive) it returns "", which the caller rejects.
pub(crate) fn prompt(question: &str) -> String {
    print!("{question}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    line.trim().to_string()
}

/// If `.env` doesn't say what this machine is, **ask the one role question** and write it.
/// If it already does, touch nothing (**no overwrite** — don't break a working setup as a
/// side effect of install).
///
/// Asking the role here is the point. A machine holds no Slack tokens (it can't — a direct
/// connection and going through the gateway can't both be on), so asking only for tokens would
/// leave a machine unable to get through install.
fn ensure_config(state_dir: &StateDir) -> Result<(), String> {
    use std::io::IsTerminal;
    let env_file = state_dir.join(".env");
    let parsed = state_dir.load_env().unwrap_or_default();
    let has = |k: &str| {
        parsed
            .iter()
            .any(|(kk, v): &(String, String)| kk == k && !v.is_empty())
    };
    if has("SLACK_BOT_TOKEN") && has("SLACK_APP_TOKEN") {
        // Saved tokens that Slack no longer takes: running the installer again is how to put in new ones
        let of = |k: &str| parsed.iter().find(|(kk, _)| kk == k).map(|(_, v)| v.clone()).unwrap_or_default();
        if std::io::stdin().is_terminal() {
            let refused = match (slack::Bot::check(&of("SLACK_BOT_TOKEN")), slack::check_app_token(&of("SLACK_APP_TOKEN"))) {
                (Err(t @ slack::Trouble::Refused(_)), _) => Some(slack::bot_advice(&t)),
                (_, Err(t @ slack::Trouble::Refused(_))) => Some(slack::app_advice(&t)),
                _ => None,
            };
            if let Some(why) = refused {
                println!("{}", crate::t!(
                    "✗ The Slack tokens saved on this machine don't work. Let's enter them again.\n  {why}",
                    "✗ このマシンに保存してある Slack のトークンが使えません。入れ直してください。\n  {why}"
                ));
                return ask_parent(state_dir, None);
            }
        }
        println!(
            "{}",
            crate::t!(
                "This machine is already set up as the gateway. Leaving .env as it is.\n  \
                 Settings: {}",
                "このマシンはゲートウェイとして設定済みです。.env は書き換えません。\n  \
                 設定ファイル: {}",
                env_file.display()
            )
        );
        return Ok(());
    }
    // A machine goes through a gateway and holds no Slack tokens of its own
    if parsed.iter().any(|(k, v): &(String, String)| {
        k == "AGENTGW_BRIDGE_ROLE" && v.trim().eq_ignore_ascii_case("machine")
    }) {
        println!(
            "{}",
            crate::t!(
                "This machine is already connected to a gateway. Leaving .env as it is.\n  \
                 Settings: {}",
                "このマシンはゲートウェイにつながる設定済みです。.env は書き換えません。\n  \
                 設定ファイル: {}",
                env_file.display()
            )
        );
        return Ok(());
    }
    if !std::io::stdin().is_terminal() {
        return Err(crate::t!(
            "There's no terminal to ask which role this machine plays. For the gateway, put \
             SLACK_BOT_TOKEN= and SLACK_APP_TOKEN= in {} and run install again; for any other \
             machine, run `agentgw add-machine` on the gateway instead.",
            "端末が無いので、このマシンの役割を訊けません。ゲートウェイにするなら {} に \
             SLACK_BOT_TOKEN= と SLACK_APP_TOKEN= を書いて install し直してください。\
             ほかのマシンは、ゲートウェイで `agentgw add-machine` を実行して加えます。",
            env_file.display()
        ));
    }
    // Stopped after the first token last time: go on from there
    if let Some((_, bot)) = parsed.iter().find(|(k, v)| k == "SLACK_BOT_TOKEN" && !v.is_empty())
        && let Ok(who) = slack::Bot::check(bot)
    {
        let (name, team) = (&who.name, &who.team);
        println!("{}", crate::t!(
            "\nGoing on from last time: the bot token of @{name} in {team} is saved. The next token comes now.\n  \
             (The app's page: https://api.slack.com/apps)",
            "\n前回の続きです。{team} の @{name} のボットのトークンは保存してあります。次のトークンに進みます。\n  \
             (アプリのページ: https://api.slack.com/apps)"
        ));
        return ask_parent(state_dir, Some((bot.clone(), who)));
    }
    println!(
        "{}",
        crate::t!(
            "\nWhat role does this machine play?\n  \
             1) Gateway — connects to Slack. Choose this for your first machine\n  \
             2) Machine — an extra one, for a gateway that already runs elsewhere",
            "\nこのマシンの役割を選んでください。\n  \
             1) ゲートウェイ — Slack につなぐ。最初の1台はこちら\n  \
             2) マシン — 2台目から。別のマシンで動いているゲートウェイにつなぐ"
        )
    );
    loop {
        match prompt(&crate::t!("Type 1 or 2 (Enter = 1): ", "1 か 2 を入力してください(Enter だけなら 1): ")).as_str() {
            "1" | "" => return ask_parent(state_dir, None),
            "2" => return ask_child(state_dir),
            other => println!("{}", crate::t!("✗ {other:?} is neither 1 nor 2.", "✗ {other:?} は 1 でも 2 でもありません。")),
        }
    }
}

/// Set up as a machine — one connection string from the gateway, and this machine's name.
fn ask_child(state_dir: &StateDir) -> Result<(), String> {
    let raw = prompt(&crate::t!(
        "  Connection string from the gateway (SCLINK1-…): ",
        "  ゲートウェイから受け取った接続文字列 (SCLINK1-…): "
    ));
    let conn = crate::bridge::gateway::link::decode_connection(&raw)?;
    // Never pick the name automatically (machines with the same name steal each other's Slack messages)
    let name = prompt_bridge_id()
        .ok_or_else(|| {
            crate::t!(
                "This machine needs a name (it's what `pwd <name>:<path>` points at)",
                "このマシンの名前が要ります(`pwd <名前>:<パス>` の指名先)"
            )
        })?;
    let env_file = state_dir.join(".env");
    let before = std::fs::read_to_string(&env_file).unwrap_or_default();
    let after = apply_connection(&before, &conn, &name);
    std::fs::create_dir_all(state_dir.path())
        .map_err(|e| format!("{}: {e}", state_dir.path().display()))?;
    crate::state_dir::write_atomic_mode(&env_file, &after, Some(0o600))
        .map_err(|e| format!("{}: {e}", env_file.display()))?;
    remember_gateway(state_dir, &conn);
    println!(
        "{}",
        crate::t!(
            "Saved as machine \"{name}\": {} (chmod 600)",
            "マシン「{name}」として保存しました: {} (chmod 600)",
            env_file.display()
        )
    );
    Ok(())
}

/// Set up as the gateway: the Slack app and its tokens, each checked with Slack as it is pasted.
fn ask_parent(state_dir: &StateDir, saved: Option<(String, slack::Bot)>) -> Result<(), String> {
    let env_file = state_dir.join(".env");
    let (bot, who) = match saved {
        Some(s) => s,
        None => {
            let got = ask_bot()?;
            // Kept at once: whoever stops here goes on from the next step
            save_tokens(state_dir, &got.0, "")?;
            got
        }
    };
    todos::ask_in_setup(state_dir, &who)?;
    println!(
        "{}",
        crate::t!(
            "\nStep 4 of 5: The app token\n  \
             In the menu on the left: Basic Information → scroll to \"App-Level Tokens\" → Generate Token and Scopes.\n  \
             Type any name → Add Scope → connections:write → Generate. Copy the token. It starts with xapp-",
            "\n手順 4/5: アプリのトークン\n  \
             左のメニューで、Basic Information → 下の方の「App-Level Tokens」→ Generate Token and Scopes。\n  \
             好きな名前を入れる → Add Scope → connections:write → Generate。出てきたトークンをコピーします。xapp- で始まります。"
        )
    );
    let (app, _) = ask_token(Ask::App(who.app_id))?;
    save_tokens(state_dir, &bot, &app)?;
    println!(
        "{}",
        crate::t!(
            "\n✓ Saved the tokens: {} (only you can read it)\n  agentgw starts next. After that, step 5 is shown here.",
            "\n✓ トークンを保存しました: {}(自分だけが読めます)\n  次に agentgw が動き始めます。その後、手順 5 をここに出します。",
            env_file.display()
        )
    );
    write_role(state_dir, "gateway");
    Ok(())
}

/// Steps 1 and 2: the app, and its bot token.
fn ask_bot() -> Result<(String, slack::Bot), String> {
    // **For people without an app yet, open a creation screen with the settings filled in.** Picking
    // the scopes, events, Socket Mode and Interactivity by hand means one miss and it silently doesn't work
    // (forget Interactivity and buttons never arrive; forget the DM tab and login is impossible)
    let url = SlackApp::create_url();
    println!(
        "{}",
        crate::t!(
            "\nStep 1 of 5: Create the Slack app\n  \
             Created it already? Open it at https://api.slack.com/apps and go on with step 2.\n\n  \
             If not, open this link in a browser where you are signed in to Slack (any computer will do):\n\n{url}\n\n  \
             The link is long. The same link is behind \"Create the Slack app\" on this page:\n  \
             https://github.com/takashito/agentgw#quick-start\n\n  \
             On that page: choose your workspace → Next → Create. Every setting is already filled in.",
            "\n手順 1/5: Slack アプリを作る\n  \
             もう作ってある時は、https://api.slack.com/apps でそのアプリを開いて、手順 2 に進んでください。\n\n  \
             まだの時は、Slack にサインインしているブラウザで、次のリンクを開いてください(どのパソコンでも構いません):\n\n{url}\n\n  \
             長いリンクなので、開きにくい時は、このページの「Slack アプリを作る」を押しても同じです:\n  \
             https://github.com/takashito/agentgw/blob/main/README.ja.md#クイックスタート\n\n  \
             開いたら: ワークスペースを選ぶ → Next → Create。設定は全部入っています。"
        )
    );
    SlackApp::open_in_browser(&url);
    println!(
        "{}",
        crate::t!(
            "\nStep 2 of 5: The bot token\n  \
             On the app's page, in the menu on the left: OAuth & Permissions → Install to <your workspace> → Allow.\n  \
             Then copy \"Bot User OAuth Token\". It starts with xoxb-",
            "\n手順 2/5: ボットのトークン\n  \
             アプリのページの左のメニューで、OAuth & Permissions → Install to <ワークスペース名> → 許可する(Allow)。\n  \
             出てきた「Bot User OAuth Token」をコピーします。xoxb- で始まります。"
        )
    );
    ask_token(Ask::Bot)
}

/// Both tokens into `.env`, with the language of this installation. An empty `app`: not known yet.
fn save_tokens(state_dir: &StateDir, bot: &str, app: &str) -> Result<(), String> {
    let env_file = state_dir.join(".env");
    std::fs::create_dir_all(state_dir.path())
        .map_err(|e| format!("{}: {e}", state_dir.path().display()))?;
    let text = std::fs::read_to_string(&env_file).unwrap_or_default();
    // **Owner-only from the moment it is created.** Writing it first and chmod-ing after leaves a window in
    // which both Slack tokens are world-readable
    crate::state_dir::write_atomic_mode(&env_file, &Tokens { bot: bot.into(), app: app.into() }.apply_to_env(&text), Some(0o600))
        .map_err(|e| format!("{}: {e}", env_file.display()))?;
    write_lang(state_dir);
    Ok(())
}

/// Which token is asked for.
enum Ask {
    Bot,
    /// With the app the bot token belongs to (empty: unknown).
    App(String),
}

/// Asks for one token until Slack accepts it. A machine that can't reach Slack is told so and goes on:
/// the token may be fine, and the service will say when it isn't.
fn ask_token(ask: Ask) -> Result<(String, slack::Bot), String> {
    loop {
        let question = match ask {
            Ask::Bot => crate::t!("  Paste the bot token (it is not shown): ", "  ボットのトークンを貼ってください(画面には出ません): "),
            Ask::App(_) => crate::t!("  Paste the app token (it is not shown): ", "  アプリのトークンを貼ってください(画面には出ません): "),
        };
        let Some(token) = terminal::hidden_line(&question) else {
            return Err(crate::t!(
                "Stopped: no token was entered. Run the installer again when you have it.",
                "中止しました(トークンが入力されませんでした)。用意ができたら、もう一度インストールのコマンドを実行してください。"
            ));
        };
        if token.is_empty() {
            println!("{}", crate::t!("  ✗ Nothing arrived. Paste the token, then press Enter.", "  ✗ 何も入りませんでした。トークンを貼ってから、Enter を押してください。"));
            continue;
        }
        if let Err(why) = right_kind(&ask, &token) {
            println!("  ✗ {why}");
            continue;
        }
        println!("{}", crate::t!("  Checking with Slack…", "  Slack に確かめています…"));
        let checked = match &ask {
            Ask::Bot => slack::Bot::check(&token).map_err(|t| (slack::bot_advice(&t), t)),
            Ask::App(_) => slack::check_app_token(&token).map(|()| slack::Bot::default()).map_err(|t| (slack::app_advice(&t), t)),
        };
        match checked {
            Ok(bot) => {
                let (name, team) = (&bot.name, &bot.team);
                match &ask {
                    Ask::Bot => println!("{}", crate::t!("  ✓ This is the bot @{name} in the workspace {team}.", "  ✓ ワークスペース {team} のボット @{name} です。")),
                    Ask::App(_) => println!("{}", crate::t!("  ✓ This token can connect to Slack.", "  ✓ このトークンで Slack につながります。")),
                }
                if !bot.missing.is_empty() {
                    let missing = bot.missing.join(", ");
                    println!("{}", crate::t!(
                        "  ! The app lacks these permissions, so some features won't work: {missing}\n    \
                         Add them under OAuth & Permissions → Bot Token Scopes, then press Reinstall.",
                        "  ! アプリに次の権限が無いので、一部の機能が動きません: {missing}\n    \
                         OAuth & Permissions → Bot Token Scopes で足して、Reinstall を押してください。"
                    ));
                }
                return Ok((token, bot));
            }
            Err((why, slack::Trouble::Unreachable(_))) => {
                println!("  ! {why}\n{}", crate::t!("    Going on without the check.", "    確かめずに続けます。"));
                return Ok((token, slack::Bot::default()));
            }
            Err((why, slack::Trouble::Refused(_))) => println!("  ✗ {why}"),
        }
    }
}

/// What can be told from the token alone: the wrong one of the two, or another app's.
fn right_kind(ask: &Ask, token: &str) -> Result<(), String> {
    match ask {
        Ask::Bot if token.starts_with("xoxb-") => Ok(()),
        Ask::Bot if token.starts_with("xapp-") => Err(crate::t!(
            "That is the app token (xapp-); it comes in a later step. This one starts with xoxb-",
            "それはアプリのトークン(xapp-)で、後の手順で使います。ここで要るのは xoxb- で始まる方です。"
        )),
        Ask::Bot if token.starts_with("xoxp-") => Err(crate::t!(
            "That is the user token (xoxp-); it comes in the next step. This one is \"Bot User OAuth Token\" and starts with xoxb-",
            "それはユーザーのトークン(xoxp-)で、次の手順で使います。ここで要るのは「Bot User OAuth Token」で、xoxb- で始まります。"
        )),
        Ask::Bot => Err(crate::t!(
            "That is not a bot token. It starts with xoxb- and is under OAuth & Permissions, after you install the app.",
            "ボットのトークンではありません。xoxb- で始まり、アプリをインストールした後に OAuth & Permissions に出ます。"
        )),
        Ask::App(_) if token.starts_with("xoxb-") => Err(crate::t!(
            "That is the bot token again (xoxb-). This one starts with xapp-",
            "それはさっきのボットのトークン(xoxb-)です。ここで要るのは xapp- で始まる方です。"
        )),
        Ask::App(_) if !token.starts_with("xapp-") => Err(crate::t!(
            "That is not an app token. It starts with xapp- and is under Basic Information → App-Level Tokens.",
            "アプリのトークンではありません。xapp- で始まり、Basic Information → App-Level Tokens で作ります。"
        )),
        Ask::App(app) => match slack::app_of(token) {
            Some(theirs) if !app.is_empty() && theirs != app => Err(crate::t!(
                "The two tokens are from different Slack apps ({app} and {theirs}). Take this one from the same app as the bot token.",
                "2つのトークンが、別々の Slack アプリの物です({app} と {theirs})。ボットのトークンと同じアプリから取ってください。"
            )),
            _ => Ok(()),
        },
    }
}

/// What the installer ends with, on a gateway: how to finish in Slack. When a person is at the terminal
/// it waits for them to finish there, says so, and that the user token is theirs ([`todos`]).
pub async fn next_steps(state_dir: &StateDir) -> i32 {
    use std::io::IsTerminal;
    let owner = || crate::bridge::state::Access::load(state_dir).owner;
    let env = state_dir.load_env().unwrap_or_default();
    let of = |key: &str| env.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()).unwrap_or_default();
    let bot_token = of("SLACK_BOT_TOKEN");
    let machine = of("AGENTGW_BRIDGE_ROLE").trim().eq_ignore_ascii_case("machine");
    if !machine && (bot_token.is_empty() || of("SLACK_APP_TOKEN").is_empty()) {
        eprintln!("{}", crate::t!(
            "The setup on this machine isn't finished: the Slack tokens are still missing. Run the install command again to go on.",
            "このマシンの設定は、まだ途中です(Slack のトークンが入っていません)。インストールのコマンドをもう一度実行すると、続きができます。"
        ));
        return 1;
    }
    if machine {
        eprintln!("{}", crate::t!("This machine works for a gateway, so there is nothing to finish in Slack here. On the gateway, run the same command.", "このマシンはゲートウェイの下で動いているので、ここから Slack で行う設定はありません。ゲートウェイで、同じコマンドを実行してください。"));
        return 1;
    }
    let bot = slack::Bot::check(&bot_token).unwrap_or_default();
    let dm = match bot.dm_link() {
        Some(link) => crate::t!("Open a direct message with the bot @{}: {link}", "ボット @{} との DM を開く: {link}", bot.name),
        None => crate::t!(
            "In Slack, open a direct message with the bot (search for its name; it is under Apps).",
            "Slack で、ボットとの DM を開く(名前で検索すると「App」に出ます)。"
        ),
    };
    if !owner().is_empty() {
        println!("{}", crate::t!("✓ The setup is complete: the bot has its owner. Talk to it in Slack.\n  {dm}", "✓ 設定は済んでいます(Owner が決まっています)。Slack で話しかけてください。\n  {dm}"));
        return 0;
    }
    let code = match crate::owner_code::ensure(state_dir) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{}", crate::t!("Couldn't save the setup code: {e}", "セットアップコードを保存できません: {e}"));
            return 1;
        }
    };
    println!(
        "{}",
        crate::t!(
            "\nStep 5 of 5: Become the bot's owner, in Slack\n  \
             1. {dm}\n  \
             2. Send it this setup code:  {code}\n  \
             3. The bot answers with a link. Open it, sign in to Claude, and paste the code it shows\n     \
                into the same thread. (Also when Claude Code is signed in already: it ties the bot to you.)\n\n  \
             Whoever does this becomes the bot's owner, so don't show the setup code to others.",
            "\n手順 5/5: Slack で、ボットの Owner になる\n  \
             1. {dm}\n  \
             2. このセットアップコードを送る:  {code}\n  \
             3. ボットがリンクを返します。開いて Claude にサインインし、出てきたコードを同じスレッドに貼る。\n     \
                (Claude Code がサインイン済みでも、あなたのボットだと決めるために1回だけ行います)\n\n  \
             これをした人がボットの Owner になります。セットアップコードをほかの人に見せないでください。"
        )
    );
    if !std::io::stdin().is_terminal() {
        return 0;
    }
    let again = crate::cli::command("next-steps");
    println!("{}", crate::t!(
        "\nWaiting for you to finish in Slack… You can also press Ctrl-C: agentgw keeps running,\nand `{again}` shows this again.",
        "\nSlack で終わるのを待っています… Ctrl-C で閉じても、agentgw は動き続けます。\nこの案内は `{again}` でもう一度出せます。"
    ));
    while owner().is_empty() {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    println!("{}", crate::t!("\n✓ You are the bot's owner. The bot in Slack says what to try first.", "\n✓ Owner になりました。まず何を試すかは、Slack でボットが案内しています。"));
    todos::owner_is_known(state_dir);
    let add = crate::cli::command("add-machine user@host");
    println!("{}", crate::t!("\nDone. Later, to add another machine, run here: {add}", "\n終わりました。あとでほかのマシンを足す時は、ここで: {add}"));
    0
}

/// Installed with `AGENTGW_LANG=ja`: the later commands speak it too.
fn write_lang(state_dir: &StateDir) {
    let Ok(lang) = std::env::var("AGENTGW_LANG") else { return };
    let path = state_dir.join(".env");
    let before = std::fs::read_to_string(&path).unwrap_or_default();
    let after = crate::state_dir::set_env_keys(&before, &[("AGENTGW_LANG", lang)]);
    if let Err(e) = crate::state_dir::write_atomic_mode(&path, &after, Some(0o600)) {
        eprintln!("{}: {e}", path.display());
    }
}

/// Write down what this Bridge is. **The role is written, not guessed**: which keys happen to be
/// present used to decide it, so a half-finished `.env` read as a different role instead of as an
/// error. Where machines are accepted isn't written at all — that follows from their records.
fn write_role(state_dir: &StateDir, role: &str) {
    let path = state_dir.join(".env");
    let before = std::fs::read_to_string(&path).unwrap_or_default();
    let after = crate::state_dir::set_env_keys(&before, &[("AGENTGW_BRIDGE_ROLE", role.to_string())]);
    if let Err(e) = crate::state_dir::write_atomic_mode(&path, &after, Some(0o600)) {
        eprintln!("{}: {e}", path.display());
    }
}


pub fn uninstall(mac: bool, job: &Path) -> i32 {
    // Stop first, then remove the definition. bootout on a stopped service returns non-zero, but
    // what we want is "it is gone", so the exit code is ignored
    if mac {
        Service::run_ctl(
            "launchctl",
            &Action::Shutdown.launchctl_argv(Service::uid(), &Service::label(), ""),
        );
    } else {
        Service::run_ctl(
            "systemctl",
            &Action::systemctl_argv("disable", &Service::unit()),
        );
    }
    match std::fs::remove_file(job) {
        Ok(()) => println!("{}", crate::t!("Removed {}", "消しました: {}", job.display())),
        Err(e) => println!("{}", crate::t!("Nothing to remove ({}): {e}", "消すものがありません({}): {e}", job.display())),
    }
    if !mac {
        Service::run_ctl(
            "systemctl",
            &Action::systemctl_argv("daemon-reload", &Service::unit()),
        );
    }
    println!("{}", crate::t!("Your tokens and the state directory are left in place.", "トークンと状態ディレクトリはそのままです。"));
    0
}

/// Lets the user's services run while nobody is logged in. Where the user may not decide that for
/// themselves (most servers over ssh), it takes sudo: said first, because sudo may ask for a password.
fn keep_after_logout(user: &str) -> bool {
    use std::io::IsTerminal;
    use std::process::{Command, Stdio};
    let quiet = |program: &str, args: &[&str]| {
        Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    // Done already, by an earlier installation or by an administrator
    if !user.is_empty() && Path::new("/var/lib/systemd/linger").join(user).exists() {
        return true;
    }
    if quiet("loginctl", &["enable-linger", user]) || quiet("sudo", &["-n", "loginctl", "enable-linger", user]) {
        return true;
    }
    if !std::io::stdin().is_terminal() || !quiet("sudo", &["-V"]) {
        return false;
    }
    println!(
        "{}",
        crate::t!(
            "\nTo keep agentgw running after you log out, this machine needs one administrator command:\n  \
             sudo loginctl enable-linger {user}\n\
             sudo may ask for your password on this machine (not a Slack one).",
            "\nログアウトしても agentgw が動き続けるように、管理者のコマンドを1つ実行します:\n  \
             sudo loginctl enable-linger {user}\n\
             このマシンの、あなたのパスワードを訊かれることがあります(Slack の物ではありません)。"
        )
    );
    Command::new("sudo").args(["loginctl", "enable-linger", user]).status().is_ok_and(|s| s.success())
}

pub fn install(mac: bool, job: &Path, rest: &[String]) -> i32 {
    let state_dir = StateDir::resolve();
    if let Err(e) = ensure_config(&state_dir) {
        eprintln!("install: {e}");
        return 1;
    }
    let program = match std::env::current_exe() {
        Ok(p) => p.to_string_lossy().to_string(),
        Err(e) => {
            eprintln!("install: {}", crate::t!("couldn't find my own path: {e}", "自分の実行パスが引けません: {e}"));
            return 1;
        }
    };
    // The service's stdout/stderr also go **under logs/ in the state directory**. Putting them next to
    // the service definition (~/Library/LaunchAgents etc.) splits the places to look in two
    let log_dir = state_dir.join("logs").to_string_lossy().to_string();
    let _ = std::fs::create_dir_all(&log_dir);
    let spec = JobSpec {
        label: Service::label(),
        program,
        state_dir: state_dir.path().to_string_lossy().to_string(),
        path: std::env::var("PATH").unwrap_or_default(),
        home: Service::home().to_string_lossy().to_string(),
        log_dir,
    };
    let text = if mac {
        spec.launchd_plist()
    } else {
        spec.systemd_unit()
    };
    if let Err(e) = crate::state_dir::write_atomic_at(job, &text) {
        eprintln!("install: {}", crate::t!("couldn't write {}: {e}", "{} が書けません: {e}", job.display()));
        return 1;
    }
    // The line right after ".env is not rewritten". **Say which thing was written** — if both are
    // called "settings", it reads as writing right after saying we wouldn't
    println!("{}", crate::t!("✓ Set up the service that keeps agentgw running: {}", "✓ agentgw を動かし続けるサービスを用意しました: {}", job.display()));
    if mac {
        // **This definition only takes effect the next time it starts.** launchd holds on to the definition
        // from start time, so restart brings the old one back up. Explaining that every time is noisy
        // though — one line on how to apply it is enough.
        // If the caller restarts it right after, **don't say it** — the reader would type the same thing by hand
        if !rest.iter().any(|a| a == "--no-restart-hint") {
            println!("{}", crate::t!("  To apply it: agentgw shutdown && agentgw start", "  反映するには: agentgw shutdown && agentgw start"));
        }
    } else {
        Service::run_ctl(
            "systemctl",
            &Action::systemctl_argv("daemon-reload", &Service::unit()),
        );
        let mut enable = Action::systemctl_argv("enable", &Service::unit());
        enable.insert(1, "--quiet".into());
        Service::run_ctl("systemctl", &enable);
        // A --user service dies at logout. Headless use needs linger
        let user = std::env::var("USER").unwrap_or_default();
        if !keep_after_logout(&user) {
            println!(
                "{}",
                crate::t!(
                    "! For now, agentgw stops when you log out of this machine. To keep it running, have an\n  \
                     administrator run this once:  sudo loginctl enable-linger {user}",
                    "! 今のままだと、このマシンからログアウトすると agentgw が止まります。動かし続けるには、管理者が1回だけ\n  \
                     これを実行してください:  sudo loginctl enable-linger {user}"
                )
            );
        }
    }
    0
}

/// Writes what `.env` keeps of a connection string: **the role, the name and the key**. Where the
/// gateway is goes to access.json instead — `.env` keeps what has to be there before anything is
/// read, and the secrets, because it is the file with the tight mode.
///
/// Having someone write three values by hand is three chances to get one wrong, so everything comes
/// from one connection string. Commenting out `SLACK_APP_TOKEN` is part of it — this machine goes
/// through the gateway now, and two consumers of one Slack app split the messages between them.
pub fn apply_connection(env_text: &str, conn: &link::Invite, bridge_id: &str) -> String {
    // Close the direct connection. **Comment it out rather than delete it** — for the day you want it back
    let folded: Vec<String> = env_text
        .lines()
        .map(|line| match line.split_once('=').map(|(k, _)| k.trim()) {
            Some("SLACK_APP_TOKEN") => format!("# (machine mode) {line}"),
            _ => line.to_string(),
        })
        .collect();
    set_env_keys(
        &folded.join("\n"),
        &[
            ("AGENTGW_BRIDGE_ROLE", "machine".to_string()),
            ("AGENTGW_LINK_TOKEN", conn.api_token.clone()),
            ("AGENTGW_BRIDGE_ID", bridge_id.to_string()),
        ],
    )
}

/// The other half of a connection string: **where the gateway is**, written to access.json.
pub fn remember_gateway(dir: &StateDir, conn: &link::Invite) {
    let mut access = crate::bridge::state::Access::load(dir);
    let was = access.gateway.take().unwrap_or_default();
    access.gateway = Some(crate::bridge::state::Link {
        kind: link_kind(&conn.url).to_string(),
        link_url: conn.url.clone(),
        ..was
    });
    if let Err(e) = access.save(dir) {
        eprintln!("{}", crate::t!("Couldn't write access.json: {e}", "access.json が書けません: {e}"));
    }
}

/// Which kind of route a dial URL describes. **Loopback means the ssh tunnel** — nothing else asks a
/// machine to dial itself.
pub fn link_kind(url: &str) -> &'static str {
    use crate::bridge::state::Link;
    let host = url
        .split_once("://")
        .map(|(_, rest)| rest.split('/').next().unwrap_or(rest))
        .map(|hp| hp.rsplit_once(':').map(|(h, _)| h).unwrap_or(hp))
        .unwrap_or_default();
    if host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback()) || host == "localhost" {
        return Link::TUNNEL;
    }
    const TAILNET: &str = ".ts.net"; // Tailscale's own domain, as in hub.example.ts.net
    match host.ends_with(TAILNET) {
        true => Link::TAILSCALE,
        false => Link::LAN,
    }
}

/// Fold an older `.env` into the shape this version reads. **Runs once, before anything is read**,
/// and does nothing when it has already run.
///
/// How machines connect is one record per machine in access.json, and `.env` keeps only what has to
/// be read before that file can be: the role, the name, the port and the secrets.
pub fn migrate_env(dir: &StateDir) {
    use crate::bridge::state::{Access, Link};
    let env: std::collections::HashMap<String, String> =
        dir.load_env().unwrap_or_default().into_iter().collect();
    let v = |k: &str| env.get(k).map(|s| s.trim()).filter(|s| !s.is_empty());
    // Already in the new shape
    if v("AGENTGW_BRIDGE_ROLE").is_some() {
        return;
    }
    let (listen, relay_url) = (v("AGENTGW_LINK_LISTEN"), v("AGENTGW_RELAY_URL"));
    let role = match (listen, relay_url) {
        (Some(_), _) => "gateway",
        (None, Some(_)) => "machine",
        // Nothing to fold: a standalone Bridge, which is a gateway with no machines
        (None, None) => "gateway",
    };
    let port = listen
        .and_then(|l| crate::bridge::gateway::first_addr(l).rsplit(':').next())
        .unwrap_or(crate::bridge::gateway::DEFAULT_PORT)
        .to_string();

    let mut access = Access::load(dir);
    if role == "machine" {
        if let Some(url) = relay_url {
            access.gateway = Some(Link {
                kind: link_kind(url).to_string(),
                link_url: url.to_string(),
                ..Default::default()
            });
        }
    }
    if let Err(e) = access.save(dir) {
        eprintln!("{}", crate::t!("Couldn't write access.json: {e}", "access.json が書けません: {e}"));
        return;
    }

    // The machine's key had its own name; there is one key now, whichever side you are
    let mut set: Vec<(&str, String)> = vec![("AGENTGW_BRIDGE_ROLE", role.to_string())];
    if port != crate::bridge::gateway::DEFAULT_PORT {
        set.push(("AGENTGW_BRIDGE_PORT", port));
    }
    if v("AGENTGW_LINK_TOKEN").is_none()
        && let Some(tok) = v("AGENTGW_RELAY_TOKEN")
    {
        set.push(("AGENTGW_LINK_TOKEN", tok.to_string()));
    }
    let path = dir.join(".env");
    let before = std::fs::read_to_string(&path).unwrap_or_default();
    let kept: String = before
        .lines()
        .filter(|l| {
            !matches!(
                l.split_once('=').map(|(k, _)| k.trim()),
                Some("AGENTGW_LINK_LISTEN")
                    | Some("AGENTGW_RELAY_URL")
                    | Some("AGENTGW_RELAY_TOKEN")
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let after = crate::state_dir::set_env_keys(&kept, &set);
    if let Err(e) = crate::state_dir::write_atomic_mode(&path, &after, Some(0o600)) {
        eprintln!("{}: {e}", path.display());
    }
}

/// `agentgw install` / `agentgw uninstall` — returns the process exit code.
pub fn run(cmd: &str, rest: &[String]) -> i32 {
    if !Service::supported() {
        return 2;
    }
    if cfg!(windows) {
        let (task, dir) = (Service::label(), StateDir::resolve());
        return match cmd {
            "install" => match ensure_config(&dir) {
                Ok(()) => crate::service::windows::install(&task, &dir),
                Err(e) => {
                    eprintln!("install: {e}");
                    1
                }
            },
            _ => crate::service::windows::uninstall(&task, &dir),
        };
    }
    let mac = cfg!(target_os = "macos");
    let job = Service::job_path();
    match cmd {
        "install" => install(mac, &job, rest),
        _ => uninstall(mac, &job),
    }
}

/// `agentgw link [--name <name>] [<connection-string>|-]` — puts one connection string into `.env`.
///
/// **Reads stdin when the argument is `-`, or when there is no argument and stdin is not a terminal.**
/// Passing it in argv over ssh would leave the secret in the other side's `ps` and shell history.
///
/// `--name` is needed for exactly that stdin path — with the connection string coming through a pipe,
/// the name prompt ([`prompt_bridge_id`]) has no input. The name is not a secret, so argv is fine.
pub fn cli(args: &[String], dir: &StateDir) -> i32 {
    use std::io::{IsTerminal, Read};
    let mut named: Option<String> = None;
    let mut rest: Vec<&str> = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--name" => named = it.next().map(|s| s.trim().to_string()),
            s if s.starts_with("--name=") => {
                named = Some(s.trim_start_matches("--name=").trim().to_string());
            }
            s => rest.push(s),
        }
    }
    let named = named.filter(|s| !s.is_empty());
    let arg = rest.first().copied();
    let raw = match arg {
        Some("-") | None if !std::io::stdin().is_terminal() => {
            let mut buf = String::new();
            if std::io::stdin().read_to_string(&mut buf).is_err() {
                eprintln!("link: {}", crate::t!("couldn't read standard input", "標準入力を読めません"));
                return 1;
            }
            buf
        }
        Some(s) if s != "-" => s.to_string(),
        _ => {
            eprintln!(
                "{}",
                crate::t!(
                    "usage: agentgw link <connection string>\n       \
                     agentgw link --name <name> -   (read from standard input)",
                    "usage: agentgw link <接続文字列>\n       \
                     agentgw link --name <名前> -   (標準入力から読む)"
                )
            );
            return 2;
        }
    };
    let conn = match link::decode_connection(&raw) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("link: {e}");
            return 1;
        }
    };
    // Name given explicitly. **No automatic naming** (machines with the same name steal each other's Slack messages)
    let bridge_id = match named
        .or_else(|| std::env::var("AGENTGW_BRIDGE_ID").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        Some(id) => id,
        None => match prompt_bridge_id() {
            Some(id) => id,
            None => {
                eprintln!(
                    "link: {}",
                    crate::t!(
                        "this machine needs a name. Pass `--name <name>` or set AGENTGW_BRIDGE_ID.",
                        "このマシンに名前が必要です。`--name <名前>` を付けるか、AGENTGW_BRIDGE_ID を設定してください。"
                    )
                );
                return 1;
            }
        },
    };
    let env_path = dir.path().join(".env");
    let before = std::fs::read_to_string(&env_path).unwrap_or_default();
    let after = apply_connection(&before, &conn, &bridge_id);
    if let Err(e) = crate::state_dir::write_atomic_mode(&env_path, &after, Some(0o600)) {
        eprintln!("link: {}", crate::t!("couldn't write {}: {e}", "{} に書けません: {e}", env_path.display()));
        return 1;
    }
    remember_gateway(dir, &conn);
    println!("{}", crate::t!("Saved: {}", "保存しました: {}", env_path.display()));
    println!("  gateway={}", conn.url);
    println!("  AGENTGW_BRIDGE_ID={bridge_id}");
    if before.lines().any(|l| l.starts_with("SLACK_APP_TOKEN=")) {
        println!(
            "{}",
            crate::t!(
                "  Commented out SLACK_APP_TOKEN: this machine now goes through the gateway instead of connecting to Slack itself.",
                "  SLACK_APP_TOKEN をコメントアウトしました。このマシンは自分で Slack につながず、ゲートウェイを通します。"
            )
        );
    }
    0
}

pub(crate) fn prompt_bridge_id() -> Option<String> {
    use std::io::{IsTerminal, Write};
    if !std::io::stdin().is_terminal() {
        return None;
    }
    let host = std::process::Command::new("hostname")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    let default = if host.is_empty() {
        String::new()
    } else {
        format!(" [{host}]")
    };
    print!("{}", crate::t!("Name for this machine{default}: ", "このマシンの名前{default}: "));
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).ok()?;
    let typed = line.trim();
    // An empty Enter means "the suggestion shown is fine". None if there is no suggestion
    let id = if typed.is_empty() {
        host
    } else {
        typed.to_string()
    };
    (!id.is_empty()).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::machine::Mode;

    #[test]
    fn the_slack_app_link_carries_the_whole_manifest() {
        let url = SlackApp::create_url();
        assert!(url.starts_with("https://api.slack.com/apps?new_app=1&manifest_json=%7B"), "{url}");
        // Decoding gives back the same JSON as the manifest
        let encoded = url.split("manifest_json=").nth(1).unwrap();
        let decoded = percent_encoding::percent_decode_str(encoded).decode_utf8().unwrap();
        let back: serde_json::Value = serde_json::from_str(&decoded).unwrap();
        let want: serde_json::Value = serde_json::from_str(SlackApp::MANIFEST).unwrap();
        assert_eq!(back, want);
    }

    #[test]
    fn the_manifest_turns_on_what_silently_breaks_when_missing() {
        let m: serde_json::Value = serde_json::from_str(SlackApp::MANIFEST).unwrap();
        // Without it buttons never arrive
        assert_eq!(m["settings"]["interactivity"]["is_enabled"], true);
        // Without it Socket Mode can't connect
        assert_eq!(m["settings"]["socket_mode_enabled"], true);
        // Without it DMs don't work (login is typed in a DM)
        assert_eq!(m["features"]["app_home"]["messages_tab_enabled"], true);
        assert_eq!(m["features"]["app_home"]["messages_tab_read_only_enabled"], false);
    }

    #[test]
    fn the_readme_links_to_the_same_manifest() {
        // The README's one-click link must match the one built from the manifest
        let readme = include_str!("../README.md");
        assert!(
            readme.contains(&SlackApp::create_url()),
            "README のリンクが slack-app-manifest.json とずれています。\n\
             `cargo test -- --ignored print_slack_app_url --nocapture` で出る URL に差し替えてください"
        );
        let ja = include_str!("../README.ja.md");
        assert!(ja.contains(&SlackApp::create_url()), "README.ja.md も同じく");
    }

    #[test]
    #[ignore = "prints the link for the READMEs"]
    fn print_slack_app_url() {
        println!("{}", SlackApp::create_url());
    }

    /// Both look like "a Slack token", and there are two of everything once a second app exists.
    #[test]
    fn the_wrong_token_is_told_what_it_is() {
        let app = || Ask::App("A0EXAMPLE1".into());
        assert_eq!(right_kind(&Ask::Bot, "xoxb-1-2"), Ok(()));
        assert!(right_kind(&Ask::Bot, "xapp-1-A0EXAMPLE1-1-x").unwrap_err().contains("later step"));
        assert!(right_kind(&Ask::Bot, "hello").unwrap_err().contains("not a bot token"));
        assert_eq!(right_kind(&app(), "xapp-1-A0EXAMPLE1-1-x"), Ok(()));
        assert!(right_kind(&app(), "xoxb-1-2").unwrap_err().contains("bot token again"));
        assert!(right_kind(&app(), "xapp-1-A0EXAMPLE2-1-x").unwrap_err().contains("different Slack apps"));
        // Slack didn't say which app the bot is: nothing to compare with
        assert_eq!(right_kind(&Ask::App(String::new()), "xapp-1-A0EXAMPLE2-1-x"), Ok(()));
    }

    #[test]
    fn applying_tokens_replaces_in_place_and_keeps_everything_else() {
        let before = "# 手書きのメモ\nSLACK_BOT_TOKEN=xoxb-old\nSOMETHING=else\n";
        let after = Tokens {
            bot: "xoxb-new".into(),
            app: "xapp-new".into(),
        }
        .apply_to_env(before);
        // Existing lines are **replaced**. Appending a second one makes load_env read last-wins, and the old value survives
        assert_eq!(after.matches("SLACK_BOT_TOKEN=").count(), 1, "{after}");
        assert!(after.contains("SLACK_BOT_TOKEN=xoxb-new"), "{after}");
        assert!(after.contains("SLACK_APP_TOKEN=xapp-new"), "{after}");
        assert!(!after.contains("xoxb-old"), "{after}");
        // Unrelated lines and comments are kept — people edit .env too
        assert!(after.contains("# 手書きのメモ"), "{after}");
        assert!(after.contains("SOMETHING=else"), "{after}");
    }

    #[test]
    fn applied_env_round_trips_through_the_reader() {
        let after = Tokens {
            bot: "xoxb-new".into(),
            app: "xapp-new".into(),
        }
        .apply_to_env("");
        // If writer and reader disagree on the format it breaks silently. Check with the reader itself
        let dir = crate::state_dir::StateDir::at(
            std::env::temp_dir().join(format!("sc-env-{}", std::process::id())),
        );
        dir.write_atomic(".env", &after).unwrap();
        let parsed = dir.load_env().unwrap();
        let get = |k: &str| {
            parsed
                .iter()
                .find(|(kk, _)| kk == k)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(get("SLACK_BOT_TOKEN"), Some("xoxb-new".to_string()));
        assert_eq!(get("SLACK_APP_TOKEN"), Some("xapp-new".to_string()));
    }

    // ── rewriting .env ─────────────────────────────────────────────────────

    fn conn() -> link::Invite {
        link::Invite {
            url: "wss://relay.example".into(),
            api_token: "s3cret".into(),
        }
    }

    /// Closes the direct connection **by commenting it out** and writes the three gateway settings. No other line changes.
    #[test]
    fn applying_a_connection_folds_the_direct_token_and_keeps_everything_else() {
        let before = "SLACK_BOT_TOKEN=xoxb-1\nSLACK_APP_TOKEN=xapp-1\nOTHER=keep me\n";
        let after = apply_connection(before, &conn(), "desktop");
        assert!(
            after.contains("# (machine mode) SLACK_APP_TOKEN=xapp-1"),
            "{after}"
        );
        assert!(!after.contains("\nSLACK_APP_TOKEN="), "{after}");
        assert!(after.contains("SLACK_BOT_TOKEN=xoxb-1"), "{after}");
        assert!(after.contains("OTHER=keep me"), "{after}");
        assert!(after.contains("AGENTGW_BRIDGE_ROLE=machine"), "{after}");
        assert!(after.contains("AGENTGW_LINK_TOKEN=s3cret"), "{after}");
        assert!(after.contains("AGENTGW_BRIDGE_ID=desktop"), "{after}");
        // **Where the gateway is doesn't go in .env** — that is access.json's
        assert!(!after.contains("relay.example"), "{after}");
    }

    /// A gateway's side: the listen addresses give way to the role and the port.
    #[test]
    fn an_older_gateway_env_gets_a_role_and_a_port() {
        let dir = StateDir::at(std::env::temp_dir().join(format!(
            "agentgw-migrate-{}-{}",
            std::process::id(),
            line!()
        )));
        std::fs::create_dir_all(dir.path()).unwrap();
        std::fs::write(
            dir.join(".env"),
            "SLACK_APP_TOKEN=xapp-1\n             AGENTGW_BRIDGE_ID=hub\n             AGENTGW_LINK_TOKEN=k\n             AGENTGW_LINK_LISTEN=127.0.0.1:8790,192.0.2.10:8790\n             OTHER=keep me\n",
        )
        .unwrap();

        migrate_env(&dir);
        let env: std::collections::HashMap<String, String> =
            dir.load_env().unwrap().into_iter().collect();
        assert_eq!(env.get("AGENTGW_BRIDGE_ROLE").map(String::as_str), Some("gateway"));
        assert_eq!(env.get("AGENTGW_BRIDGE_PORT").map(String::as_str), Some("8790"));
        assert!(!env.contains_key("AGENTGW_LINK_LISTEN"));
        // Secrets and anything else stay exactly where they were
        assert_eq!(env.get("AGENTGW_LINK_TOKEN").map(String::as_str), Some("k"));
        assert_eq!(env.get("SLACK_APP_TOKEN").map(String::as_str), Some("xapp-1"));
        assert_eq!(env.get("OTHER").map(String::as_str), Some("keep me"));

        // **Running again changes nothing** — it is the role being written that says it is done
        let before = std::fs::read_to_string(dir.join(".env")).unwrap();
        migrate_env(&dir);
        assert_eq!(std::fs::read_to_string(dir.join(".env")).unwrap(), before);
        std::fs::remove_dir_all(dir.path()).ok();
    }

    /// A machine's side: where its gateway is moves out of `.env`, and its key loses the separate name.
    #[test]
    fn an_older_machine_env_folds_the_same_way() {
        use crate::bridge::state::{Access, Link};
        let dir = StateDir::at(std::env::temp_dir().join(format!(
            "agentgw-migrate-{}-{}",
            std::process::id(),
            line!()
        )));
        std::fs::create_dir_all(dir.path()).unwrap();
        std::fs::write(
            dir.join(".env"),
            "AGENTGW_BRIDGE_ID=pve\n             AGENTGW_RELAY_URL=wss://hub.example.ts.net\n             AGENTGW_RELAY_TOKEN=k\n",
        )
        .unwrap();

        migrate_env(&dir);
        let access = Access::load(&dir);
        let gw = access.gateway.unwrap();
        assert_eq!(gw.link_url, "wss://hub.example.ts.net");
        assert_eq!(gw.kind, Link::TAILSCALE);
        let env: std::collections::HashMap<String, String> =
            dir.load_env().unwrap().into_iter().collect();
        assert_eq!(env.get("AGENTGW_BRIDGE_ROLE").map(String::as_str), Some("machine"));
        assert_eq!(env.get("AGENTGW_LINK_TOKEN").map(String::as_str), Some("k"));
        assert!(!env.contains_key("AGENTGW_RELAY_URL"));
        assert!(!env.contains_key("AGENTGW_RELAY_TOKEN"));
        std::fs::remove_dir_all(dir.path()).ok();
    }

    /// The kind of route is read off the dial URL. **Loopback means the tunnel** — nothing else asks a
    /// machine to dial itself.
    #[test]
    fn the_kind_of_route_is_read_off_the_url() {
        use crate::bridge::state::Link;
        assert_eq!(link_kind("ws://127.0.0.1:8799"), Link::TUNNEL);
        assert_eq!(link_kind("ws://localhost:8799"), Link::TUNNEL);
        assert_eq!(link_kind("wss://hub.example.ts.net"), Link::TAILSCALE);
        assert_eq!(link_kind("ws://hub.example.ts.net:8787"), Link::TAILSCALE);
        assert_eq!(link_kind("ws://hub.lan:8787"), Link::LAN);
    }

    /// Pasting again **overwrites**; it doesn't add lines.
    #[test]
    fn re_applying_replaces_rather_than_appends() {
        let once = apply_connection("", &conn(), "desktop");
        let twice = apply_connection(
            &once,
            &link::Invite {
                url: "wss://new".into(),
                api_token: "new".into(),
            },
            "laptop",
        );
        assert_eq!(twice.matches("AGENTGW_LINK_TOKEN=").count(), 1, "{twice}");
        assert!(twice.contains("AGENTGW_LINK_TOKEN=new"), "{twice}");
        assert!(twice.contains("AGENTGW_BRIDGE_ID=laptop"), "{twice}");
    }

    /// The written .env reads back as the via-gateway mode (`Mode::Relay`) (round trip).
    #[test]
    fn what_it_writes_is_what_resolve_reads() {
        let text = apply_connection("SLACK_APP_TOKEN=xapp-1\n", &conn(), "desktop");
        let pairs: Vec<(String, String)> = text
            .lines()
            .filter(|l| !l.starts_with('#'))
            .filter_map(|l| {
                l.split_once('=')
                    .map(|(k, v)| (k.to_string(), v.to_string()))
            })
            .collect();
        let access = crate::bridge::state::Access {
            gateway: Some(crate::bridge::state::Link {
                link_url: "wss://relay.example".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let got = Mode::resolve(
            move |k: &str| pairs.iter().find(|(kk, _)| kk == k).map(|(_, v)| v.clone()),
            &access,
        )
        .unwrap();
        assert_eq!(
            got,
            Mode::Relay {
                url: "wss://relay.example".into(),
                api_token: "s3cret".into(),
                bridge_id: "desktop".into()
            }
        );
    }

}
