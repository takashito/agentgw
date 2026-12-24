//! `agentgw todos`: the Owner's Slack To-do list, from first hearing of it to turning it off.
//!
//! The installer offers it once there is an Owner; the same command later shows its state, signs in again
//! and turns it off. What it is and what it risks is said **before** anything is asked for. The sign-in is
//! read from a browser window opened here ([`super::slack_browser`]), or out of one copied request pasted
//! into the terminal — never through Slack. It is checked with Slack at once, and a trial To-do shows that
//! it works. `crate::bridge::owner_todos` uses what this saves, without a restart.

use super::slack::{self, Bot, Person, Trouble};
use super::{slack_browser, terminal};
use crate::bridge::owner_todos::{ALL, Call, CurlWeb, Item, LOGIN_FILE, Login, OwnerWeb, SETTING, WebError, channels_from, setting};
use crate::state_dir::StateDir;

/// `agentgw todos [off | all | only <channel>…]`. Returns the exit code.
pub async fn cli(dir: &StateDir, args: &[String]) -> i32 {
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
    if channels.is_empty() {
        return offer(dir, &gateway).await;
    }
    // On already: what state is it in?
    let state = match Login::saved(dir) {
        None => Err(Trouble::Refused("no sign-in saved".into())),
        Some(login) => Person::check(&login).map(|p| p.name),
    };
    match state {
        Ok(name) => {
            println!("{}", crate::t!("✓ Slack To-dos are on, and the sign-in of @{name} works.", "✓ Slack の To-do は使える状態です(@{name} のサインインが有効)。"));
            println!("  {}", covers(&channels, &gateway.bot_token));
            println!("  {}", scope_line(&channels));
            println!("  {}", turn_off_line());
            return 0;
        }
        Err(Trouble::Unreachable(why)) => {
            eprintln!("{}", slack::unreachable(&why));
            return 1;
        }
        Err(Trouble::Refused(_)) => {
            println!("{}", crate::t!("✗ Slack To-dos are on, but the Slack sign-in they use has ended.", "✗ Slack の To-do は使う設定ですが、そのための Slack のサインインが切れています。"));
            println!("  {}", turn_off_line());
            if !terminal::yes(&crate::t!("Sign in again now?", "今、サインインし直しますか?"), true) {
                return 0;
            }
        }
    }
    sign_in(dir, &gateway).await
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
                "agentgw isn't set up on this machine yet. Install it first; the installer offers Slack To-dos at the end.",
                "このマシンでは、まだ agentgw の設定が済んでいません。先にインストールしてください(最後に To-do を使うか訊かれます)。"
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
        false => crate::t!("For every channel and direct message again: {}", "すべてのチャンネルと DM に戻す時: {}", crate::cli::command("todos all")),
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
            "Slack To-dos: on, only for {n} channel(s) (`{command}` shows which, and checks the sign-in)",
            "Slack の To-do: 使う設定です。対象は {n} 個のチャンネルだけ(どれか、とサインインの確かめは `{command}`)"
        ),
        true => crate::t!("Slack To-dos: off (optional; `{command}` explains and turns them on)", "Slack の To-do: 使っていません(使いたい時は `{command}`)"),
        false => crate::t!("Slack To-dos: on (`{command}` checks the sign-in)", "Slack の To-do: 使う設定です(サインインの確かめは `{command}`)"),
    })
}

fn turn_off_line() -> String {
    let off = crate::cli::command("todos off");
    crate::t!("To turn them off: {off}", "やめる時: {off}")
}

