//! `agentgw todos`: the Owner's Slack To-do list, from first hearing of it to turning it off.
//!
//! What it needs is the Owner's user token of the Slack app. The installer asks for it like the other
//! tokens, and it can be skipped; the same command later shows the state, takes a new token and turns it
//! off. How it works is in the README. The token is checked with Slack as it is pasted.
//! `crate::bridge::owner_todos` uses what this saves, without a restart.

use super::slack::{self, Bot, Person, Trouble};
use super::terminal;
use crate::bridge::owner_todos::{ALL, LOGIN_FILE, SCOPES, SETTING, TOKEN, channels_from, setting};
use crate::state_dir::StateDir;

/// `agentgw todos [off | all | only <channel>…]`. Returns the exit code.
pub fn cli(dir: &StateDir, args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        None | Some("on") => {}
        Some("off") => return turn_off(dir),
        Some("all") => return limit(dir, &[]),
        Some("only") if args.len() > 1 => return limit(dir, &args[1..]),
        Some("only") => {
            eprintln!("{}", crate::t!("Name the channels, without the # (the shell drops what follows a #). For example: {} general my-project", "チャンネルの名前を、# を付けずに並べてください(# から後ろは、シェルが捨ててしまいます)。例: {} general my-project", crate::cli::command("todos only")));
            return 2;
        }
        Some(other) => {
            let todos = crate::cli::command("todos");
            eprintln!("{}", crate::t!("agentgw todos: unknown word {other:?}. \n  To turn them on or check them: {todos}\n  To limit them to some channels: {todos} only <channels>\n  For every channel again: {todos} all\n  To stop: {todos} off", "agentgw todos: {other:?} は使えません。\n  使い始める・状態を見る: {todos}\n  チャンネルを絞る: {todos} only <チャンネル名>\n  すべてに戻す: {todos} all\n  やめる: {todos} off"));
            return 2;
        }
    }
    let gateway = match Gateway::here(dir) {
        Ok(g) => g,
        Err(why) => {
            eprintln!("{why}");
            return 1;
        }
    };
    let channels = channels_from(setting(dir, SETTING).as_deref());
    let token = saved_token(dir);
    let state = match (channels.is_empty(), token.as_str()) {
        (true, _) => return set_up(dir, &gateway),
        // Set up in the earlier way, which goes on until there is a token
        (false, "") if dir.join(LOGIN_FILE).exists() => {
            println!("{}", crate::t!(
                "Slack To-dos are on, with your Slack web sign-in. Slack now has a proper way for this: a user token, which reaches nothing but your To-dos.",
                "Slack の To-do は、Slack の Web のサインイン情報を使う前の方法で動いています。今は Slack の公式の方法があります。To-do だけを扱える、ユーザーのトークンを使います。"
            ));
            return set_up(dir, &gateway);
        }
        (false, "") => Err(Trouble::Refused("not_authed".into())),
        (false, token) => Person::check(token),
    };
    let why = match state {
        Err(Trouble::Refused(e)) if e == "not_authed" => crate::t!("No user token is saved.", "ユーザーのトークンが保存されていません。"),
        Ok(person) => match whose(&person, &gateway.bot, &gateway.owner) {
            Ok(()) => {
                let name = &person.name;
                println!("{}", crate::t!("✓ Slack To-dos are on, and the user token of @{name} works.", "✓ Slack の To-do は使える状態です(@{name} のトークンが有効)。"));
                println!("  {}", covers(&channels, &gateway.bot_token));
                println!("  {}", scope_line(&channels));
                println!("  {}", turn_off_line());
                return 0;
            }
            Err(why) => why,
        },
        Err(t @ Trouble::Unreachable(_)) => {
            eprintln!("{}", slack::user_advice(&t, ""));
            return 1;
        }
        Err(Trouble::Refused(e)) if !matches!(e.as_str(), "missing_scope" | "feature_not_enabled") => crate::t!(
            "The saved user token doesn't work any more ({e}). Copy it from the app's page again; if that one doesn't work either, press Reinstall there first.",
            "保存してあるユーザーのトークンが使えなくなっています({e})。アプリのページからコピーし直してください。それも使えない時は、先にそのページで Reinstall を押します。"
        ),
        Err(t) => slack::user_advice(&t, &gateway.bot.oauth_page()),
    };
    println!("{}", crate::t!("✗ Slack To-dos are on, but nothing goes in now.\n  {why}", "✗ Slack の To-do は使う設定ですが、今は入りません。\n  {why}"));
    println!("  {}", turn_off_line());
    set_up(dir, &gateway)
}

