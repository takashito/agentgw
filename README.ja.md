<div align="center">

<h1>agentgw</h1>

<p><b>手持ちのすべてのマシンで動く Claude Code を、Slack から操作。ターミナルを開きっぱなしにする必要も、tmux や cmux で画面を切り替える必要もありません。</b></p>

[![Release](https://img.shields.io/github/v/release/takashito/agentgw?style=flat-square&labelColor=black)](https://github.com/takashito/agentgw/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-green?style=flat-square&labelColor=black)](LICENSE)
[![Platform](https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows-lightgrey?style=flat-square&labelColor=black)](#動作要件)
[![Built with Rust](https://img.shields.io/badge/built%20with-Rust-dea584?style=flat-square&labelColor=black&logo=rust)](https://www.rust-lang.org/)

[クイックスタート](#クイックスタート) · [Slack アプリ](#slack-アプリの設定) · [マシンの追加](#マシンの追加) · [コマンド](#slack-コマンド) · [ホーム](#ボットのホーム-全部のスレッドを一目で見る) · [定期タスク](#定期タスク) · [セキュリティ](#セキュリティ) · [English](README.md)

</div>

agentgw は、1つの Slack ボットと、手持ちの各マシンの Claude Code をつなぎます。チャンネルに投稿すると、**そのチャンネルを担当するマシン**のプロジェクトのフォルダで Claude Code のエージェントが起動し、スレッドで返信します。

<p align="center">
  <img src="assets/thread.ja.svg" width="780" alt="Slack のスレッド: agentgw に不安定なテストの修正を依頼すると、Claude Code が実行したツールが進捗として表示され、Allow / Deny ボタン付きの許可確認を経て、エージェントが修正内容を返信する。">
</p>

## なぜ agentgw なのか

各マシンで**公式の Claude Code CLI** をそのまま動かします。Claude Code の Remote Control、Slack で使う Claude Tag と比べると:

| | Remote Control | Claude Tag | agentgw |
|---|:---:|:---:|:---:|
| 🖥️ 自分のマシンで動く。手元のファイル・ツール・MCP サーバーを使える | ✅ | — ¹ | ✅ |
| 💬 Slack のスレッドで操作。返信で指示、途中で停止 | — | ✅ | ✅ |
| ✏️ Slack の投稿を編集すると、その指示でやり直す | — | — | ✅ |
| 🚀 マシンごとに常駐1つで、全部のプロジェクトのフォルダを受け持つ | 一部 ² | — | ✅ |
| ↩️ 古いスレッドに返信すれば、何日後でも、再起動の後でも再開 | 一部 ³ | ✅ | ✅ |
| 👤 Pro・Max のプランで使える | ✅ | — | ✅ |

<sub>¹ Team・Enterprise のプランでは、会社のサーバーで Claude Tag を動かせます([Self-hosted environments](https://code.claude.com/docs/en/self-hosted-environments)、公開ベータ)。自分のパソコンで手元のファイルを使う物ではありません。<br>
² 端末の `claude remote-control` が受け持つのは、1つのフォルダです。Desktop アプリでは、アプリを開いている間、登録したフォルダを選べます。<br>
³ Remote Control が止まった後は、先にそのマシンで起動か再開をします。`claude remote-control` の会話を戻せるのは、約4時間までです。<br>
2026-12-26 に[公式の文書](https://code.claude.com/docs/en/remote-control)で確かめました。</sub>

## 機能

<table>
<tr>
<td width="33%" valign="top">

🧵 **1スレッド = 1セッション**<br>
`tmux` 上の本物の Claude Code。再起動・更新をまたいで続く

</td>
<td width="33%" valign="top">

🔗 **複数マシンを1つの Slack アプリで**<br>
`agentgw add-machine user@host` で追加。ポート開放は不要

</td>
<td width="33%" valign="top">

👀 **進み具合をその場で表示**<br>
1ターン1メッセージを、ツールの実行に合わせて更新

</td>
</tr>
<tr>
<td width="33%" valign="top">

🏠 **[全部のスレッドを一目で](#ボットのホーム-全部のスレッドを一目で見る)**<br>
ボットのホームに、作業中・返事待ち・完了のスレッドが並ぶ。日ごとの完了件数が分かるカレンダー付き

</td>
<td width="33%" valign="top">

⏰ **[定期タスク](#定期タスク)**<br>
「平日の 9:00 に、昨日の Issue をまとめて」と頼むだけ

</td>
<td width="33%" valign="top">

🔎 **[新しい物がある時だけ起動](#新しい物がある時だけ-claude-を起こす)**<br>
定期タスクに確認プログラムを付けると、新しい物がある時だけ Claude が動く。無ければトークンも使わない

</td>
</tr>
<tr>
<td width="33%" valign="top">

🔐 **許可はボタンで**<br>
スレッドに **Allow** / **Deny**

</td>
<td width="33%" valign="top">

📌 **[Slack の To-do に入れる](#slack-の-to-do-に入れる)**<br>
自分への質問や、確認してほしい物を To-do に(任意の設定)

</td>
<td width="33%" valign="top">

🎛️ **チャットから操作**<br>
モデル・effort・モード・compact・使用量

</td>
</tr>
<tr>
<td width="33%" valign="top">

🔔 **ボットも作業を始められる**<br>
CI の警告から調査を始める

</td>
<td width="33%" valign="top">

🔑 **マシンごとのサインイン**<br>
切れたら知らせる。`login` でやり直す

</td>
<td width="33%" valign="top">

📦 **バイナリ1つ**<br>
`launchd`・`systemd`・タスクスケジューラのサービス

</td>
</tr>
</table>

## 仕組み

```mermaid
flowchart TB
    S(["💬 Slack"]) <-->|Socket Mode| P["🏠 agentgw ゲートウェイ"]
    P --> WP["🤖 Claude Code<br/>(tmux)"]
    P <-.->|外向きの WebSocket| C1["🖥️ マシン: build-box"]
    P <-.->|ssh トンネル| C2["🖥️ マシン: homelab"]
    C1 --> W1["🤖 Claude Code<br/>(tmux)"]
    C2 --> W2["🤖 Claude Code<br/>(tmux)"]
```

1. **チャンネルかスレッドに投稿します。**
2. **ゲートウェイ**が Slack から受け取り、そのチャンネルを担当するマシンに渡します(担当が無ければ自分で処理)。
3. **担当マシン**がスレッドのエージェントに渡します。まだ無ければ、チャンネルのフォルダで起動します。
4. **エージェント**が agentgw の MCP ツールで返信します。

<details>
<summary>詳しく: MCP サーバーとトークン</summary>

- エージェントが使える MCP サーバーは、そのマシンで普通に `claude` を起動したときと同じです(ユーザー設定、プラグイン、claude.ai のコネクタ、フォルダの `.mcp.json`)。これに agentgw の MCP サーバーが加わります。`.mcp.json` のサーバーは確認なしで承認されます(確認ダイアログが出るとエージェントが止まるためです)。
- Slack のイベントを読むのはゲートウェイだけです。ほかのマシンは接続時に bot トークンを受け取り、メモリ上にだけ持ちます。app トークンがゲートウェイの外に出ることはありません。

</details>

## 動作要件

- 💻 **OS** — ゲートウェイ: macOS か Linux。マシン: macOS、Linux、[Windows](#windows-マシン)。ビルド済みは Apple Silicon Mac、x86_64 Linux、Windows(ARM64 / x86_64)
- 🤖 **Claude Code** — ゲートウェイでは、無ければインストーラが入れるかどうかを尋ね、サインインは Slack からします。Windows のマシンでは、無ければインストーラが入れ、サインインは Slack からできます。ほかのマシンには、先に[インストール](https://docs.claude.com/ja/docs/claude-code)してサインインしておきます
- 🪟 **tmux** — 無ければインストーラが入れます(Windows では [psmux](https://github.com/marlocarlo/psmux))
- 💬 **Slack** — アプリを作れるワークスペース

## クイックスタート

```mermaid
flowchart LR
    A["1️⃣ Slack アプリ<br/>を作る"] --> B["2️⃣ インストールして<br/>トークンを貼る"] --> C["3️⃣ セットアップコードを送り<br/>Claude にサインイン"] --> D["4️⃣ ボットに<br/>話しかける"]
```

**1️⃣ Slack アプリを作る**

[![Slack アプリを作る](https://img.shields.io/badge/Slack_アプリを作る-4A154B?style=for-the-badge&logo=slack&logoColor=white)](https://api.slack.com/apps?new_app=1&manifest_json=%7B%22%5Fmetadata%22%3A%7B%22major%5Fversion%22%3A1%2C%22minor%5Fversion%22%3A1%7D%2C%22display%5Finformation%22%3A%7B%22background%5Fcolor%22%3A%22%23262626%22%2C%22description%22%3A%22Run%20Claude%20Code%20on%20your%20own%20machines%20and%20drive%20it%20from%20Slack%22%2C%22name%22%3A%22agentgw%22%7D%2C%22features%22%3A%7B%22agent%5Fview%22%3A%7B%22agent%5Fdescription%22%3A%22Run%20Claude%20Code%20on%20your%20own%20machines%20and%20drive%20it%20from%20Slack%22%7D%2C%22app%5Fhome%22%3A%7B%22home%5Ftab%5Fenabled%22%3Atrue%2C%22messages%5Ftab%5Fenabled%22%3Atrue%2C%22messages%5Ftab%5Fread%5Fonly%5Fenabled%22%3Afalse%7D%2C%22bot%5Fuser%22%3A%7B%22always%5Fonline%22%3Atrue%2C%22display%5Fname%22%3A%22agentgw%22%7D%7D%2C%22oauth%5Fconfig%22%3A%7B%22scopes%22%3A%7B%22bot%22%3A%5B%22app%5Fmentions%3Aread%22%2C%22assistant%3Awrite%22%2C%22channels%3Ahistory%22%2C%22channels%3Aread%22%2C%22channels%3Awrite%2Einvites%22%2C%22channels%3Awrite%2Etopic%22%2C%22chat%3Awrite%22%2C%22files%3Aread%22%2C%22files%3Awrite%22%2C%22groups%3Ahistory%22%2C%22groups%3Aread%22%2C%22im%3Ahistory%22%2C%22im%3Aread%22%2C%22im%3Awrite%22%2C%22mpim%3Ahistory%22%2C%22mpim%3Aread%22%2C%22reactions%3Aread%22%2C%22reactions%3Awrite%22%2C%22users%3Aread%22%5D%2C%22user%22%3A%5B%22todos%3Aread%22%2C%22todos%3Awrite%22%5D%7D%7D%2C%22settings%22%3A%7B%22event%5Fsubscriptions%22%3A%7B%22bot%5Fevents%22%3A%5B%22agent%5Fsession%5Fstopped%22%2C%22agent%5Fsession%5Ftitle%5Fchanged%22%2C%22app%5Fmention%22%2C%22app%5Fhome%5Fopened%22%2C%22member%5Fjoined%5Fchannel%22%2C%22message%2Echannels%22%2C%22message%2Egroups%22%2C%22message%2Eim%22%2C%22message%2Empim%22%2C%22reaction%5Fadded%22%2C%22reaction%5Fremoved%22%5D%7D%2C%22interactivity%22%3A%7B%22is%5Fenabled%22%3Atrue%7D%2C%22socket%5Fmode%5Fenabled%22%3Atrue%2C%22token%5Frotation%5Fenabled%22%3Afalse%7D%7D)

ワークスペースを選び、**Next** → **Create** と押します。設定は全部入っています。アプリのページは開いたままにしておいてください。トークンがそのページのどこにあるかは、インストーラが案内します。

**2️⃣ インストールする** — 最初はゲートウェイ(常に動いている Mac か Linux のマシン。自宅サーバー、NAS、小さな VM など)に入れます。1行を貼るだけです。

🍎 **macOS** / 🐧 **Linux** — そのマシンの端末か、ssh でつないだ先で:

```sh
curl -fsSL https://raw.githubusercontent.com/takashito/agentgw/main/scripts/install.sh | AGENTGW_LANG=ja sh
```

🪟 **Windows** — 追加のマシンとしてだけ使えます。ゲートウェイが動いてから入れます([先に要る物](#windows-マシン))。**管理者として実行**で開いた PowerShell で(画面の文は英語です):

```powershell
irm https://raw.githubusercontent.com/takashito/agentgw/main/scripts/install.ps1 | iex
```

ゲートウェイでは、画面の案内のとおりに1つずつ進めます(途中で、そのマシンのパスワードを `sudo` のために尋ねられることがあります)。tmux が無ければ入り、Claude Code が無ければ、入れるかを尋ねられます。このマシンの役割を尋ねられたら、Enter(ゲートウェイ)を押します。続けて、アプリのページにあるトークンを尋ねられます。

| | アプリのページのどこにあるか | 始まり |
|---|---|---|
| **ボットのトークン** | **OAuth & Permissions** → **Install to** *ワークスペース名* → **Allow**(許可する)→ *Bot User OAuth Token* をコピー | `xoxb-` |
| **ユーザーのトークン**(任意) | 同じページ → *User OAuth Token* をコピー(見当たらない時は[前に作ったアプリ](#slack-の-to-do-に入れる)です)。[Slack の To-do](#slack-の-to-do-に入れる) を設定するために必要です。Enter でスキップできます | `xoxp-` |
| **アプリのトークン** | **Basic Information** → *App-Level Tokens* → **Generate Token and Scopes** → 好きな名前 → **Add Scope** → `connections:write` → **Generate** → コピー | `xapp-` |

トークンは、貼るたびに Slack に確かめます。違っていれば、理由を出してもう一度尋ねます。

**3️⃣ Owner になる** — agentgw が動き始めると、インストーラがリンクと**セットアップコード**を出して待ちます。リンク(ボットとの DM)を開いて、コードを送ります。ボットが、**自分の** Claude アカウントにサインインするリンクを返すので、サインインして出てきたコードを同じスレッドに貼ります。以後、作業を始められるのは自分だけです(ゲートウェイの Claude Code がサインイン済みでも、ボットの Owner を決めるために、このサインインを1回だけします)。

**4️⃣ 話しかける** — ボットに DM を送ります。新しいメッセージごとに、別のスレッドと別のセッションになります。プロジェクトで使う時は、チャンネルを作ってボットを追加し、`@agentgw route ~/プロジェクトのフォルダ` でフォルダを決めます。チャンネルでは、頼むたびにボットをメンションします。

<details>
<summary>詳しく: ゲートウェイの選び方、API キー、ソースからのビルド</summary>

- **ゲートウェイ:** すべての通信が通るので、眠るとすべてのマシンが応答しなくなります。持ち歩くノート PC は、マシンの1つにするのがおすすめです。スリープ中は切れ、起きるとつながり直します。
- **途中でインストーラを閉じた時:** セットアップコードが出る前なら、インストールのコマンドをもう一度実行すると、続きから進めます。出た後なら、agentgw はもう動いています。`~/.local/bin/agentgw next-steps` で、リンクとセットアップコードをもう一度出せます。
- **`agentgw: command not found` と出る時:** 本体は `~/.local/bin/agentgw` です。このとおりに打つか、マシンにログインし直してください(多くの環境では、その後は短い名前で使えます)。
- **`curl: command not found` と出る時:** 先に curl を入れます(Debian・Ubuntu では `sudo apt install curl`)。
- **`sudo`:** そのマシンのパスワードを尋ねられることがあります。tmux を入れる時と、Linux でログアウト後も agentgw を動かし続けるためです。
- **中身を見てから実行する時:** ダウンロードして、読んでから、そのファイルを実行します。

  ```sh
  curl -fsSLO https://raw.githubusercontent.com/takashito/agentgw/main/scripts/install.sh
  less install.sh
  AGENTGW_LANG=ja sh install.sh
  ```

- **API キー:** マシンの Claude Code に API キーが設定されていれば、エージェントはそれを使います。agentgw 自体はモデルの認証情報を扱いません。
- **ソースからビルドする:**

  ```bash
  git clone https://github.com/takashito/agentgw.git && cd agentgw
  cargo build --release
  ./scripts/install.sh --from target/release/agentgw
  ```

</details>

## Slack アプリの設定

上のボタンを押すと、Slack の「Create an app from a manifest」画面が、[`slack-app-manifest.json`](slack-app-manifest.json) の内容が入った状態で開きます。インストーラも同じリンクを出します。

<details>
<summary>手動で設定する場合</summary>

[api.slack.com/apps](https://api.slack.com/apps) で **From a manifest** を選び、[`slack-app-manifest.json`](slack-app-manifest.json) を貼り付けます。次の4つは、漏れていてもエラーが出ないまま動かなくなります。

- **Socket Mode** を有効にする(agentgw は外から接続を受ける口を公開しません)
- **Interactivity** を有効にする(Socket Mode でも必要。無効だと Allow / Deny ボタンが届きません)
- **App Home → Messages Tab** を有効にし、読み取り専用にしない(無効だとボットに DM を送れません)
- **App Home → Home Tab** を有効にする(無効だとボットの[ホーム](#ボットのホーム-全部のスレッドを一目で見る)が出ません)

</details>

## マシンの追加

```mermaid
flowchart LR
    A["⌨️ add-machine user@host<br/>📦 ssh でバイナリを送る"] --> C{"🔌 直接つながる?<br/>Tailscale、LAN"}
    C -->|応答あり| E["✅ 接続"]
    C -->|なし| D["🚇 ゲートウェイから<br/>ssh トンネル"] --> E
```

ゲートウェイで:

```bash
agentgw add-machine user@host                   # ssh で届くホストならどれでも(~/.ssh/config の別名も可)
agentgw add-machine user@host --name build-box  # マシン名を付ける(既定はホスト名)
```

担当させたいチャンネルでボットをメンションし、`route build-box:~/dev/app` と入力します。各マシンの接続方式は、ゲートウェイの `agentgw status` で見られます。

<details>
<summary>詳しく: オプション、接続経路の決め方</summary>

```bash
agentgw add-machine user@host -i ~/.ssh/id_ed25519  # 使う秘密鍵
agentgw add-machine user@host -p                # ssh のパスワード認証を使う(入力は1回だけ)
agentgw add-machine user@host -n                # 前回の経路を使わず、測り直す
```

- `add-machine` は相手の OS に合うバイナリを送り、サービスを入れて起動し、**接続できるまで見届けます**。あとでもう一度実行すると、そのマシンをゲートウェイと同じ版に揃えます。
- **接続経路は実測で決めます。** 候補をすべて同時に、マシン側から試し、そこでゲートウェイ自身が応答するかを見ます(トークン無しの `/status` に `unauthorized` を返すのはゲートウェイだけです)。応答した経路を順に設定し、最初に接続できた物を使います(ssh トンネルは最後)。使った経路は記録され、次回はそこから試します。`-n` で測り直します。
- 複数の経路が使える場合は、どれを使うか尋ねます。
- ゲートウェイは最初はループバックだけで待ち受け、マシンに必要なアドレスだけを `add-machine` が開きます。

</details>

### チャンネルの割り当て替えとマシンの削除

```bash
agentgw route C0123456789 build-box:~/dev/app   # チャンネル(ID か #名前)をマシンとフォルダに割り当てる
agentgw unroute '#old-project'                  # 割り当てを外す(以後はゲートウェイが受け持つ)
agentgw remove-machine build-box                # もう無いマシンを、チャンネルの割り当てごと消す
```

どれも、まず何が変わるかを表示するだけです。実行するには `--yes` を付けます。

<details>
<summary>詳しく</summary>

- `route` は、そのマシンにフォルダがあるかを先に確かめます。動いているスレッドは、いまのマシンに残ります。
- `remove-machine` は接続中のマシンを断ります。消したマシンがまた接続しても、元のチャンネルは戻りません。

</details>

### Windows マシン

Windows はマシンとして使えます(ゲートウェイにはできません)。`add-machine user@host` ではなく、PC の上で入れます。

```mermaid
flowchart LR
    A["🪟 PC: 管理者の PowerShell<br/>1行のインストーラ"] --> B["🏠 ゲートウェイ<br/>add-machine --print win-box"] -->|"🔑 接続文字列<br/>(人に見せない)"| C["🪟 PC<br/>貼る"] --> D["💬 Slack<br/>route win-box:C:\path"]
```

先に要る物: 動いているゲートウェイと、ゲートウェイと PC の両方に入れた [Tailscale](https://tailscale.com/download)(またはゲートウェイの公開のアドレス)。ほかに PC に要る Claude Code と [psmux](https://github.com/psmux/psmux)(Claude を裏で動かし続けるためのプログラム)は、無ければインストーラが入れます。

PC で PowerShell を**管理者として実行**で開き、次の1行を貼ります。インストーラが名前を尋ね、ゲートウェイで実行するコマンドを出します。そのコマンドで出た接続文字列を貼ります。

```powershell
irm https://raw.githubusercontent.com/takashito/agentgw/main/scripts/install.ps1 | iex
```

続けて、PC の起動時に agentgw を動かすために、Windows のアカウントのパスワード(PIN ではありません)を尋ねられます。パスワードの無いアカウントなら、空のまま OK を押します。**Done** と出たら、ゲートウェイの `~/.local/bin/agentgw status` に PC が並びます。使う時は、ボットのいる Slack のチャンネルで `@agentgw route win-box:C:\path\to\project` と書きます。PC の Claude Code がまだサインインしていなければ、続けて同じチャンネルで `@agentgw login` と書きます。ボットがサインインのリンクを返すので、開いて出てきたコードを同じスレッドに貼ります。

<details>
<summary>詳しく: 動作要件、サービス、シェル</summary>

- **動作要件:** Windows 10 22H2(x86_64)か Windows 11(ARM64 / x86_64)。インターネットにつながること。Tailscale 経由か `AGENTGW_LINK_PUBLIC_URL` でゲートウェイに届くこと。受信ポートは開けません。
- **インストーラ:** Windows PowerShell 5.1 と PowerShell 7 のどちらでも動きます。psmux 3.4.0(psmux の GitHub のリリースから `%LOCALAPPDATA%\psmux` へ。チェックサムを照合)と Claude Code(Anthropic の公式のインストーラ `https://claude.ai/install.ps1`)が無ければ、使っている Windows のアカウントに入れます。すでにある物はそのまま使います。`winget` と開発者モードは要りません。続けて、CPU に合うバイナリを落としてチェックサムを照合し、マシン名と接続文字列を尋ねて、サービスを登録します。
- **中身を見てから実行する時:** `irm https://raw.githubusercontent.com/takashito/agentgw/main/scripts/install.ps1 -OutFile install.ps1` でダウンロードし、`install.ps1` を読んでから、`powershell -ExecutionPolicy Bypass -File install.ps1` で実行します。
- **サービス:** タスクスケジューラのタスク `com.agentgw.bridge` として、誰もサインインしていなくても起動時から動きます。登録には管理者権限とアカウントのパスワード(ある場合)が要ります。パスワードはタスクスケジューラに渡すだけで、agentgw は保存しません。`restart`・`shutdown`・`start`・`status`・`uninstall`・`update` は macOS・Linux と同じです。以後の更新は `update` で届きます。
- **シェル:** Claude Code の Bash ツールは、Git Bash があればそれを使います。PowerShell ツールは PowerShell 7 があれば 7、無ければ Windows PowerShell 5.1 です。Microsoft Store 版の PowerShell 7 は、対話のサインインが無いと起動できないので使いません。見つかったシェルは `agentgw status` に出ます。

</details>

## Slack コマンド

ボットをメンションしてコマンドを続けるか、ボットが作業中のスレッドに書きます。`help` で全部を見られます。

| | コマンド | 内容 |
|---|---|---|
| 🛑 | `stop` | いまのターンを止める(🛑 のリアクションでも) |
| 👋 | `exit` · `bye` | このスレッドのエージェントを終える。次に書けば再開 |
| ✅ | `done` | スレッドを完了にして(先頭の投稿に ✅ が付く)、エージェントを終える。また書き込むと ✅ は外れる。Linear の Issue が開いていれば、先にエージェントが残りを確かめる(任意の設定) |
| 🗜️ | `compact` | 文脈を圧縮する |
| 🧠 | `model` · `effort` · `mode` | モデル・effort・権限のモード(`manual`・`plan`・`edit`・`auto`)を見る・変える |
| 📊 | `context`(`ctx`)· `usage`(`usg`)· `status` | 文脈の使用量・サブスクリプションの使用量・版とメモリと動いているセッション |
| 💻 | `resume` | このセッションを自分の端末で続けるコマンド |
| 📂 | `pwd` · `cd <パス>` · `cd <マシン>[:<パス>]` | このスレッドの作業場所・**このスレッド**をそのフォルダへ移す・そのマシンへ会話ごと移す |
| 🧭 | `route` · `route <パス>` · `route <マシン>[:<パス>]` | どのマシンがどのチャンネルを担当しているか・**このチャンネル**(またはこの DM)のフォルダを決める・マシンとフォルダを決める |
| 🖥️ | `machines` · `rename-machine <旧> <新>` | 全マシンの接続と版・接続中のマシンの名前を変える |
| 📋 | `channel` · `channel -a` | アーカイブしていないチャンネルと、それぞれのマシン・フォルダ・アカウント・動いているセッションの数・同じ一覧に、アーカイブしたチャンネルも「アーカイブ済み」と付けて足す |
| ⬆️ | `update [版]` | 最新のリリースを、ゲートウェイ、続いて各マシンに順に入れる |
| ⏰ | `schedules [ラベル]` | [定期タスク](#定期タスク)の一覧 |
| 🔥 | `warm on\|off [#チャンネル]` | このチャンネル(または名指ししたチャンネル)用のエージェントを先に起動しておく |
| 🔔 | `set-home` | 知らせ(オンライン・オフライン・エラー)をこのチャンネルに出す |
| 🤖 | `allow-bot @bot` · `remove-bot @bot` | ほかのボットの投稿でも作業を始める |
| 🔑 | `login [名前]` · `logout [名前]` | Claude のアカウントにサインインする(名前が無ければ、そのチャンネルが使うアカウント。チャンネルが別のアカウントを選んでいなければ `default`、DM では `default`。新しい名前ならアカウントが増える)・サインアウトして、そのアカウントで動いている会話を止める |
| 👤 | `account` · `account <名前>` | アカウントの一覧(メール・サインイン・使っているチャンネル・利用量)・このチャンネルの新しい会話を、そのアカウントで動かす |
| 🔁 | `account-change [ask-once\|ask-every\|ask-never]` | 別のアカウントに会話を移す前に聞くかを見る・決める |
| 🔄 | `restart` | agentgw を再起動する(新しい版を読み込む)。動いているエージェントは止まらない |
| ❓ | `help` · `?` | コマンドの一覧を出す |

<details>
<summary>詳しく: exit と done、cd と route、update、新しいチャンネル、account-change</summary>

- **`exit` と `done`** は、このスレッドがほかのチャンネルに出した依頼も閉じます(スレッドに一覧が1行出ます)。エージェントが動いている間の `done` は、先にエージェントに渡ります。エージェントが何かを頼んでいた場合は「やりました」と受け取って続けます。
- **`done` と Linear(任意の設定):** 名前が Linear の Issue 番号で始まるスレッド(`ABC-123 …`)では、`done` は先に Issue の状態を確かめます。
  - **Issue がまだ開いている:** エージェントが残りの仕事を確かめます。残りが無ければ、Issue を完了にして、スレッドも完了にします。残りがあれば、何が残っているかを伝え、スレッドは開いたままです。それでも終えるときは、その返事の最後の行のとおり、もう一度 `done` か「このまま終えて」と書きます。
  - **Issue がもう閉じている・Issue が無い:** すぐに完了にします。
  - **Linear を読めない(5秒を超えた時も):** 完了にして、Issue が開いたままかもしれないことを1行で伝えます。
  - **使うには:** Linear の API キーだけを、自分しか読めないファイルに入れ、そのファイルのパスをゲートウェイの `.env` に書きます(`AGENTGW_LINEAR_KEY_FILE=/path/to/key`。`~` は使えません)。再起動は要りません。Issue を完了にするには、エージェント自身も Linear を使える必要があります。
- **`cd` と `route`:** フォルダが無ければ、作るかをボタンで尋ねます。`route` で Yes を押すと、このスレッドで動いているセッションも移ります。DM は、`route` でフォルダを割り当てるまでゲートウェイのホームのフォルダで動きます。`route <ゲートウェイ>` で元に戻ります。
- **`update`:** ゲートウェイの端末で `agentgw update` でも同じです。リリースせずにビルドを試すには、`cargo dist` の後、リポのフォルダで `agentgw update local` を実行します。
- **新しいチャンネル:** マシンが決まっていないチャンネルにボットが入ると、そのチャンネルで Owner に、どのマシンに担当させるかを、マシンごとのボタンと **Later** で尋ねます。ゲートウェイしか接続していなければ、ゲートウェイが受け持ちます。エージェントが作った・入ったチャンネルは、そのエージェントのマシンが受け持ちます。
- **`account-change`:** チャンネルの Claude のアカウントを切り替えると、それより前の会話は前のアカウントで始めた物になります。Claude Code は、そうした会話を今のアカウントに写す前に聞きます。写すと、会話の履歴(Claude が読んだファイルを含む)がそのアカウントの組織に渡るためです。agentgw はその質問をボタン付きでスレッドに出します。`ask-once` では、あるチャンネルで **Continue** を押すと、そのチャンネルでほかの会話を同じアカウントに写す時は、聞かずに写して続けます(もうボタンが出ている物も含む)。別のアカウントに写す時は、もう一度聞きます。

</details>

## ボットのホーム: 全部のスレッドを一目で見る

自分の返事を待っているスレッドが、全部のチャンネルとマシンの分まとめて分かります。

<p align="center">
  <img src="assets/home-list.ja.svg" width="410" alt="ボットのホームの一覧: スレッドが、作業中、Owner の返事・許可待ち、確認待ち、完了(最近7日)の4つに分かれ、それぞれ最後のやり取りが新しい順に並ぶ。上に、押すと並べ方が替わるボタンと、絞り込むボタンがある。">
  <img src="assets/home-calendar.ja.svg" width="410" alt="ボットのホームのカレンダーで、月の欄の右の 📅 を押したところ: 日付ごとに完了した件数が並び、今週が選ばれていて、その週に完了したスレッドが、新しい順に下に並ぶ。">
</p>

- **開く:** Slack の **App** の欄でボットを選び、**ホーム** タブを押します。タブが無ければ、Slack アプリの設定で **App Home → Home Tab** をオンにします。
- **スレッドに移る:** 題名を押します。
- **並べ方を変える:** 最初は、最後に自分か Claude が書いたスレッドが上に来ます。一覧の上の **⇅ 新しい順** を押すとチャンネルごとになり、**⇅ チャンネルごと** を押すと戻ります。選んだ並べ方は、次に開いた時も変わりません。
- **スレッドを探す:** **絞り込む** を押すと、同じ場所に欄が出ます。スレッド名の一部を入れて Enter を押します。その名前のスレッドだけが並びます(カレンダーでも同じです)。絞り込んでいる間は、ボタンに入れた言葉が出ます。もう一度押すと解除されます。Enter を押さずにやめる時は、ほかのボタンを押すか、そのままにします。最後に打ってから10秒で欄が閉じ、元の一覧に戻ります。
- **スレッドを完了にする:** 🟡 **確認待ち** に入ったら、できた物を見て、スレッドに `done` と書きます。
- **自動で新しくなります:** 開いたままでも、変わるとふつう数秒で表示に出ます。スレッドに `done` と書くと、そのスレッドが「完了」に移ります。

<details>
<summary>詳しく: スレッドがどこに入るか</summary>

- 🔵 **作業中:** Claude か、その Claude が依頼した別の Claude が作業しています。答えていない質問がある時は、作業が終わると 🔴 に移ります。
- 🔴 **Owner の返事・許可待ち:** Claude から質問や許可の確認が来ているか(質問で終わる返事も含みます)、失敗して止まっています。スレッドに書き込むか、ボタンを押すまで残ります。質問の後も Claude が作業を続けている間は、🔵 に出ます。
- 🟡 **確認待ち:** Claude の作業が終わったか、`exit` で終えたスレッドです。`done` と書くまで残ります。
- ✅ **完了:** 最近7日に終わったスレッドです。
- **[定期タスク](#定期タスク)のスレッド:** 作業が終わると、自動で ✅ に移ります。Claude が返事を待っている間は移りません。自分が書き込んだ後は、`done` と書くまで残ります。
- **ほかの Claude の依頼で始まったスレッド**([Claude 同士の依頼](#claude-同士の依頼)): ふつうは一覧に出ません。代わりに、依頼元のスレッドが作業中や返事待ちとして並びます。失敗して止まった時は、依頼元に知らせます。
- **30分以上動きが無い作業と、オフラインのマシンの作業:** 質問があるスレッドは、作業中とは見なさず 🔴 に出ます。
- **Slack に投稿が残っていないスレッド:** 一覧には出ません。
- **行の時刻:** **⇅ 新しい順** では最後に自分か Claude が書いた時刻、**⇅ チャンネルごと** では今の状態になった時刻です。
- **絞り込みの範囲:** 一覧に出るスレッドの全部です(**残り〇件** の先も含みます)。打つのを止めて約0.5秒で一覧が絞り込まれ、その後の Enter で決まります。それより早い Enter は効かないので、欄の下に候補が出てから、もう一度押します。英字の大文字と小文字、全角と半角は区別しません。7日より前に完了したスレッドは、カレンダーにだけ出ます。

</details>

<details>
<summary>詳しく: カレンダー、見える人、前に作ったアプリ</summary>

- **カレンダー:** 開くと、今週完了したスレッドが並びます。ほかの週や月は、上の欄で選べます。欄の右の 📅 を押すと日付が出て、もう一度押すと隠れます。日付の右の数字は、その日に完了した件数です。下のスレッドは完了した時刻の新しい順で、チャンネルごとにも変えられます。日付を押すとその日だけになり、もう一度押すか **月全体** を選ぶと、月全体になります。土日は1つのボタンです。絞り込んでいる間は、当てはまるスレッドがある日が緑になり、選んだ日は [ ] で囲まれます。
- **完了の日:** `done` と書いた日です(定期タスクでは、作業が終わった日)。その後に書き込むと、次に `done` と書くまで、カレンダーから外れ、スレッドの先頭の ✅ も外れます。
- **自分のファイルをホームに出す:** **レポート** のボタンを足して、クラウドのフォルダなど、ほかの場所にあるファイルをリンクで並べられます。一覧を出すプログラムを作り、そのフルパスをゲートウェイの `.env` に `AGENTGW_HOME_FILES` として書きます。プログラムが出すのは `{"folders": [{"name": "reports", "files": [{"name": "a.html", "url": "https://…", "modified": "2026-12-29T06:00:00Z"}]}]}` の形です。agentgw は10分ごとと、**レポート** を押した時にこれを動かし、フォルダごとに新しい順で並べます。失敗した時は、前の一覧を残し、その上に知らせを出します。終了コード 11 は、サインインのやり直しが要るという意味です。
- **見える人:** スレッドが見えるのは Owner(セットアップコードを送った本人)だけです。ほかの人には、そのことを伝える1行が出ます。
- **オフラインのマシン:** 最後に分かった状態を、その時刻と一緒に出します。
- **前に作った Slack アプリ:** 0.86 より前に作ったアプリは、Home Tab がオフです。0.40 より前に作ったアプリは、**Event Subscriptions** に `app_home_opened` も足します。

</details>

### Slack の To-do に入れる

Claude からの質問、判断のお願い、できた物の確認を、自分の Slack の To-do にも入れられます。スレッドで返事をすると、To-do は完了になります。使わなくても構いません。対象は、ゲートウェイ自身が担当するチャンネルだけです。

ゲートウェイ(Slack につながるマシン)の端末で実行します。

- **始める:** `agentgw todos` を実行し、画面の案内のとおりに進めます。後でもう一度実行すると、動いているかを確かめられます。
- **やめる:** `agentgw todos off` を実行します。保存したトークンも消えます。

自分の To-do を見て変えられるトークンを使います。始める前に、下の「トークンでできることと、保存先」を見てください。

<details>
<summary>トークンでできることと、保存先</summary>

- **要る理由:** Slack の To-do は1人ずつの物で、ボットからは届きません。このトークン(ユーザーのトークン)があると、アプリが自分の代わりに動けます。できるのは、To-do を見ること(`todos:read`)と、足す・変えること(`todos:write`)の2つだけです。
- **agentgw がすること:** To-do を入れることと、自分で入れた物を完了にすることです。入れた物を探すために、一覧を読むことがあります。ほかの To-do は変えません。To-do を消す方法は、Slack がアプリに用意していません。
- **保存先:** ゲートウェイの `.env` です。ゲートウェイの Claude は、agentgw と同じユーザーとして動くので、このファイルを読み、To-do を見たり変えたりすることもできます。
- **同じアプリを入れるほかの人:** Slack の許可の画面に、同じ2つの権限が出ます。ゲートウェイにトークンが無ければ、agentgw は何もしません。
- **`agentgw todos off` の後:** ゲートウェイからは消えますが、Slack 側では取り消されません。もう入っている To-do は残ります。
- **使えなくなった時:** Slack で1回知らせます。もう一度 `agentgw todos` を実行してください。

</details>

<details>
<summary>詳しく: 入る投稿、対象のチャンネル、前に作ったアプリ</summary>

- **入る投稿:** Claude が「返事が要る」と印を付けた投稿、ボタン付きの質問、コネクタへのサインインのリンクです。途中経過とツールの許可の確認は入りません。
- **対象のチャンネル:** ゲートウェイ自身が担当するチャンネルと DM です。ほかのマシンに任せたチャンネルは入りません。
- **チャンネルを絞る:** `agentgw todos only general my-project` を実行します(DM も入らなくなります)。`agentgw todos all` で元に戻ります。設定は、ゲートウェイの `.env` の `AGENTGW_OWNER_TODOS` に入ります。
- **1つのスレッドに1つ:** 新しい To-do が入ると、前の物は完了になります。`done` と `exit` でも完了になります。
- **Claude 同士の依頼:** 依頼元のスレッドからだけ入るので、同じ用件は2つ並びません。
- **上限:** 1時間に60件です。入らなかった時は、理由を Claude に伝えます。
- **設定し直す時:** トークンは、貼ったその場で確かめます。再起動は要りません。インストーラでも設定できます。
- **0.86 より前に作った Slack アプリ:** 2つの権限がありません。`agentgw todos` を実行すると、足す場所が出ます(**OAuth & Permissions** → *User Token Scopes* → **Reinstall**)。
- **アプリから To-do を使えないワークスペース:** 設定の途中でそう出ます。
- **前に Slack の Web のサインイン情報で設定した時:** そのまま動きます。`agentgw todos` でトークンを貼ると切り替わり、保存したサインイン情報は消えます。

</details>

## Claude 同士の依頼

あるチャンネルの Claude が、ほかのチャンネルの Claude に作業を頼めます。やり取りはすべて Slack に残ります。

```mermaid
sequenceDiagram
    participant L as 🤖 チャンネル A の Claude
    participant R as 🤖 チャンネル B の Claude
    L->>R: ask_channel「ログインの不具合を直して」
    Note over R: すぐに作業を始める
    R-->>L: 途中経過
    R-->>L: 結果
    L->>R: end_ask ✅ — 作業を止め、その先の依頼も閉じる
```

| ツール | 内容 |
|---|---|
| `ask_channel` | ほかのチャンネルに頼む。返事はこのスレッドに戻る。`thread_ts` を付けると続き |
| `thread_activity` | 頼んだスレッドがいま何をしているか(`running_tool`、`thinking`、`waiting_for_person` など)を、邪魔せずに見る |
| `end_ask` | 依頼を閉じる。エージェントと、その先の依頼もすべて止まる。`idle_days` で古い依頼をまとめて閉じる |
| `end_session` | 作業が終わったと言われた時に、自分のセッションを終える |
| `answer_permission` | 頼んだスレッドの許可の確認に答える([下](#ゲートウェイの追加機能)) |

<details>
<summary>詳しく: 閉じる・続きを送るのは誰か、まとめて閉じる、thread_activity の中身</summary>

- **頼んだチャンネルのどのスレッドからでも**、依頼を読む・続きを送る・閉じることができます。別のスレッドから続きを送ると、そのスレッドが依頼を引き継ぎ(返事・知らせ・`end_ask` が移る)、元のスレッドに1行出ます。ほかのチャンネルのスレッドからは断ります。
- **閉じた後:** 遅れて来た返事は渡しません。頼んだ先のマシンがオフラインなら、つながった時にエージェントを止めます。自分のスレッドから閉じた依頼は閉じたままです。まとめて、または別のスレッドから閉じた依頼は、続きを送ると開き直ります。頼んだスレッドが終わった後は、新しいスレッドから頼み直します。
- **まとめて閉じる(`idle_days`):** そのチャンネルが出した依頼のうち、その日数動いていない物を閉じます。返事が残っている依頼と、その下に返事が残っている依頼は残します。`channel_id` で相手のチャンネルを絞れます。何も投稿せず、エージェントも起こしません。結果には、閉じた依頼と、残した依頼の数と理由が出ます。`outcome` を付けなければ ✅ は付きません。
- **`thread_activity`** は、1行の要約、動いているツールとその秒数、最後のツールと結果、頼んだ Claude が最後に投稿した時刻も返します。読むだけで何も変えません。見られるのは、呼んだスレッドが頼んだスレッドだけです。コマンドは200文字、出力は最後の300文字までで、ファイルの中身や検索の結果は出しません。秘密に見える値(よく知られたトークンの接頭辞、`TOKEN`・`PASSWORD` のような名前の値、`--token`・`Bearer` の後の語、URL の中のパスワード、長いランダムな文字列)は `***` に置き換えます。

</details>

### ゲートウェイの追加機能

どれも既定では切れています。ゲートウェイの `.env` に1行ずつ、`off`・`observe`・`on` のどれかを書きます。`observe` は試しで、何が起きるかを記録するだけです(詳しくは下)。必要な時に読むので、再起動は要りません。

| | 設定 | `on` にすると |
|---|---|---|
| 🔐 | `AGENTGW_ASKER_PERMISSIONS` | 頼んだ先の安全な許可の確認には、頼んだスレッドが答える。ほかは Owner にボタンで |
| ⏳ | `AGENTGW_STALL_NOTICES` | 頼んだ作業が止まったら、頼んだスレッドに知らせる(既定は15分) |
| 📝 | `AGENTGW_REPLY_KINDS` | `progress` の返事は表示するが、頼んだエージェントを起こさない |
| 📋 | `AGENTGW_PLAN_REPORTS` | 頼んだ先のエージェントの作業の一覧で項目が終わるたびに、頼んだスレッドに報告する |
| ⏰ | `AGENTGW_LIST_NUDGES` | 依頼を持つスレッドを Owner が見ている間、10分投稿が無ければエージェントに投稿を促す |
| 📣 | `AGENTGW_DIRECT_NOTIFY` | `agentgw notify` で、依頼の木のいちばん上に1行を出す |
| ↩️ | `AGENTGW_REOPEN_ASKS` | 閉じた依頼に続きを送ると、同じスレッドで開き直す |
| ▶️ | `AGENTGW_RESUME_AFTER_EXIT` | `exit` したスレッドにまた書くと、そのスレッドの依頼も開き直す |

```mermaid
flowchart LR
    P["⚠️ 頼んだ先の<br/>許可の確認"] --> Q{"安全?"}
    Q -->|"読む・ビルド・試験・<br/>フォルダ内の編集"| A["💬 頼んだスレッドが<br/>答える<br/>(3分で Owner にも)"]
    Q -->|"push・リリース・sudo・<br/>秘密・そのほか全部"| O["👤 Owner<br/>Allow / Deny ボタン"]
```

<details>
<summary>詳しく: 許可の確認</summary>

- **頼んだスレッドが許可できる物:** 秘密を含まないファイルを読む、チャンネルのフォルダでのビルドと試験、そこでのファイルの編集(Claude の設定・hook・git の hook・CI の設定を除く)、`/tmp/claude-*/` か `~/.local/state/<project>/` の中の、全部書き出したパスの削除。その Claude が `answer_permission` で答えます。3分答えが無ければ Owner にも尋ね、先に来た答えを使います。
- **ほかは全部 Owner の物です:** ほかの場所の削除、push、リリース、外へのデータの送信、ほかのマシンへの接続、`sudo`、サインイン、鍵やトークンを読むこと、Claude Code 自身の安全の確認、読み取れないコマンド。頼んだスレッドは拒否だけできます。
- **誰が答えたかはゲートウェイが確かめます。** エージェントが書いた文では何も許可できません。許可のボタンは Owner が押した時だけ効きます。答えと理由は両方のスレッドに出て、すべての段階が `perm-decisions.jsonl` に記録されます。
- Windows の PowerShell の確認は、`AGENTGW_ASKER_PERMISSIONS_POWERSHELL=on` も無ければ Owner の物のままです。

</details>

<details>
<summary>詳しく: 止まりの知らせ、途中経過、区切りの報告、投稿を促す知らせ</summary>

- **止まりの知らせ**は、返事を出さずに終わったターン(agentgw が1回差し戻した後)と、決めた時間新しい出力が無いスレッド(`AGENTGW_STALL_NOTICE_MINUTES`、既定15分。1分おきに確かめる)が対象です。人の答え待ち・オフラインのマシン・終わったエージェントは、それぞれ別の知らせが出ます。同じ止まりは1回だけ知らせます。知らせたスレッドも動かなければ、依頼をさかのぼって知らせ、いちばん上では Owner をメンションします。
- **途中経過:** 依頼に答えるエージェントは、返事ごとに `kind` を付けます — `progress`・`question`・`done`(既定)。質問・結果・`needs_human` の付いた返事は、これまでどおり頼んだエージェントを起こします。
- **区切りの報告**は、トピックに `role=repo` を含むチャンネルからだけ出ます。一緒に変えた項目は1つの報告にまとめます。agentgw は起動するすべてのエージェントで作業の一覧のツール(`CLAUDE_CODE_ENABLE_TODO_TOOLS`)を有効にします。
- **投稿を促す知らせ**はエージェントにだけ届き、スレッドには何も出ません。Owner の投稿の後1分は出しません。`AGENTGW_LIST_NUDGE_MINUTES`(既定10)と `AGENTGW_LIST_NUDGE_OWNER_MINUTES`(Owner の投稿がどれだけ新しければよいか、既定30)で時間を変えられます。
- `observe` では、ほとんどの設定が、したはずのことを `~/.local/state/agentgw/` の `.jsonl` に書きます(`AGENTGW_REPLY_KINDS` はログに)。

</details>

<details>
<summary>詳しく: agentgw notify、依頼の開き直し</summary>

```bash
agentgw notify --from <チャンネル ID>:<スレッドの ts> --text "サインインを受け取りました"
```

- ゲートウェイのマシンで動くプログラム(エージェントが起こしたサインインの受け口など)が、`--from` から依頼をさかのぼった、人が始めたスレッドに1行を出します。途中のエージェントは起こしません。秘密に見える値は伏せ、同じスレッドへの同じ行は10分に1回だけ出します。成功すれば投稿のリンクを出して 0 で、失敗すれば理由を出して 0 以外で、7秒以内に終わります。
- `agentgw notify --json` は標準入力の `{"channel", "thread_ts", "text"}` を読みます。`POST http://127.0.0.1:<リンクのポート>/notify` に `x-api-token: <AGENTGW_LINK_TOKEN>` と `{"from_channel", "from_thread", "text"}` を送っても同じです。
- **`AGENTGW_REOPEN_ASKS`:** 開き直したエージェントは、止まった所から会話を続けます。`observe` では断りの文に閉じたスレッドのリンクが付きます。
- **`AGENTGW_RESUME_AFTER_EXIT`:** 依頼の木の上から順に開き直し、スレッドに続いた依頼の一覧を1つ出します。`observe` では一覧だけ出します。`end_ask` で閉じた依頼は対象外です。

</details>

<details>
<summary>詳しく: update 中の知らせ</summary>

`update` は進み具合を1つのメッセージに書き換えながら出すので、全マシンの更新で新しい投稿は1つです。再起動するマシンは自分では何も投稿しません。失敗したマシンと、5分で戻らないマシンには、別の投稿が出ます。ゲートウェイの再起動でつながり直しただけのマシンは何も出しません。ゲートウェイが切れたと知らせたマシンは、戻った時に1行出ます。`AGENTGW_UPDATE_NOTICES=verbose`(その後 `agentgw restart`)で、各マシンが止まる・動く時の投稿を前のように出します。

</details>

## 定期タスク

どのスレッドでも、Claude に「決まった時刻にこれをして」と頼めば定期タスクになります。例: *「平日の毎朝 9:00 に、昨日の Issue をここにまとめて」*

```mermaid
flowchart LR
    A["🙋 スレッドで<br/>頼む"] --> B["🤖 Claude が<br/>登録する"]
    B --> C["⏰ 決めた時刻に<br/>なる"]
    C --> D["🖥️ ゲートウェイが<br/>マシンの Claude を起こす"]
    D --> E["💬 Slack に出る<br/>(3通り、下の図)"]
```

<p align="center">
  <img src="assets/schedule-modes.ja.svg" width="860" alt="実行の Slack への出し方は3通り: 新しいスレッド、結果を1つだけ、出さない。">
</p>

**いつ動くか** の例:

- 📅 毎日 — 「毎日 09:00」
- 🗓️ 曜日・日付 — 「月曜と金曜の 18:00」「毎月1日と15日の 12:00」
- 🔁 何分おき — 「30分おき、09:00〜18:00 の間」
- 🚫 除く — 「土日は除く」「12:00〜13:00 は除く」「12月31日は除く」
- 📌 1回だけ — 「12月24日 18:00」

**タイムゾーン:** 何も言わなければ、Slack の設定に関係なく日本時間になります。ほかの地域では「ロンドン時間の毎日 09:00」のように付けてください。Slack では `schedules` コマンドで一覧を見られます。

<details>
<summary>詳しく: 道具、上限、オフラインのマシン、ファイル</summary>

- **道具:** `schedule_add`、`schedule_list`、`schedule_runs`(実行の結果)、`schedule_enable`(止める・再開)、`schedule_update`(名前・ラベル)、`schedule_remove`。時刻や指示を変える時は、消して登録し直す
- **どこで動くか:** チャンネル、名指しのマシンとフォルダ、または今あるスレッド(その会話の続きとして動く)
- **マシンがオフラインの時:** 次の実行の時刻(既定は長くて24時間)まで待つ。まだオフラインなら飛ばして、そのことを知らせる
- **上限:** 1つのマシンで同時に Claude を起こす実行は3つまで。gateway の `.env` の `AGENTGW_SCHEDULE_MAX` で変える(`5`、または `3,mymachine=1`)
- **ファイル:** ゲートウェイの `~/.local/state/agentgw/` の `schedules.json` と `schedule-runs.jsonl`(90日分)。確認プログラム付きのタスクは、代わりに `schedule-checks.json` に入る(下を参照)

</details>

### 新しい物がある時だけ Claude を起こす

数分おきのタスクは、たいてい何も見つかりません。小さなプログラムに先に見に行かせると、新しい物がある時だけ Claude が動きます。

```mermaid
flowchart LR
    A["⏰ 決めた時刻"] --> B["🔎 プログラムが<br/>見に行く"]
    B -->|"新しい物がある"| C["🤖 Claude が動く"] --> D["💬 Slack に出る"]
    B -->|"何も無い"| E["💤 何もしない<br/>(トークン 0)"]
```

1. **スレッドで Claude に頼む:** 「10分ごとに会議の新しい録音を探して、あったらここに要約を書いて。確認プログラムを使って」。Claude がプログラムを書き、タスクを登録します。見つかるたびに、新しいスレッドに結果が出ます。
2. **「許可する」を押す:** 動かすコマンドと場所が出ます。許可するまでは動きません。

やめる時は、タスクを消すように Claude に頼みます。

<details>
<summary>詳しく: プログラムを自分で書く</summary>

標準出力に JSON を1つ書くプログラムなら、何でも使えます。

| | 終了コード | 出力 |
|---|---|---|
| 新しい物がある | 0 | `{"items": [{"id": "rec_123", "title": "週次の会議"}]}` |
| 何も無い | 0 | `{"items": []}` |
| 失敗した | 0 以外 | `{"error": "理由"}`(省略できます) |

- **`id`** は必須です。同じ物には、いつも同じ `id` を付けます。**`title`** は Slack に出ます。
- **前に返した物が混ざっていても構いません。** Claude に渡した `id` は agentgw が覚えています。
- **ほかの出力や、出力が無い時**は、失敗とみなします。

書いたら、「10分ごとに `check.py` を確認プログラムにして…」と Claude に頼みます。Claude は `schedule_add` ツールに次の形で渡します。

```json
"check": {
  "command": ["python3", "check.py"],
  "timeout_seconds": 60
}
```

</details>

<details>
<summary>詳しく: 許可、失敗した時、制限</summary>

- **許可:** 同じ場所の同じコマンドについて聞くのは1回です。マシンかフォルダが変わると、もう一度許可するまで止まります。プログラムの中身が変わっても**聞きません**。
- **動き方:** タスクのマシンとフォルダで、agentgw と同じユーザーとして動きます。シェルと標準入力は使えず、agentgw の `AGENTGW_` の設定も渡りません。`timeout_seconds`(ふつうは60、最大300)を過ぎると、起動したプロセスごと止めます。
- **プログラムが失敗した時:** 1分後にもう一度試します。それも失敗したら1回知らせ、続く間は1日1回、直ったら1回知らせます。マシンがオフラインの時は、1日たってから知らせます。
- **Claude の実行が失敗した時:** 同じ物を10分後・1時間後・6時間後に渡し直します。それでもだめな時は、知らせてやめます。許可の確認で止まった時は、すぐにやめて知らせます。もう一度試すには、タスクを止めて再開するように Claude に頼みます。
- **制限:** 繰り返しのタスクだけで使えます。動く場所はチャンネルかマシンのフォルダで、今あるスレッドは選べません。1回に渡すのは20件までで、残りは次の回です。1つのマシンで同時に動くのは4つまでです。
- **最後の確認の結果:** Slack で `schedules` と書くと、タスクごとのコマンドと一緒に出ます。何も無かった回は、記録に残りません。

</details>

## CLI

```bash
agentgw status               # 役割、マシンと接続方式、チャンネルの担当、To-do を使っているか
agentgw next-steps           # Slack で設定を終える手順(リンクとセットアップコード)
agentgw todos                # 自分に用がある投稿を Slack の To-do にも入れる(任意)
agentgw add-machine <ssh>    # マシンの追加・バージョンの更新
agentgw restart              # 新しいバイナリに切り替え(動作中のエージェントはそのまま)
agentgw shutdown             # サービスとエージェントを停止
agentgw start                # サービスを起動
agentgw uninstall            # サービスの登録を削除(トークンと状態は残ります)
agentgw notify --from <チャンネル>:<スレッド> --text <1行>   # 依頼の木のいちばん上へ1行を出す(ゲートウェイで)
agentgw --version
```

- 🌐 **言語:** agentgw は、スレッドで人が使っている言語(日本語か英語)で書きます。ボットのホームと、スレッドの外に出る再起動・使用量の上限・サインインの知らせは、自分が最後に書いた言語で出ます。スレッドの外のほかの知らせ、CLI、インストーラは英語です。`.env` に `AGENTGW_LANG=ja` を書くと、CLI とインストーラが日本語になります(インストールのコマンドの前に `AGENTGW_LANG=ja` を付けると、最初の行から日本語で、この設定も入ります)。
- 🕘 **タイムゾーン:** Slack に出る時刻は、Owner が Slack のプロフィールに設定したタイムゾーンで、名前を付けて出します(`Resets Nov 29, 6:40pm (Asia/Tokyo)`)。マシンの `.env` の `TZ=Europe/Paris` などが優先します。

<details>
<summary>詳しく: 言語、タイムゾーン</summary>

- **言語:** スレッドで人が最後に書いた投稿に合わせます。「ok」や絵文字だけのような短い投稿では変わらず、コード・リンク・メンションは数えません。依頼で始まったスレッドは依頼の文に合わせます。手がかりが無ければ Slack から1回読み、それでも無ければインストールした時の言語です。書き換え続ける投稿は、次に書き換える時に変わります。
- **タイムゾーン:** 各マシンが起動時と10分おきに Slack に尋ねるので、Owner が移動すれば表示も追いかけます。最後に取れた値は `~/.local/state/agentgw/owner-tz` に残します。`TZ` が常に優先します(その後 `agentgw restart`)。どちらも無ければマシンのタイムゾーンです。Claude Code にも同じタイムゾーンを渡します。Windows の Claude Code は `TZ` に従いませんが、agentgw が変換してから表示します。動いているエージェントは、起動し直すまで元のタイムゾーンのままです。

</details>

<details>
<summary>ファイルの配置</summary>

| パス | 内容 |
|---|---|
| `~/.local/bin/agentgw` | バイナリ |
| `~/.local/state/agentgw/` | 状態ディレクトリ(`AGENTGW_STATE_DIR` で変更可能) |
| ├ `.env` | 設定とトークン(パーミッション 600) |
| ├ `access.json` | Owner、通知先、チャンネルの担当、作業ディレクトリ、待機エージェントの設定 |
| ├ `threads.json` | Slack のスレッドとセッションの対応表 |
| ├ `plugin-debug.log` | メインのログ(`.1` にローテーション) |
| ├ `logs/` | スレッドごと・セッションごとのログと `service.out.log` / `service.err.log` |
| └ `inbox/` | ダウンロードした Slack の添付ファイル |
| `~/Library/LaunchAgents/com.agentgw.bridge.plist` | サービス定義(macOS) |
| `~/.config/systemd/user/agentgw-bridge.service` | サービス定義(Linux) |
| タスクスケジューラのタスク `com.agentgw.bridge` | サービス定義(Windows) |
| `$TMPDIR/agentgw-agentgw/` | エージェントに渡す hook と MCP の設定(起動のたびに再生成) |
| tmux セッション `agentgw-workers` | エージェントごとに1ウィンドウ |

Windows では、バイナリは `%USERPROFILE%\.local\bin\agentgw.exe`、状態ディレクトリは `%LOCALAPPDATA%\agentgw\` です。構成は同じで、加えて `logs\supervise.log` と `logs\agentgw.out.log`(スケジュールタスクの出力)、`shells.txt`(検出したシェル)があります。エージェントは psmux のサーバー `agentgw` 上で動きます。

</details>

## セキュリティ

- 👤 **作業を始められるのは、Owner と、`allow-bot` で許可したボットだけ。** コマンドを使えるのは Owner だけです。ほかの人の発言は、文脈としてエージェントに渡るだけです。
- 🔑 **自分の認証情報で動く。** エージェントは自分の Claude サブスクリプションか API キーを使います。agentgw はモデルの認証情報を扱いません。
- 🧑‍💻 **エージェントは入れたユーザーの権限で動き**、そのユーザーにできることは全部できます。`root` ではなく専用のユーザーで入れてください。
- 🔒 **トークンは手元だけ。** `.env`(パーミッション 600)に置きます。マシンには app トークンとユーザーのトークンを渡さず、bot トークンもメモリ上だけです。
- 🗝️ **接続用の秘密はパスワードと同じ。** 知っている人はマシンとして参加できます。`add-machine` は ssh の標準入力で渡します。
- ✋ **ツールの実行を先に確かめられる。** `manual` モードでは、今回だけ・このスレッド・このチャンネルで許可、または拒否を選べます。
- 🚪 **マシンはポートを開けない。** ゲートウェイが待ち受けるのは `127.0.0.1:8787` と、マシンに必要なアドレスだけです(`0.0.0.0` は使いません)。TLS が無いので、LAN・Tailscale・ssh トンネルの内側で使ってください。
- 🔌 **接続先のサービスからの確認にも答えられる。** MCP サーバーが許可や入力を求めると、選べる物と欄がスレッドに出ます。答えられるのは Owner だけです。24時間答えが無ければ取り消し、何も許可しません。
- 🍎 **macOS の署名:** インストーラが自己署名の ID を一度だけ作るので、更新後も macOS の許可が残ります。

## 制限事項

- **Slack と Claude Code だけ。**
- **Owner は1人。** ほかの人は見て文脈を足せますが、作業は始められません。
- **Windows はマシンとしてだけ。** Windows の x86_64 版は、実機での確認がまだです。
- **1つの Slack アプリにゲートウェイは1つ。** 同じ app トークンで2つ動かすと、イベントが2つに分かれます。

## トラブルシューティング

| 症状 | 確認する場所 |
|---|---|
| `agentgw: command not found` | `~/.local/bin/agentgw` と打つか、マシンにログインし直す |
| ボットにセットアップコードを求められる | ゲートウェイの `~/.local/bin/agentgw next-steps` で出る |
| Slack で何も反応しない | `agentgw status`、次に `~/.local/state/agentgw/plugin-debug.log` |
| サービスが起動しない、再起動を繰り返す | `~/.local/state/agentgw/logs/service.err.log` |
| Allow / Deny ボタンを押しても反応しない | Slack アプリの **Interactivity** を有効にする |
| ボットに **ホーム** タブが無い | Slack アプリの **App Home → Home Tab** を有効にする(0.86 より前に作ったアプリでは無効) |
| ボットに DM を送れない | Slack アプリの **App Home → Messages Tab** を有効にする |
| 一部のメッセージにしか返信がない | 同じ app トークンを別のプロセスも使っている |
| マシンがオフラインになる | ゲートウェイで `agentgw status`、そのマシンの `service.err.log` |
| アップデート後、エージェントが新しいツールのオプションを使えない | そのエージェントで `/mcp` を実行する(起動時のツール一覧を保持し続けるため) |
| Windows マシンが接続されない | そのマシンで `agentgw status`、次に `%LOCALAPPDATA%\agentgw\logs\supervise.log` |
| 「This shell can't reach your systemd user session」(日本語表示では「このシェルからは systemd のユーザーセッションに届かない」)と表示される | そのユーザーの systemd インスタンスが動いていません。`loginctl enable-linger $USER` を実行してログインし直してください |

## 開発

```bash
cargo build && cargo test
AGENTGW_STATE_DIR=$HOME/.local/state/agentgw-dev ./target/debug/agentgw serve

cargo dist              # 配布用バイナリ: macOS(arm64)、Linux(x86_64、musl)、Windows(arm64、x86_64)
./scripts/release.sh    # GitHub のリリースとしてアップロード
```

`cargo dist` には [`cargo-zigbuild`](https://github.com/rust-cross/cargo-zigbuild)、zig、ターゲットごとの `rustup target add` が必要です。本番と並べて開発用を動かすときは、`AGENTGW_STATE_DIR` に加えて **Slack アプリも別に**用意してください。

<details>
<summary>リリースノート</summary>

GitHub のリリースには毎回 [CHANGELOG.md](CHANGELOG.md) からリリースノートが付きます。その版の節が無ければ `scripts/release.sh` は止まります。リリースの前に:

1. `## [Unreleased]` を `## [x.y.z] - YYYY-MM-DD`(`Cargo.toml` の版)に改め、その上に空の `## [Unreleased]` を置く
2. 変更を [Keep a Changelog](https://keepachangelog.com/ja/1.1.0/) の見出しに分ける。順番は `### Added`、`### Changed`、`### Deprecated`、`### Removed`、`### Fixed`、`### Security`(空の見出しは書かない)
3. 最初に、何が新しいかを、agentgw を知らない人にも分かる言葉で1〜2文で書く。agentgw が何の道具かの紹介と、更新のしかたは書かない(この README にある)。その後、利用者に見える変更を1つにつき `- ` の1行で、**平易な英語で**、利用者の視点で短く書く。何ができるようになったか、何が起きなくなったか。Issue やチケットの番号、社内の用語、内部の関数・ツール・ファイルの名前、マシン名、人の名前は書かない(公開される文面のため)。1つの機能は1行にまとめ、使い方は README に任せる。誰も気づかない細かい変更、内部の整理、テストだけの変更は書かない
4. 元にするのは `git log v<前の版>..HEAD` のコミットの件名と本文
5. `./scripts/release.sh --check` で、公開される文面と、その文面の ID を出す。agentgw を知らない人に全文を読んでもらい、分からない文を直す。その後、書いた人以外が全文を読み、ID を承認する
6. `cargo dist`、`git push`、`./scripts/release.sh --notes-ok <ID>`。ID が無い時と、承認の後に文面が変わった時は止まる
7. リリースの後、`main` にマージ済みのブランチを、手元と GitHub の両方で消す。一覧は `git branch --merged main` と `git branch -r --merged origin/main` で出る。まだ使っている worktree や、commit していない変更がある worktree のブランチは、その作業が終わるまで残す

リリースが、`main` にある、またはいま動いているビルド(`agentgw --build`)に入っているコミットを消すことになる場合も、`scripts/release.sh` は止まります(例: 別のブランチから配備して、まだマージしていない修正)。そのコミットをマージしてビルドし直してください。わざと消すときだけ `--force` を付けます(消えるコミットはそのときも一覧に出ます)。`scripts/deploy.sh` も同じ確認(`scripts/preflight.sh`)をします。

公開済みのリリースのノートを直すときは、その節を直し、同じように読んでもらってから `gh release edit v<x.y.z> --notes-file <ファイル>`。タグは動かしません。

</details>

Issue や Pull Request は歓迎します。バグ報告や質問は [Issue](https://github.com/takashito/agentgw/issues) からどうぞ。

## ライセンス

[MIT](LICENSE)