/// What it does, what it covers, what it risks, and what saying yes takes. Said before the question.
fn explain() -> String {
    let only = crate::cli::command("todos only");
    let how = match slack_browser::find() {
        Some(_) => crate::t!(
            "If you say yes, a browser window opens here, and you sign in to Slack in it.",
            "「はい」なら、ここでブラウザのウィンドウが開くので、そこで Slack にサインインします。"
        ),
        None => crate::t!(
            "If you say yes, you copy your sign-in out of the browser on your own computer, with its developer\n\
             tools, and paste it here. Each step is shown; it takes a few minutes.",
            "「はい」なら、自分のパソコンのブラウザの開発者ツールからサインイン情報をコピーして、ここに貼ります。\n\
             手順は1つずつ出ます。数分かかります。"
        ),
    };
    crate::t!(
        "\nOptional: your Slack To-do list\n\
         \n\
         When Claude needs something from you (an answer, a decision, a look at finished work), that post\n\
         can also go into your own To-do list in Slack. It is checked off once you reply in the thread\n\
         or end it.\n\
         \n\
         What goes in:  only posts that need you, from every channel and direct message where Claude runs\n\
         \x20              on this gateway. Not channels handled by another machine. No progress reports,\n\
         \x20              no permission prompts. (You can limit it to some channels later, without direct\n\
         \x20              messages: {only} <channels>)\n\
         \n\
         Before you say yes:\n\
         \x20 • Slack offers no official way to do this. agentgw uses your own Slack sign-in, like a browser\n\
         \x20   does. Slack doesn't support that, and it may stop working at any time.\n\
         \x20 • That sign-in can do anything you can do in Slack. agentgw only touches To-dos it added itself.\n\
         \x20 • It is saved in a file on this machine. Claude runs here as the same user, so it could read it.\n\
         \x20 Say yes only on a machine you alone control, and only if your workspace's rules allow it.\n\
         \n\
         {how}\n\
         You can turn it off at any time; that also deletes the saved sign-in. To-dos already in your list stay,\n\
         and the sign-in itself works at Slack until you sign out in the browser you signed in with.\n",
        "\n使いたい人だけ: Slack の To-do\n\
         \n\
         Claude があなたに用がある時(質問への答え、決めること、できた物の確認)、その投稿を、\n\
         Slack のあなた自身の To-do にも入れられます。スレッドに返事を書くか、\n\
         スレッドを終えると、完了になります。\n\
         \n\
         入る物:  あなたに用がある投稿だけ。このゲートウェイで Claude が動く、すべてのチャンネルと DM が対象です。\n\
         \x20        ほかのマシンに任せたチャンネル、途中経過の報告、ツールの許可の確認は入りません。\n\
         \x20        (後から、チャンネルを絞れます。その時は DM も外れます: {only} <チャンネル名>)\n\
         \n\
         使う前に知っておくこと:\n\
         \x20 • Slack に、このための公式の方法はありません。ブラウザと同じように、あなた自身の Slack の\n\
         \x20   サインインを使います。Slack が認めた使い方ではなく、いつ使えなくなってもおかしくありません。\n\
         \x20 • そのサインインでは、あなたが Slack でできることが何でもできます。agentgw がするのは、\n\
         \x20   To-do を入れることと、自分で入れた To-do の片付けだけです。\n\
         \x20 • サインイン情報は、このマシンのファイルに保存します。ここで動く Claude は同じユーザーなので、\n\
         \x20   読もうと思えば読めます。\n\
         \x20 自分だけが使うマシンで、会社やワークスペースの決まりに反しない時だけ使ってください。\n\
         \n\
         {how}\n\
         いつでもやめられます。やめると、保存したサインイン情報も消えます。もう入っている To-do は残ります。\n\
         サインイン自体は、サインインしたブラウザで Slack からサインアウトするまで、Slack の側で有効です。\n"
    )
}

/// The offer, for someone who hasn't turned it on. Saying no changes nothing.
async fn offer(dir: &StateDir, gateway: &Gateway) -> i32 {
    println!("{}", explain());
    terminal::forget_typed();
    if !terminal::yes(&crate::t!("Use your Slack To-do list?", "Slack の To-do を使いますか?"), false) {
        let on = crate::cli::command("todos");
        println!("{}", crate::t!("Left off. To turn it on later: {on}", "使わないままにしました。後で使う時: {on}"));
        return 0;
    }
    sign_in(dir, gateway).await
}

/// The same offer at the end of the installation, right after `owner` finished in Slack.
pub async fn offer_after_setup(dir: &StateDir) {
    if !channels_from(setting(dir, SETTING).as_deref()).is_empty() {
        return;
    }
    match Gateway::here(dir) {
        Ok(gateway) => {
            offer(dir, &gateway).await;
        }
        Err(why) => eprintln!("{why}"),
    }
}