fn saved_token(dir: &StateDir) -> String {
    dir.load_env().unwrap_or_default().into_iter().find(|(k, _)| k == TOKEN).map(|(_, v)| v).unwrap_or_default()
}

/// What setting this up needs to know about the gateway it runs on.
struct Gateway {
    bot_token: String,
    owner: String,
    bot: Bot,
}

impl Gateway {
    fn here(dir: &StateDir) -> Result<Gateway, String> {
        let env: std::collections::HashMap<String, String> = dir.load_env().unwrap_or_default().into_iter().collect();
        if let Some(why) = not_here(&env) {
            return Err(why);
        }
        let Some(bot_token) = env.get("SLACK_BOT_TOKEN").filter(|t| !t.is_empty()).cloned() else {
            return Err(crate::t!(
                "agentgw isn't set up on this machine yet. Install it first; setting up your Slack To-do list is one of its steps.",
                "このマシンでは、まだ agentgw の設定が済んでいません。先にインストールしてください(To-do の設定は、その中の手順の1つです)。"
            ));
        };
        let owner = crate::bridge::state::Access::load(dir).owner;
        if owner.is_empty() {
            let next = crate::cli::command("next-steps");
            return Err(crate::t!(
                "The bot has no owner yet, so there is nobody's To-do list to use. Finish the setup in Slack first: `{next}` shows how.",
                "ボットにまだ Owner がいないので、誰の To-do に入れるかが決まりません。先に Slack で設定を終えてください(`{next}` で手順が出ます)。"
            ));
        }
        let bot = Bot::check(&bot_token).map_err(|t| slack::bot_advice(&t))?;
        Ok(Gateway { bot_token, owner, bot })
    }
}

/// On a machine that works for a gateway: the To-dos are the gateway's, on or off.
fn not_here(env: &std::collections::HashMap<String, String>) -> Option<String> {
    env.get("AGENTGW_BRIDGE_ROLE").is_some_and(|r| r.trim().eq_ignore_ascii_case("machine")).then(|| {
        crate::t!(
            "This machine works for a gateway. Slack To-dos are set up and turned off on the gateway: run the same command there.",
            "このマシンはゲートウェイの下で動いています。Slack の To-do を使う・やめるのは、ゲートウェイで行います。同じコマンドを、ゲートウェイで実行してください。"
        )
    })
}

/// Which posts can go in.
fn covers(channels: &[String], bot_token: &str) -> String {
    match channels.iter().any(|c| c == ALL) {
        true => crate::t!("On for every channel and direct message this gateway's Claude works in.", "対象: このゲートウェイの Claude が動く、すべてのチャンネルと DM。"),
        false => {
            let known = slack::channels(bot_token).unwrap_or_default();
            let name = |id: &String| known.iter().find(|(i, _)| i == id).map_or(id.clone(), |(_, n)| format!("#{n}"));
            let list = channels.iter().map(name).collect::<Vec<_>>().join(", ");
            crate::t!("On only for: {list}", "対象のチャンネル: {list}")
        }
    }
}

/// How to change what [`covers`] says.
fn scope_line(channels: &[String]) -> String {
    match channels.iter().any(|c| c == ALL) {
        true => crate::t!("To limit them to some channels: {} general my-project", "チャンネルを絞る時: {} general my-project", crate::cli::command("todos only")),
        false => crate::t!("Other channels and direct messages are left out. For all of them again: {}", "ほかのチャンネルと DM は入りません。すべてに戻す時: {}", crate::cli::command("todos all")),
    }
}