/// Take the sign-in, check it, save it, and show that it works.
async fn sign_in(dir: &StateDir, gateway: &Gateway) -> i32 {
    let Some((login, person)) = take(dir, gateway).await else {
        let again = crate::cli::command("todos");
        println!("{}", crate::t!("Nothing was changed. To try again: {again}", "何も変えていません。やり直す時: {again}"));
        return 1;
    };
    let (who, team) = (&person.name, &person.team);
    println!("{}", crate::t!("✓ Signed in as @{who} in {team}", "✓ {team} の @{who} としてサインインできました"));
    let before = Login::saved(dir);
    if let Err(e) = login.save(dir) {
        eprintln!("{}", crate::t!("Couldn't save the sign-in: {e}", "サインイン情報を保存できませんでした: {e}"));
        return 1;
    }
    let item = match trial(dir, gateway).await {
        Ok(item) => item,
        Err(why) => {
            // Not left half on: what was there before stays
            let _ = match before {
                Some(b) => b.save(dir),
                None => std::fs::remove_file(dir.join(LOGIN_FILE)),
            };
            eprintln!("{why}");
            return 1;
        }
    };
    // A list of channels someone wrote by hand is kept
    if channels_from(setting(dir, SETTING).as_deref()).is_empty()
        && let Err(e) = write_setting(dir, ALL)
    {
        eprintln!("{}", crate::t!("Couldn't write the setting: {e}", "設定を書けませんでした: {e}"));
        return 1;
    }
    println!("{}", crate::t!("✓ Slack To-dos are on. Nothing to restart.", "✓ Slack の To-do が使えるようになりました。再起動は要りません。"));
    println!("  {}", crate::t!(
        "If the sign-in ends one day, the bot tells you in Slack. To check it or sign in again: {}",
        "いつかサインインが切れたら、ボットが Slack で知らせます。状態を見る・サインインし直す時: {}",
        crate::cli::command("todos")
    ));
    println!("  {}", scope_line(&channels_from(setting(dir, SETTING).as_deref())));
    println!("  {}", turn_off_line());
    // Last, so that leaving here changes nothing but the trial
    println!("{}", crate::t!(
        "\nA trial To-do is in your Slack To-do list now. Have a look at it.",
        "\n試しの To-do を1つ、Slack の To-do に入れました。見てみてください。"
    ));
    terminal::forget_typed();
    super::prompt(&crate::t!("Then press Enter, and agentgw checks it off: ", "見たら Enter を押してください(agentgw が完了にして片付けます): "));
    match CurlWeb::new(dir).call(Call::Complete, Some(&item)).await {
        Ok(_) => println!("{}", crate::t!("✓ Checked off.", "✓ 完了にしました。")),
        Err(_) => println!("{}", crate::t!("Couldn't check it off; please do it in Slack.", "完了にできませんでした。Slack で完了にしてください。")),
    }
    0
}

/// A sign-in that Slack accepts and that is the Owner's. `None`: they gave up.
async fn take(dir: &StateDir, gateway: &Gateway) -> Option<(Login, Person)> {
    let team = &gateway.bot.team;
    if let Some(browser) = slack_browser::find() {
        println!("{}", crate::t!(
            "\nA browser window opens for this, separate from your own browser.\n\
             Sign in to {team} there, the way you usually do. The window closes by itself.\n\
             If Slack offers to open its app, choose to use Slack in the browser.",
            "\nこのための専用のブラウザのウィンドウが開きます(ふだんのブラウザとは別です)。\n\
             そこで {team} に、いつもどおりサインインしてください。終わると、ウィンドウは自動で閉じます。\n\
             「Slack アプリを開く」と出たら、「ブラウザで Slack を使う」を選んでください。"
        ));
        super::prompt(&crate::t!("Press Enter to open it: ", "Enter を押すと開きます: "));
        println!("{}", crate::t!("Waiting for you to sign in… (Ctrl-C stops)", "サインインを待っています…(Ctrl-C で中止)"));
        match slack_browser::sign_in(&browser, dir.path(), &gateway.bot.url, &gateway.bot.team_id).await {
            Ok(login) => match judge(&login, gateway) {
                Ok(person) => return Some((login, person)),
                Err(why) => println!("✗ {why}"),
            },
            Err(why) => println!("✗ {why}"),
        }
        if !terminal::yes(&crate::t!("Copy the sign-in from your own browser instead?", "代わりに、ふだんのブラウザからサインインをコピーしますか?"), true) {
            return None;
        }
    }
    println!("{}", paste_steps(team));
    // What was pasted so far: a slow connection can deliver one paste in two parts
    let mut so_far = String::new();
    loop {
        let more = terminal::hidden_paste(&crate::t!("Paste here (it is not shown; Ctrl-C stops): ", "ここに貼ってください(画面には出ません。Ctrl-C で中止): "))?;
        if more.is_empty() {
            continue;
        }
        so_far.push_str(&more);
        so_far.push('\n');
        match read_paste(&so_far) {
            Ok(login) => match judge(&login, gateway) {
                Ok(person) => return Some((login, person)),
                Err(why) => {
                    println!("✗ {why}");
                    so_far.clear();
                }
            },
            Err(why) => println!("✗ {why}"),
        }
    }
}

fn paste_steps(team: &str) -> String {
    crate::t!(
        "\nCopy your sign-in from the browser on your own computer.\n\
         Do this in Chrome, Edge or Firefox:\n\
         \n\
         \x20 1. Open https://app.slack.com and sign in to {team}. Use Slack in the browser, not in the app.\n\
         \x20 2. Press F12 (on a Mac: Option + Command + I). A panel opens. Choose \"Network\" at its top.\n\
         \x20 3. In the panel's \"Filter\" box, type  api/  and then click any channel in Slack. Rows appear.\n\
         \x20 4. Right-click any one of the rows → \"Copy\" → \"Copy as cURL\".\n\
         \x20    On Windows there are two, (cmd) and (bash): either one works. On Firefox: \"Copy Value\" first.\n\
         \x20 5. Come back here and paste. It is long; that is fine. agentgw picks out the two values it needs\n\
         \x20    and forgets the rest.\n\
         \n\
         It is your sign-in: paste it only here, never into Slack or a chat. And stay signed in to Slack in that\n\
         browser: signing out there ends this sign-in too.\n",
        "\n自分のパソコンのブラウザから、サインイン情報をコピーします。\n\
         Chrome・Edge・Firefox のどれかで、次のとおりにしてください。\n\
         \n\
         \x20 1. https://app.slack.com を開き、{team} にサインインする(アプリではなく、ブラウザの中で Slack を使います)。\n\
         \x20 2. F12 を押す(Mac は Option + Command + I)。開いた欄の上の「ネットワーク(Network)」を選ぶ。\n\
         \x20 3. その欄の「フィルタ(Filter)」に  api/  と入力してから、Slack でどれかチャンネルを押す。行が並びます。\n\
         \x20 4. どれか1行を右クリック →「コピー(Copy)」→「cURL としてコピー(Copy as cURL)」。\n\
         \x20    Windows では (cmd) と (bash) の2つが出ます。どちらでも構いません。Firefox は「値をコピー」の中にあります。\n\
         \x20 5. ここに戻って貼る。長い文ですが、そのままで大丈夫です。agentgw が要る2つの値だけを取り出し、\n\
         \x20    残りは捨てます。\n\
         \n\
         これはあなたのサインイン情報です。貼るのはここだけにして、Slack やチャットには貼らないでください。\n\
         また、そのブラウザで Slack からサインアウトすると、このサインインも切れます。サインインしたままにしてください。\n"
    )
}