/// `agentgw todos only <channel>…` and (nothing named) `agentgw todos all`.
fn limit(dir: &StateDir, names: &[String]) -> i32 {
    let gateway = match Gateway::here(dir) {
        Ok(g) => g,
        Err(why) => {
            eprintln!("{why}");
            return 1;
        }
    };
    if channels_from(setting(dir, SETTING).as_deref()).is_empty() {
        let on = crate::cli::command("todos");
        eprintln!("{}", crate::t!("Slack To-dos are off. Turn them on first: {on}", "Slack の To-do は使っていません。先に使う設定にしてください: {on}"));
        return 1;
    }
    let value = match names.is_empty() {
        true => Ok(vec![ALL.to_string()]),
        false => match slack::channels(&gateway.bot_token) {
            Ok(known) => ids_of(names, &known),
            Err(t) => Err(slack::bot_advice(&t)),
        },
    };
    match value.and_then(|ids| write_setting(dir, &ids.join(",")).map(|()| ids).map_err(|e| crate::t!("Couldn't write the setting: {e}", "設定を書けませんでした: {e}"))) {
        Ok(ids) => {
            println!("✓ {}", covers(&ids, &gateway.bot_token));
            if !names.is_empty() {
                let all = crate::cli::command("todos all");
                println!("  {}", crate::t!("Direct messages are left out too. To include everything again: {all}", "DM も入らなくなります。すべてに戻す時: {all}"));
            }
            0
        }
        Err(why) => {
            eprintln!("✗ {why}");
            1
        }
    }
}

/// The IDs of channels given by name (`#` or not) or by ID.
fn ids_of(names: &[String], known: &[(String, String)]) -> Result<Vec<String>, String> {
    names
        .iter()
        .map(|given| {
            let name = given.trim_start_matches('#').trim_end_matches(',');
            known.iter().find(|(id, n)| n == name || id == name).map(|(id, _)| id.clone()).ok_or_else(|| {
                let some = known.iter().take(10).map(|(_, n)| n.as_str()).collect::<Vec<_>>().join(", ");
                crate::t!(
                    "The bot is in no channel named {name:?}. Add it to the channel first, or check the name. It is in: {some}. Nothing was changed.",
                    "ボットが入っているチャンネルに {name:?} はありません。先にボットをそのチャンネルに追加するか、名前を確かめてください。入っているチャンネル: {some}。何も変えていません。"
                )
            })
        })
        .collect()
}

/// The line in `agentgw status`: whether it is on. `None` on a machine, which has no part in it.
pub fn status_line(dir: &StateDir, env: &std::collections::HashMap<String, String>) -> Option<String> {
    if not_here(env).is_some() {
        return None;
    }
    let command = crate::cli::command("todos");
    let channels = channels_from(setting(dir, SETTING).as_deref());
    let n = channels.len();
    Some(match channels.is_empty() {
        false if !channels.iter().any(|c| c == ALL) => crate::t!(
            "Slack To-dos: on, only for {n} channel(s) (which ones, and a check of the token: `{command}`)",
            "Slack の To-do: 使う設定です。対象は {n} 個のチャンネルだけです(チャンネルの名前を見る・トークンを確かめる: `{command}`)"
        ),
        true => crate::t!("Slack To-dos: off (optional; `{command}` sets them up)", "Slack の To-do: 使っていません(任意。設定する時は `{command}`)"),
        false => crate::t!("Slack To-dos: on (`{command}` checks the token)", "Slack の To-do: 使う設定です(トークンを確かめる: `{command}`)"),
    })
}

fn turn_off_line() -> String {
    let off = crate::cli::command("todos off");
    crate::t!("To turn them off: {off}", "やめる時: {off}")
}