/// The sign-in in a copied request, whatever shape the browser copied it in. Otherwise, what is missing.
pub fn read_paste(text: &str) -> Result<Login, String> {
    // Windows' (cmd) kind puts ^ in front of what cmd would read as its own, and breaks lines with it
    let text: String = text.replace("^\r\n", "").replace("^\n", "").replace('^', "");
    let last = |mark: &str, more: &str| {
        let from = &text[text.rfind(mark)?..];
        let end = from.find(|c: char| !(c.is_ascii_alphanumeric() || more.contains(c))).unwrap_or(from.len());
        // The mark alone (an explanation pasted by mistake: "xoxc-…") is no value
        (end > mark.len() + 10).then(|| from[..end].to_string())
    };
    let token = last("xoxc-", "-");
    // Copied by hand it may be decoded; Slack takes it encoded
    let cookie = last("xoxd-", "%+/=-_.").map(|c| match c.contains('%') {
        true => c,
        false => c.replace('+', "%2B").replace('/', "%2F").replace('=', "%3D"),
    });
    match (token, cookie) {
        (Some(token), Some(cookie)) => Ok(Login { token, cookie }),
        (Some(_), None) => Err(crate::t!(
            "Half of it is here, but not the cookie. Choose \"Copy as cURL\" (not \"Copy as fetch\" or \"Copy URL\"), and paste again.",
            "半分は入っていますが、Cookie がありません。「fetch としてコピー」や「URL をコピー」ではなく、「cURL としてコピー」を選んで、もう一度貼ってください。"
        )),
        (None, Some(_)) => Err(crate::t!(
            "Half of it is here, but not the token. This row doesn't carry it: right-click another one (conversations.… or client.… are good ones), and paste again.",
            "半分は入っていますが、トークンがありません。この行には入っていないので、別の行(conversations. や client. で始まる行など)を右クリックして、もう一度貼ってください。"
        )),
        (None, None) => Err(crate::t!(
            "There is no Slack sign-in in what you pasted. Right-click a row and choose \"Copy as cURL\" (not \"Copy URL\"). The browser must show app.slack.com, and \"Filter\" must say api/.",
            "貼られた物の中に、Slack のサインイン情報がありません。行を右クリックして、「URL をコピー」ではなく「cURL としてコピー」を選んでください。ブラウザで app.slack.com を開き、「フィルタ」を api/ にしておきます。"
        )),
    }
}

/// Slack accepts it, and it is the Owner's, in the bot's workspace.
fn judge(login: &Login, gateway: &Gateway) -> Result<Person, String> {
    let person = Person::check(login).map_err(|t| match t {
        Trouble::Unreachable(why) => slack::unreachable(&why),
        Trouble::Refused(e) => crate::t!(
            "Slack says this sign-in has ended or is incomplete ({e}). Reload Slack in the browser, and copy a new row.",
            "Slack が、このサインインは切れているか欠けていると答えました({e})。ブラウザで Slack を読み込み直して、新しい行をコピーしてください。"
        ),
    })?;
    whose(&person, &gateway.bot, &gateway.owner).map(|()| person)
}

fn whose(person: &Person, bot: &Bot, owner: &str) -> Result<(), String> {
    let (theirs, ours, name) = (&person.team, &bot.team, &person.name);
    if person.id == owner {
        return Ok(());
    }
    if person.team_id != bot.team_id {
        return Err(crate::t!(
            "This sign-in is for the workspace {theirs}, but the bot is in {ours}. Open {ours} in the browser, and copy from there.",
            "これはワークスペース {theirs} のサインインですが、ボットがいるのは {ours} です。ブラウザで {ours} を開いて、そこからコピーしてください。"
        ));
    }
    Err(crate::t!(
        "This is the sign-in of @{name}, who isn't the bot's owner. The To-dos go to the owner's list, so the owner has to sign in.",
        "これは @{name} のサインインで、ボットの Owner ではありません。To-do は Owner の一覧に入るので、Owner 本人がサインインしてください。"
    ))
}

/// One To-do, for real: the bot writes to the Owner, and the message goes into their list. The caller
/// checks it off once they have seen it.
async fn trial(dir: &StateDir, gateway: &Gateway) -> Result<Item, String> {
    let words = crate::t!(
        "✅ This is a trial To-do from `agentgw todos`. Posts that need you will show up in your To-do list like this one. The command checks it off when you press Enter there; if it stays in your list, check it off yourself.",
        "✅ `agentgw todos` が入れた、試しの To-do です。これからは、あなたに用がある投稿が、このように To-do に入ります。端末で Enter を押すと、完了になります。一覧に残ったままなら、自分で完了にしてください。"
    );
    let (channel, ts) = slack::write_to(&gateway.bot_token, &gateway.owner, &words).map_err(|t| slack::bot_advice(&t))?;
    let item = Item { channel, thread_ts: ts.clone(), ts };
    let web = CurlWeb::new(dir);
    web.call(Call::Add, Some(&item)).await.map_err(|e| {
        slack::take_back(&gateway.bot_token, &item.channel, &item.ts);
        let (WebError::SignedOut(e) | WebError::Failed(e)) = e;
        crate::t!(
            "✗ You are signed in, but Slack didn't take a To-do ({e}). The To-do list may not be available in this workspace, or Slack has changed how it works. Slack To-dos stay as they were.",
            "✗ サインインはできましたが、To-do を入れられませんでした({e})。このワークスペースで To-do が使えないか、Slack の作りが変わった可能性があります。Slack の To-do の設定は、元のままです。"
        )
    })?;
    Ok(item)
}

fn write_setting(dir: &StateDir, value: &str) -> std::io::Result<()> {
    let path = dir.join(".env");
    let before = std::fs::read_to_string(&path).unwrap_or_default();
    let after = crate::state_dir::set_env_keys(&before, &[(SETTING, value.to_string())]);
    crate::state_dir::write_atomic_mode(&path, &after, Some(0o600))
}