/// The installer's step for it, between the two tokens the bot needs. The bot has no Owner yet.
pub fn ask_in_setup(dir: &StateDir, bot: &Bot) -> Result<(), String> {
    if !saved_token(dir).is_empty() {
        return Ok(());
    }
    let later = crate::cli::command("todos");
    println!("{}", crate::t!(
        "\nStep 3 of 5: The user token (optional)\n  \
         Needed to set up your Slack To-do list. This is an optional feature: you can skip it.\n  \
         On the same page as the bot token (OAuth & Permissions), copy \"User OAuth Token\". It starts with xoxp-\n  \
         (Not there? The app was made before this feature. Press Enter; `{later}` shows what to add.)",
        "\n手順 3/5: ユーザーのトークン(任意)\n  \
         Slack の To-do を設定するために必要です。オプション機能なので、スキップもできます。\n  \
         ボットのトークンと同じページ(OAuth & Permissions)の「User OAuth Token」をコピーします。xoxp- で始まります。\n  \
         (見当たらない時は、この機能より前に作ったアプリです。Enter で進み、後で `{later}` を実行すると、足す物が出ます)"
    ));
    match ask(bot, "") {
        Some(token) => save(dir, &token),
        None => {
            println!("  {}", skipped());
            Ok(())
        }
    }
}

/// The same, on its own: for an app that may have been made before it asked for the permissions.
fn set_up(dir: &StateDir, gateway: &Gateway) -> i32 {
    let (page, scopes, team) = (gateway.bot.oauth_page(), SCOPES.join(", "), &gateway.bot.team);
    println!("{}", crate::t!(
        "\nTo set up your Slack To-do list, agentgw needs your user token of the Slack app.\n  \
         1. Open the app's page: {page}\n  \
         2. Look under Scopes → User Token Scopes. If {scopes} are both there, go on with 4.\n  \
         3. If not: press \"Add an OAuth Scope\" there and add them, then press Reinstall to {team} at the top → Allow.\n  \
         4. Copy \"User OAuth Token\" on that page. It starts with xoxp-",
        "\nSlack の To-do を設定するには、Slack アプリのユーザーのトークンが要ります。\n  \
         1. アプリのページを開く: {page}\n  \
         2. Scopes → User Token Scopes を見る。{scopes} の両方があれば、4 に進む。\n  \
         3. 無ければ、そこの「Add an OAuth Scope」で足してから、ページの上の Reinstall to {team} → 許可する(Allow)と押す。\n  \
         4. そのページの「User OAuth Token」をコピーする。xoxp- で始まります。"
    ));
    let Some(token) = ask(&gateway.bot, &gateway.owner) else {
        match dir.join(LOGIN_FILE).exists() && !channels_from(setting(dir, SETTING).as_deref()).is_empty() {
            true => println!("  {}", crate::t!("Skipped. Your To-dos go on as before, with the web sign-in.", "スキップしました。To-do は、これまでどおり前の方法で入ります。")),
            false => println!("  {}", skipped()),
        }
        return 0;
    };
    // Kept until here, so that what worked before goes on until this does
    match save(dir, &token).and_then(|()| forget_sign_in(dir).map_err(|e| e.to_string())) {
        Ok(()) => {
            println!("{}", crate::t!(
                "✓ Your Slack To-do list is set up. From now on, posts that need you go in, and are checked off once you answer.",
                "✓ Slack の To-do を設定しました。これから、あなたの対応が要る投稿が入り、返事をすると完了になります。"
            ));
            println!("  {}", covers(&channels_from(setting(dir, SETTING).as_deref()), &gateway.bot_token));
            0
        }
        Err(e) => {
            eprintln!("{}", crate::t!("Couldn't save the token: {e}", "トークンを保存できませんでした: {e}"));
            1
        }
    }
}

fn skipped() -> String {
    let later = crate::cli::command("todos");
    crate::t!("Skipped. To set it up later: {later}", "スキップしました。後で設定する時: {later}")
}