/// `agentgw todos off`.
fn turn_off(dir: &StateDir) -> i32 {
    if let Some(why) = not_here(&dir.load_env().unwrap_or_default().into_iter().collect()) {
        eprintln!("{why}");
        return 1;
    }
    let was_on = !channels_from(setting(dir, SETTING).as_deref()).is_empty();
    let had = dir.join(LOGIN_FILE).exists();
    if !was_on && !had {
        println!("{}", crate::t!("Slack To-dos are off; there is nothing to turn off.", "Slack の To-do は、今は使っていません。やめる物はありません。"));
        return 0;
    }
    let gone = match std::fs::remove_file(dir.join(LOGIN_FILE)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    };
    if let Err(e) = gone.and_then(|()| write_setting(dir, "off")) {
        eprintln!("{}", crate::t!("Couldn't turn them off: {e}", "やめる設定にできませんでした: {e}"));
        return 1;
    }
    let on = crate::cli::command("todos");
    println!("{}", crate::t!(
        "✓ Slack To-dos are off, and the saved sign-in is deleted from this machine. To-dos already in your list stay there; check them off yourself.\n  \
         The sign-in itself still works at Slack until you sign out in the browser you copied it from. No need to, unless you want to end it.\n  \
         To turn them on again: {on}",
        "✓ Slack の To-do をやめ、保存していたサインイン情報をこのマシンから消しました。もう入っている To-do は一覧に残るので、自分で完了にしてください。\n  \
         そのサインイン自体は、コピー元のブラウザで Slack からサインアウトするまで、Slack の側では有効です。終わらせたい時だけ、サインアウトしてください。\n  \
         また使う時: {on}"
    ));
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "xoxc-111111111111-222222222222-333333333333-0123456789abcdef";
    const COOKIE: &str = "xoxd-AbCdEf%2BgHiJkL%2FmNoPqR%3D%3D";

    fn ok(text: &str) {
        let got = read_paste(text).unwrap_or_else(|e| panic!("{e}\n{text}"));
        assert_eq!((got.token.as_str(), got.cookie.as_str()), (TOKEN, COOKIE), "{text}");
    }

    #[test]
    fn a_copied_request_is_read_in_every_shape_browsers_copy() {
        // Chrome and Edge, (bash): the form is one long string, the cookies one -b
        ok(&format!(
            "curl 'https://acme.slack.com/api/conversations.view?slack_route=T1' \\\n  -H 'accept: */*' \\\n  -b 'b=.1; d={COOKIE}; d-s=17; lc=17' \\\n  --data-raw $'------WebKitFormBoundaryX\\r\\nContent-Disposition: form-data; name=\"token\"\\r\\n\\r\\n{TOKEN}\\r\\n------WebKitFormBoundaryX--\\r\\n'"
        ));
        // Chrome and Edge on Windows, (cmd): as their developer tools write it
        let cmd = format!(
            "curl --url ^\"https://acme.slack.com/api/client.counts^\" ^\n  -b ^\"b=.1; d={}; lc=17^\" ^\n  -H ^\"User-Agent: Mozilla/5.0 ^(X11^)^\" ^\n  --data-raw ^\"------WebKitX^\n\nContent-Disposition: form-data; name=^\"^\"token^\"^\"^\n\n^\n\n{TOKEN}^\n\n------WebKitX--^\n\n^\"",
            COOKIE.replace('%', "^%^")
        );
        ok(&cmd);
        // As the clipboard has it on Windows, and as a terminal passes a paste on
        ok(&cmd.replace('\n', "\r\n"));
        ok(&cmd.replace('\n', "\r"));
        // Firefox: cookies in a header
        ok(&format!("curl 'https://edgeapi.slack.com/cache/T1/users/list' -X POST -H 'Cookie: b=x; d={COOKIE}; x=y' --data-raw '{{\"token\":\"{TOKEN}\"}}'"));
        // PowerShell's
        ok(&format!("$session.Cookies.Add((New-Object System.Net.Cookie(\"d\", \"{COOKIE}\", \"/\", \".slack.com\")))\r\n-Body \"token={TOKEN}\""));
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
    fn a_decoded_cookie_is_encoded_again() {
        let got = read_paste(&format!("{TOKEN}\nxoxd-AbCdEf+gHiJkL/mNoPqR==")).unwrap();
        assert_eq!(got.cookie, COOKIE);
    }

    #[test]
    fn what_is_missing_is_named() {
        assert!(read_paste(&format!("fetch('https://x', {{ body: '{TOKEN}' }})")).err().unwrap().contains("not the cookie"));
        assert!(read_paste(&format!("curl 'https://x' -b 'd={COOKIE}'")).err().unwrap().contains("not the token"));
        assert!(read_paste("ls -la").err().unwrap().contains("no Slack sign-in"));
        assert!(read_paste("token (xoxc-…) and cookie (xoxd-…)").err().unwrap().contains("no Slack sign-in"));
    }

    #[test]
    fn a_new_paste_wins_over_an_older_one() {
        let old = "xoxc-999999999999-0 xoxd-oldoldoldoldold%3D";
        ok(&format!("{old}\n{TOKEN} {COOKIE}"));
    }

    #[test]
    fn only_the_owners_sign_in_is_taken() {
        let bot = Bot { team: "Acme".into(), team_id: "T1".into(), ..Default::default() };
        let p = |id: &str, team: &str| Person { id: id.into(), name: "alice".into(), team: team.into(), team_id: team.into() };
        assert_eq!(whose(&p("U1", "T1"), &bot, "U1"), Ok(()));
        assert!(whose(&p("U2", "T1"), &bot, "U1").unwrap_err().contains("isn't the bot's owner"));
        assert!(whose(&p("U9", "T9"), &bot, "U1").unwrap_err().contains("workspace T9"));
    }

    fn dir(name: &str) -> StateDir {
        let p = std::env::temp_dir().join(format!("agentgw-todos-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        StateDir::at(p)
    }

    #[test]
    fn off_deletes_the_sign_in_and_keeps_the_other_settings() {
        let dir = dir("off");
        dir.write_atomic(".env", "SLACK_BOT_TOKEN=x\nAGENTGW_OWNER_TODOS=C1,C2\n").unwrap();
        Login { token: TOKEN.into(), cookie: COOKIE.into() }.save(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(dir.join(LOGIN_FILE)).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(turn_off(&dir), 0);
        assert!(Login::saved(&dir).is_none() && !dir.join(LOGIN_FILE).exists());
        assert_eq!(std::fs::read_to_string(dir.join(".env")).unwrap(), "SLACK_BOT_TOKEN=x\nAGENTGW_OWNER_TODOS=off\n");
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