/// Asks for the user token until Slack accepts it and it is the right person's (`owner` empty: not known
/// yet). `None`: skipped.
fn ask(bot: &Bot, owner: &str) -> Option<String> {
    loop {
        // An extra Enter after the last paste would skip this
        terminal::forget_typed();
        let token = terminal::hidden_line(&crate::t!(
            "  Paste the user token (it is not shown), or press Enter to skip: ",
            "  ユーザーのトークンを貼ってください(画面には出ません)。スキップする時は Enter だけ: "
        ))
        .filter(|t| !t.is_empty())?;
        if let Err(why) = right_kind(&token) {
            println!("  ✗ {why}");
            continue;
        }
        println!("{}", crate::t!("  Checking with Slack…", "  Slack に確かめています…"));
        match Person::check(&token).map_err(|t| (slack::user_advice(&t, &bot.oauth_page()), t)) {
            Ok(person) => match whose(&person, bot, owner) {
                Ok(()) => {
                    let (name, team) = (&person.name, &person.team);
                    println!("{}", crate::t!("  ✓ This is the token of @{name} in the workspace {team}. It can use the To-do list.", "  ✓ ワークスペース {team} の @{name} のトークンです。To-do を使えます。"));
                    return Some(token);
                }
                Err(why) => println!("  ✗ {why}"),
            },
            // Later on, what works now is not given up for a token nobody has checked
            Err((why, Trouble::Unreachable(_))) if !owner.is_empty() => println!("  ✗ {why}\n{}", crate::t!("    Nothing was changed. Paste it again, or press Enter to stop.", "    何も変えていません。もう一度貼るか、Enter でやめてください。")),
            // As for the other tokens: it may be fine, and the bot says in Slack when it isn't
            Err((why, Trouble::Unreachable(_))) => {
                println!("  ! {why}\n{}", crate::t!("    Going on without the check.", "    確かめずに続けます。"));
                return Some(token);
            }
            Err((why, Trouble::Refused(_))) => println!("  ✗ {why}"),
        }
    }
}

fn right_kind(token: &str) -> Result<(), String> {
    match token {
        t if t.starts_with("xoxp-") => Ok(()),
        t if t.starts_with("xoxb-") => Err(crate::t!(
            "That is the bot token (xoxb-). This one is \"User OAuth Token\", on the same page, and starts with xoxp-",
            "それはボットのトークン(xoxb-)です。ここで要るのは、同じページの「User OAuth Token」で、xoxp- で始まります。"
        )),
        t if t.starts_with("xapp-") => Err(crate::t!(
            "That is the app token (xapp-). This one is \"User OAuth Token\" under OAuth & Permissions, and starts with xoxp-",
            "それはアプリのトークン(xapp-)です。ここで要るのは、OAuth & Permissions の「User OAuth Token」で、xoxp- で始まります。"
        )),
        _ => Err(crate::t!(
            "That is not a user token. It is \"User OAuth Token\" under OAuth & Permissions, and starts with xoxp-",
            "ユーザーのトークンではありません。OAuth & Permissions の「User OAuth Token」で、xoxp- で始まります。"
        )),
    }
}

/// Once the bot has an Owner, during the installation: a token of someone else is taken out again.
pub fn owner_is_known(dir: &StateDir) {
    let token = saved_token(dir);
    if token.is_empty() {
        return;
    }
    let (Ok(gateway), Ok(person)) = (Gateway::here(dir), Person::check(&token)) else { return };
    let whose = whose(&person, &gateway.bot, &gateway.owner);
    if whose.is_ok() {
        println!("{}", crate::t!("✓ Your Slack To-do list is set up.", "✓ Slack の To-do も設定できました。"));
    }
    if let Err(why) = whose {
        let again = crate::cli::command("todos");
        match write_off(dir) {
            Ok(()) => println!("{}", crate::t!("✗ Slack To-do list: {why}\n  It was not set up. To set it up with your own token: {again}", "✗ Slack の To-do: {why}\n  設定していません。自分のトークンで設定する時: {again}")),
            Err(e) => eprintln!("{}", crate::t!("Couldn't write the setting: {e}", "設定を書けませんでした: {e}")),
        }
    }
}

/// The token, and every channel where none were named. A list of channels someone chose is kept.
fn save(dir: &StateDir, token: &str) -> Result<(), String> {
    let mut keys = vec![(TOKEN, token.to_string())];
    if channels_from(setting(dir, SETTING).as_deref()).is_empty() {
        keys.push((SETTING, ALL.to_string()));
    }
    write_env(dir, |text| crate::state_dir::set_env_keys(text, &keys)).map_err(|e| e.to_string())
}

/// `owner` empty: the bot has none yet, so only the workspace is looked at.
fn whose(person: &Person, bot: &Bot, owner: &str) -> Result<(), String> {
    let (theirs, ours, name) = (&person.team, &bot.team, &person.name);
    if person.id == owner || (owner.is_empty() && (bot.team_id.is_empty() || person.team_id == bot.team_id)) {
        return Ok(());
    }
    if person.team_id != bot.team_id {
        return Err(crate::t!(
            "This token is for the workspace {theirs}, but the bot is in {ours}. Take it from the page of the same app as the bot token.",
            "これはワークスペース {theirs} のトークンですが、ボットがいるのは {ours} です。ボットのトークンと同じアプリのページから取ってください。"
        ));
    }
    Err(crate::t!(
        "This is the token of @{name}, who isn't the bot's owner. The To-dos go into the owner's list: sign in to Slack as the owner, open the same page, press Reinstall → Allow, and copy the token shown then.",
        "これは @{name} のトークンで、ボットの Owner ではありません。To-do は Owner の一覧に入ります。Owner として Slack にサインインして同じページを開き、Reinstall → 許可する(Allow)と押して、出てきたトークンをコピーしてください。"
    ))
}

fn write_env(dir: &StateDir, change: impl Fn(&str) -> String) -> std::io::Result<()> {
    let path = dir.join(".env");
    let before = std::fs::read_to_string(&path).unwrap_or_default();
    crate::state_dir::write_atomic_mode(&path, &change(&before), Some(0o600))
}

fn write_setting(dir: &StateDir, value: &str) -> std::io::Result<()> {
    write_env(dir, |text| crate::state_dir::set_env_keys(text, &[(SETTING, value.to_string())]))
}

/// Off, and the token gone from this machine.
fn write_off(dir: &StateDir) -> std::io::Result<()> {
    write_env(dir, |text| {
        let of_token = |l: &&str| l.split_once('=').is_some_and(|(k, _)| k.trim() == TOKEN);
        let rest: Vec<&str> = text.lines().filter(|l| !of_token(l)).collect();
        crate::state_dir::set_env_keys(&rest.join("\n"), &[(SETTING, "off".to_string())])
    })
}

/// Deletes the sign-in of the earlier way, if there is one.
fn forget_sign_in(dir: &StateDir) -> std::io::Result<()> {
    match std::fs::remove_file(dir.join(LOGIN_FILE)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// `agentgw todos off`.
fn turn_off(dir: &StateDir) -> i32 {
    if let Some(why) = not_here(&dir.load_env().unwrap_or_default().into_iter().collect()) {
        eprintln!("{why}");
        return 1;
    }
    let was_on = !channels_from(setting(dir, SETTING).as_deref()).is_empty();
    let had = dir.join(LOGIN_FILE).exists() || !saved_token(dir).is_empty();
    if !was_on && !had {
        println!("{}", crate::t!("Slack To-dos are off; there is nothing to turn off.", "Slack の To-do は、今は使っていません。やめる物はありません。"));
        return 0;
    }
    if let Err(e) = forget_sign_in(dir).and_then(|()| write_off(dir)) {
        eprintln!("{}", crate::t!("Couldn't turn them off: {e}", "やめる設定にできませんでした: {e}"));
        return 1;
    }
    let on = crate::cli::command("todos");
    println!("{}", crate::t!(
        "✓ Slack To-dos are off, and the user token is deleted from this machine. To-dos already in your list stay there; check them off yourself.\n  \
         To turn them on again: {on}",
        "✓ Slack の To-do をやめ、ユーザーのトークンをこのマシンから消しました。もう入っている To-do は一覧に残るので、自分で完了にしてください。\n  \
         また使う時: {on}"
    ));
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wrong_kind_of_token_is_named() {
        assert_eq!(right_kind("xoxp-1"), Ok(()));
        assert!(right_kind("xoxb-1").unwrap_err().contains("bot token"));
        assert!(right_kind("xapp-1").unwrap_err().contains("app token"));
        assert!(right_kind("hello").unwrap_err().contains("not a user token"));
    }

    #[test]
    fn channels_are_named_as_people_write_them() {
        let known = [("C1".to_string(), "general".to_string()), ("C2".to_string(), "my-project".to_string())];
        let given = |l: &[&str]| ids_of(&l.iter().map(|s| s.to_string()).collect::<Vec<_>>(), &known);
        assert_eq!(given(&["#general,", "my-project"]).unwrap(), ["C1", "C2"]);
        assert_eq!(given(&["C2"]).unwrap(), ["C2"]);
        assert!(given(&["general", "nowhere"]).is_err());
    }

    #[test]
    fn only_the_owners_token_is_taken() {
        let bot = Bot { team: "Acme".into(), team_id: "T1".into(), ..Default::default() };
        let p = |id: &str, team: &str| Person { id: id.into(), name: "alice".into(), team: team.into(), team_id: team.into() };
        assert_eq!(whose(&p("U1", "T1"), &bot, "U1"), Ok(()));
        assert!(whose(&p("U2", "T1"), &bot, "U1").unwrap_err().contains("isn't the bot's owner"));
        assert!(whose(&p("U9", "T9"), &bot, "U1").unwrap_err().contains("workspace T9"));
        // In the installer there is no Owner yet: only the workspace can be wrong
        assert_eq!(whose(&p("U2", "T1"), &bot, ""), Ok(()));
        assert!(whose(&p("U2", "T9"), &bot, "").is_err());
    }

    fn dir(name: &str) -> StateDir {
        let p = std::env::temp_dir().join(format!("agentgw-todos-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        StateDir::at(p)
    }

    #[test]
    fn off_deletes_the_secrets_and_keeps_the_other_settings() {
        let dir = dir("off");
        dir.write_atomic(".env", "SLACK_BOT_TOKEN=x\nSLACK_USER_TOKEN=xoxp-1\nAGENTGW_OWNER_TODOS=C1,C2\n").unwrap();
        dir.write_atomic(LOGIN_FILE, "{}").unwrap();
        assert_eq!(turn_off(&dir), 0);
        assert!(!dir.join(LOGIN_FILE).exists());
        assert_eq!(std::fs::read_to_string(dir.join(".env")).unwrap(), "SLACK_BOT_TOKEN=x\nAGENTGW_OWNER_TODOS=off\n");
    }

    #[test]
    fn a_token_is_saved_with_every_channel_unless_some_were_chosen() {
        let dir = dir("save");
        let after = |before: &str| {
            dir.write_atomic(".env", before).unwrap();
            save(&dir, "xoxp-1").unwrap();
            std::fs::read_to_string(dir.join(".env")).unwrap()
        };
        assert_eq!(after("SLACK_BOT_TOKEN=x\n"), "SLACK_BOT_TOKEN=x\nSLACK_USER_TOKEN=xoxp-1\nAGENTGW_OWNER_TODOS=all\n");
        assert_eq!(after("AGENTGW_OWNER_TODOS=C1,C2\n"), "AGENTGW_OWNER_TODOS=C1,C2\nSLACK_USER_TOKEN=xoxp-1\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(dir.join(".env")).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn status_says_when_only_some_channels_are_on() {
        let dir = dir("status");
        let line = |value: &str| {
            dir.write_atomic(".env", &format!("AGENTGW_OWNER_TODOS={value}\n")).unwrap();
            status_line(&dir, &Default::default()).unwrap()
        };
        assert!(line("C1,C2").contains("only for 2 channel(s)"));
        assert!(line("all").starts_with("Slack To-dos: on (") && line("off").contains("off (optional"));
    }

    #[test]
    fn it_is_set_up_on_a_gateway_with_an_owner() {
        let dir = dir("where");
        dir.write_atomic(".env", "AGENTGW_BRIDGE_ROLE=machine\n").unwrap();
        assert!(Gateway::here(&dir).err().unwrap().contains("on the gateway"));
        dir.write_atomic(".env", "AGENTGW_BRIDGE_ROLE=gateway\n").unwrap();
        assert!(Gateway::here(&dir).err().unwrap().contains("isn't set up"));
        dir.write_atomic(".env", "AGENTGW_BRIDGE_ROLE=gateway\nSLACK_BOT_TOKEN=xoxb-1\n").unwrap();
        assert!(Gateway::here(&dir).err().unwrap().contains("no owner yet"));
    }
}
