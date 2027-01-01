<div align="center">

<h1>agentgw</h1>

<p><b>Slack as the front end for Claude Code on every machine you own — no terminals, no multiplexer to juggle.</b></p>

[![Release](https://img.shields.io/github/v/release/takashito/agentgw?style=flat-square&labelColor=black)](https://github.com/takashito/agentgw/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-green?style=flat-square&labelColor=black)](LICENSE)
[![Platform](https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows-lightgrey?style=flat-square&labelColor=black)](#requirements)
[![Built with Rust](https://img.shields.io/badge/built%20with-Rust-dea584?style=flat-square&labelColor=black&logo=rust)](https://www.rust-lang.org/)

[Quick start](#quick-start) · [Slack app](#slack-app-setup) · [Adding machines](#adding-machines) · [Commands](#slack-commands) · [Home](#the-bots-home-every-thread-at-a-glance) · [Scheduled tasks](#scheduled-tasks) · [Security](#security) · [日本語](README.ja.md)

</div>

agentgw connects one Slack bot to Claude Code on every machine you own. Post in a channel, and a Claude Code agent starts **on the machine that handles that channel**, in its project folder, and answers in the thread.

<p align="center">
  <img src="assets/thread.svg" width="780" alt="A Slack thread: you ask agentgw to fix flaky tests; a live progress message lists the tools Claude Code runs; a permission request with Allow and Deny buttons; the agent replies with the fix.">
</p>

## Why agentgw?

It drives the **official Claude Code CLI** on your own machines. Compared with Claude Code's Remote Control and with Claude Tag (Claude in Slack):

| | Remote Control | Claude Tag | agentgw |
|---|:---:|:---:|:---:|
| 🖥️ Runs on your own machines, with your local files, tools and MCP servers | ✅ | — ¹ | ✅ |
| 💬 Work in Slack threads: reply to steer, stop mid-turn | — | ✅ | ✅ |
| ✏️ Edit a Slack message to redo the request with the new text | — | — | ✅ |
| 🚀 One background service per machine serves every project folder | Partly ² | — | ✅ |
| ↩️ Reply to an old thread days later, even after a restart, to resume it | Partly ³ | ✅ | ✅ |
| 👤 Works on Pro and Max plans | ✅ | — | ✅ |

<sub>¹ On Team and Enterprise plans, a company can run Claude Tag on its own servers ([self-hosted environments](https://code.claude.com/docs/en/self-hosted-environments), public beta), but not on your own computer with your local files.<br>
² `claude remote-control` in a terminal serves one folder. The Desktop app offers the folders you add, while it is open.<br>
³ After Remote Control stops, you have to start or resume it on that machine first. Sessions of `claude remote-control` can be brought back for about 4 hours.<br>
Checked against the [official docs](https://code.claude.com/docs/en/remote-control) on 2026-12-26.</sub>

## Features

<table>
<tr>
<td width="33%" valign="top">

🧵 **One thread, one session**<br>
A real Claude Code in `tmux`; survives restarts and upgrades

</td>
<td width="33%" valign="top">

🔗 **Many machines, one Slack app**<br>
`agentgw add-machine user@host` adds one; no open ports

</td>
<td width="33%" valign="top">

👀 **Live progress**<br>
One message per turn, updated as tools run

</td>
</tr>
<tr>
<td width="33%" valign="top">

🏠 **[Every thread at a glance](#the-bots-home-every-thread-at-a-glance)**<br>
The bot's Home tab lists what is working, waiting for you and done, with a calendar of finished threads

</td>
<td width="33%" valign="top">

⏰ **[Scheduled tasks](#scheduled-tasks)**<br>
Tell Claude "every weekday at 9:00, summarize yesterday's issues"

</td>
<td width="33%" valign="top">

🔎 **[Start only for something new](#check-first-start-claude-only-when-there-is-something-new)**<br>
A scheduled task can run a small check program first; with nothing new, Claude does not start and no tokens are used

</td>
</tr>
<tr>
<td width="33%" valign="top">

🔐 **Approvals as buttons**<br>
**Allow** / **Deny** in the thread

</td>
<td width="33%" valign="top">

📌 **[Your Slack To-do list](#what-needs-you-in-your-slack-to-do-list)**<br>
Questions for you and work to check can go in it (optional)

</td>
<td width="33%" valign="top">

🎛️ **Control from chat**<br>
Model, effort, mode, compact, usage

</td>
</tr>
<tr>
<td width="33%" valign="top">

🔔 **Bots can start work**<br>
An alert from CI can start an investigation

</td>
<td width="33%" valign="top">

🔑 **Sign-in per machine**<br>
Told when it lapses; `login` to sign in again

</td>
<td width="33%" valign="top">

📦 **One static binary**<br>
A `launchd`, `systemd` or Task Scheduler service

</td>
</tr>
</table>

## How it works

```mermaid
flowchart TB
    S(["💬 Slack"]) <-->|Socket Mode| P["🏠 agentgw gateway"]
    P --> WP["🤖 Claude Code<br/>in tmux"]
    P <-.->|outbound WebSocket| C1["🖥️ machine: build-box"]
    P <-.->|ssh tunnel| C2["🖥️ machine: homelab"]
    C1 --> W1["🤖 Claude Code<br/>in tmux"]
    C2 --> W2["🤖 Claude Code<br/>in tmux"]
```

1. **You post** in a channel or thread.
2. **The gateway** gets it from Slack and passes it to the machine that handles the channel (or keeps it).
3. **That machine** hands it to the thread's agent, starting one in the channel's folder if needed.
4. **The agent** replies through agentgw's MCP tools.

<details>
<summary>Details: MCP servers and tokens</summary>

- An agent has the same MCP servers as a plain `claude` on that machine — your user config, plugins, claude.ai connectors and the folder's `.mcp.json` — plus agentgw's. Servers in a `.mcp.json` are approved without asking, since a prompt would stall the agent.
- Only the gateway reads Slack's event stream. Other machines get the bot token over the link and keep it in memory only; the app token never leaves the gateway.

</details>

## Requirements

- 💻 **OS** — Gateway: macOS or Linux. Machines: macOS, Linux or [Windows](#windows-machines). Prebuilt for Apple Silicon Mac, x86_64 Linux, Windows ARM64 and x86_64
- 🤖 **Claude Code** — On the gateway the installer offers to install it, and you sign in from Slack. On a Windows machine the installer adds it if it is missing, and you can sign in from Slack. On every other machine: [install it](https://docs.claude.com/en/docs/claude-code) and sign in first
- 🪟 **tmux** — Installed by the installer if missing ([psmux](https://github.com/marlocarlo/psmux) on Windows)
- 💬 **Slack** — A workspace where you can create an app

## Quick start

```mermaid
flowchart LR
    A["1️⃣ Create the<br/>Slack app"] --> B["2️⃣ Install and paste<br/>the tokens"] --> C["3️⃣ Send the setup code<br/>and sign in to Claude"] --> D["4️⃣ Talk to<br/>the bot"]
```

**1️⃣ Create the Slack app**

[![Create the Slack app](https://img.shields.io/badge/Create_the_Slack_app-4A154B?style=for-the-badge&logo=slack&logoColor=white)](https://api.slack.com/apps?new_app=1&manifest_json=%7B%22%5Fmetadata%22%3A%7B%22major%5Fversion%22%3A1%2C%22minor%5Fversion%22%3A1%7D%2C%22display%5Finformation%22%3A%7B%22background%5Fcolor%22%3A%22%23262626%22%2C%22description%22%3A%22Run%20Claude%20Code%20on%20your%20own%20machines%20and%20drive%20it%20from%20Slack%22%2C%22name%22%3A%22agentgw%22%7D%2C%22features%22%3A%7B%22agent%5Fview%22%3A%7B%22agent%5Fdescription%22%3A%22Run%20Claude%20Code%20on%20your%20own%20machines%20and%20drive%20it%20from%20Slack%22%7D%2C%22app%5Fhome%22%3A%7B%22home%5Ftab%5Fenabled%22%3Atrue%2C%22messages%5Ftab%5Fenabled%22%3Atrue%2C%22messages%5Ftab%5Fread%5Fonly%5Fenabled%22%3Afalse%7D%2C%22bot%5Fuser%22%3A%7B%22always%5Fonline%22%3Atrue%2C%22display%5Fname%22%3A%22agentgw%22%7D%7D%2C%22oauth%5Fconfig%22%3A%7B%22scopes%22%3A%7B%22bot%22%3A%5B%22app%5Fmentions%3Aread%22%2C%22assistant%3Awrite%22%2C%22channels%3Ahistory%22%2C%22channels%3Aread%22%2C%22channels%3Awrite%2Einvites%22%2C%22channels%3Awrite%2Etopic%22%2C%22chat%3Awrite%22%2C%22files%3Aread%22%2C%22files%3Awrite%22%2C%22groups%3Ahistory%22%2C%22groups%3Aread%22%2C%22im%3Ahistory%22%2C%22im%3Aread%22%2C%22im%3Awrite%22%2C%22mpim%3Ahistory%22%2C%22mpim%3Aread%22%2C%22reactions%3Aread%22%2C%22reactions%3Awrite%22%2C%22users%3Aread%22%5D%2C%22user%22%3A%5B%22todos%3Aread%22%2C%22todos%3Awrite%22%5D%7D%7D%2C%22settings%22%3A%7B%22event%5Fsubscriptions%22%3A%7B%22bot%5Fevents%22%3A%5B%22agent%5Fsession%5Fstopped%22%2C%22agent%5Fsession%5Ftitle%5Fchanged%22%2C%22app%5Fmention%22%2C%22app%5Fhome%5Fopened%22%2C%22member%5Fjoined%5Fchannel%22%2C%22message%2Echannels%22%2C%22message%2Egroups%22%2C%22message%2Eim%22%2C%22message%2Empim%22%2C%22reaction%5Fadded%22%2C%22reaction%5Fremoved%22%5D%7D%2C%22interactivity%22%3A%7B%22is%5Fenabled%22%3Atrue%7D%2C%22socket%5Fmode%5Fenabled%22%3Atrue%2C%22token%5Frotation%5Fenabled%22%3Afalse%7D%7D)

Choose your workspace, then **Next** → **Create**. Every setting is already filled in. Keep the app's page open: the installer tells you where on it the tokens are.

**2️⃣ Install** — first on the gateway: a Mac or Linux machine that stays on (a home server, a NAS, a small VM). Paste one line:

🍎 **macOS** / 🐧 **Linux** — in the machine's terminal, or over ssh:

```sh
curl -fsSL https://raw.githubusercontent.com/takashito/agentgw/main/scripts/install.sh | sh
```

🪟 **Windows** — only as an extra machine, once the gateway runs ([what you need first](#windows-machines)). In PowerShell opened with **Run as administrator**:

```powershell
irm https://raw.githubusercontent.com/takashito/agentgw/main/scripts/install.ps1 | iex
```

On the gateway, the installer walks you through everything, one step at a time (it may ask for your password on that machine once, for `sudo`). It installs tmux if it is missing, and offers to install Claude Code. When it asks what role this machine plays, press Enter (gateway). Then it asks for the tokens from the app's page:

| | Where on the app's page | Starts with |
|---|---|---|
| **Bot token** | **OAuth & Permissions** → **Install to** *your workspace* → **Allow** → copy *Bot User OAuth Token* | `xoxb-` |
| **User token** (optional) | the same page → copy *User OAuth Token* (not there? [your app was made earlier](#what-needs-you-in-your-slack-to-do-list)). Needed to set up your [Slack To-do list](#what-needs-you-in-your-slack-to-do-list); press Enter to skip it | `xoxp-` |
| **App token** | **Basic Information** → *App-Level Tokens* → **Generate Token and Scopes** → any name → **Add Scope** → `connections:write` → **Generate** → copy | `xapp-` |

Each token is checked with Slack as you paste it. If one is wrong, the installer says why and asks again.

**3️⃣ Become the owner** — with agentgw running, the installer shows a link and a **setup code**, and waits for you. Open the link (a direct message with your bot) and send the code. The bot answers with a link to sign in to **your** Claude account; paste the code you get there into the same thread. From then on, only you can start work. (This sign-in is needed once even if Claude Code on the gateway is signed in: it is what makes the bot yours.)

**4️⃣ Talk to it** — send the bot a direct message. Every new message starts its own thread and its own session. For a project, create a channel, add the bot to it, and set its folder with `@agentgw route ~/path/to/project`; in a channel, start each request by mentioning the bot.

<details>
<summary>Details: choosing the gateway, API keys, building from source</summary>

- **The gateway:** everything goes through it, so when it sleeps every machine goes quiet. A laptop you carry works better as a machine: it drops off when it sleeps and comes back when it wakes.
- **Closed the installer too early?** Before the setup code appeared: run the install command again, and it goes on where you stopped. After that, agentgw is already running, and `~/.local/bin/agentgw next-steps` shows the link and the setup code again.
- **`agentgw: command not found`:** the program is `~/.local/bin/agentgw`. Type the full path, or log in again (most systems then find it by its short name).
- **`curl: command not found`:** install it first (`sudo apt install curl` on Debian and Ubuntu).
- **`sudo`:** the installer may ask for your password on that machine: to install tmux, and on Linux to keep agentgw running after you log out.
- **Read the script before running it:** download it, look at it, then run the file:

  ```sh
  curl -fsSLO https://raw.githubusercontent.com/takashito/agentgw/main/scripts/install.sh
  less install.sh
  sh install.sh
  ```

- **API key:** if Claude Code on a machine uses one, agents use it. agentgw itself never sees model credentials.
- **Build from source:**

  ```bash
  git clone https://github.com/takashito/agentgw.git && cd agentgw
  cargo build --release
  ./scripts/install.sh --from target/release/agentgw
  ```

</details>

## Slack app setup

The button above opens Slack's *Create an app from a manifest* page with [`slack-app-manifest.json`](slack-app-manifest.json) filled in. The installer shows the same link.

<details>
<summary>Setting the app up by hand</summary>

Create an app **From a manifest** at [api.slack.com/apps](https://api.slack.com/apps) and paste [`slack-app-manifest.json`](slack-app-manifest.json). These fail silently when they're missing:

- **Socket Mode** on — agentgw never opens a public endpoint.
- **Interactivity** on, even with Socket Mode — otherwise the Allow / Deny buttons never arrive.
- **App Home → Messages Tab** on and not read-only — otherwise nobody can DM the bot.
- **App Home → Home Tab** on — otherwise the bot's [Home](#the-bots-home-every-thread-at-a-glance) stays hidden.

</details>

## Adding machines

```mermaid
flowchart LR
    A["⌨️ add-machine user@host<br/>📦 sends the binary over ssh"] --> C{"🔌 Direct link?<br/>Tailscale, LAN"}
    C -->|answers| E["✅ Connected"]
    C -->|no| D["🚇 ssh tunnel<br/>from the gateway"] --> E
```

On the gateway:

```bash
agentgw add-machine user@host                   # any ssh destination, ~/.ssh/config aliases included
agentgw add-machine user@host --name build-box  # name the machine (default: its hostname)
```

Then, in the channel it should handle, mention the bot and type `route build-box:~/dev/app`. `agentgw status` on the gateway shows how each machine is connected.

<details>
<summary>Details: options, how the link is chosen</summary>

```bash
agentgw add-machine user@host -i ~/.ssh/id_ed25519  # the key to offer
agentgw add-machine user@host -p                # let ssh ask for a password (once)
agentgw add-machine user@host -n                # measure the route again instead of reusing the last one
```

- `add-machine` sends the binary for the remote OS, installs and starts the service, and **watches until the link comes up**. Run it again later to bring that machine to the gateway's version.
- **The link is chosen by measuring.** Every candidate is asked at once, from the machine, whether the gateway itself answers there (`/status` says `unauthorized` without a token, which nothing else does). The ones that answer are then set up in turn until one carries the link, with the ssh tunnel last. The route that worked is remembered; `-n` measures again.
- When more than one works, you are asked which.
- A gateway starts listening on loopback alone; `add-machine` opens the one address a machine needs.

</details>

### Reassigning channels and removing machines

```bash
agentgw route C0123456789 build-box:~/dev/app   # hand a channel (ID or #name) to a machine and folder
agentgw unroute '#old-project'                  # the gateway handles the channel afterwards
agentgw remove-machine build-box                # forget a machine that is gone, with its channels
```

Each command only shows what would change; add `--yes` to apply it.

<details>
<summary>Details</summary>

- `route` checks that the folder exists on that machine. Threads already running stay on the machine they are on.
- `remove-machine` refuses a machine that is still connected. A removed machine that connects again does not get its old channels back.

</details>

### Windows machines

Windows can be a machine (not the gateway). It is installed on the PC itself, not with `add-machine user@host`.

```mermaid
flowchart LR
    A["🪟 PC: admin PowerShell<br/>the one-line installer"] --> B["🏠 Gateway<br/>add-machine --print win-box"] -->|"🔑 connection string<br/>(keep it secret)"| C["🪟 PC<br/>paste it"] --> D["💬 Slack<br/>route win-box:C:\path"]
```

You need first: a running gateway, and [Tailscale](https://tailscale.com/download) on the gateway and the PC (or a public address for the gateway). The installer adds the rest to the PC if it is missing: Claude Code and [psmux](https://github.com/psmux/psmux), which keeps Claude running in the background.

Then, on the PC, open PowerShell with **Run as administrator** and paste this line. The installer asks for a name, shows the command to run on the gateway, and asks for the connection string that command prints:

```powershell
irm https://raw.githubusercontent.com/takashito/agentgw/main/scripts/install.ps1 | iex
```

Windows then asks for your account password (not the PIN), to start agentgw with the PC. If your account has no password, leave it empty and press OK. At **Done**, `~/.local/bin/agentgw status` on the gateway lists the PC. To use it, write `@agentgw route win-box:C:\path\to\project` in a Slack channel the bot is in. If Claude Code on the PC is not signed in yet, write `@agentgw login` in that channel next: the bot answers with a sign-in link, and you paste the code you get into the same thread.

<details>
<summary>Details: requirements, service, shells</summary>

- **Requirements:** Windows 10 22H2 (x86_64) or Windows 11 (ARM64 or x86_64); an internet connection; the gateway reachable over Tailscale or at `AGENTGW_LINK_PUBLIC_URL`. No inbound ports are opened.
- **Installer:** works in Windows PowerShell 5.1 and PowerShell 7. It installs psmux 3.4.0 (from psmux's GitHub release, checksum verified, into `%LOCALAPPDATA%\psmux`) and Claude Code (Anthropic's installer, `https://claude.ai/install.ps1`) for your Windows account if they are missing, and keeps the ones you already have. `winget` and Developer Mode are not needed. Then it downloads the binary for the CPU, verifies its checksum, asks for the machine name and the connection string, and registers the service.
- **Read the script before running it:** `irm https://raw.githubusercontent.com/takashito/agentgw/main/scripts/install.ps1 -OutFile install.ps1`, look at `install.ps1`, then `powershell -ExecutionPolicy Bypass -File install.ps1`.
- **Service:** a scheduled task, `com.agentgw.bridge`, that starts at boot whether or not anyone is signed in. Registering it needs administrator rights and the account password (if the account has one), which goes to Task Scheduler and is not stored by agentgw. `restart`, `shutdown`, `start`, `status`, `uninstall` and `update` work as on macOS and Linux; later updates come through `update`.
- **Shells:** Claude Code's Bash tool uses Git Bash when installed; its PowerShell tool uses PowerShell 7 when available, otherwise Windows PowerShell 5.1. The Microsoft Store edition of PowerShell 7 can't start without an interactive sign-in and is not used. `agentgw status` shows the shells found.

</details>

## Slack commands

Mention the bot followed by the command, or type it in a thread the bot is working in. `help` lists them all.

| | Command | What it does |
|---|---|---|
| 🛑 | `stop` | Stop the current turn (or react with 🛑) |
| 👋 | `exit` · `bye` | End this thread's agent; your next message resumes it |
| ✅ | `done` | Mark the thread done (✅ on its first message) and end its agent. Write in it again and the ✅ comes off. With open work in Linear, the agent checks what is left first (optional) |
| 🗜️ | `compact` | Compact the context |
| 🧠 | `model` · `effort` · `mode` | Show or switch the model, effort level or permission mode (`manual`, `plan`, `edit`, `auto`) |
| 📊 | `context` (`ctx`) · `usage` (`usg`) · `status` | Context usage · subscription usage · version, memory and running sessions |
| 💻 | `resume` | The command to continue this session in your own terminal |
| 📂 | `pwd` · `cd <path>` · `cd <machine>[:<path>]` | Where this thread works · move **this thread** to that folder · to that machine, conversation and all |
| 🧭 | `route` · `route <path>` · `route <machine>[:<path>]` | Which machine handles each channel · set **this channel's** (or this DM's) folder · its machine and folder |
| 🖥️ | `machines` · `rename-machine <old> <new>` | Every machine, its link and version · rename a connected machine |
| 📋 | `channel` · `channel -a` | Channels that are not archived, with each one's machine, folder, account and running sessions · the same list with archived channels added, marked as archived |
| ⬆️ | `update [version]` | Install the latest release on the gateway, then each machine in turn |
| ⏰ | `schedules [label]` | List the [scheduled tasks](#scheduled-tasks) |
| 🔥 | `warm on\|off [#channel]` | Keep an agent started ahead of time for this channel (or the one named) |
| 🔔 | `set-home` | Send notices (online, offline, errors) to this channel |
| 🤖 | `allow-bot @bot` · `remove-bot @bot` | Let another bot's messages start work |
| 🔑 | `login [name]` · `logout [name]` | Sign in to a Claude account (with no name, the account the channel uses: `default` unless the channel chose another, and `default` in a direct message; a new name adds an account) · sign it out and stop the conversations running on it |
| 👤 | `account` · `account <name>` | List the accounts: email, sign-in, channels using each, usage · use that account for new conversations in this channel |
| 🔁 | `account-change [ask-once\|ask-every\|ask-never]` | Show or set whether to ask before moving a conversation to another account |
| 🔄 | `restart` | Restart agentgw (picks up a new version); running agents keep going |
| ❓ | `help` · `?` | List the commands |

<details>
<summary>Details: exit and done, cd and route, update, new channels, account-change</summary>

- **`exit` and `done`** also close the requests this thread sent to other channels; a line in the thread lists them. While the agent is running, `done` goes to it first: if it had asked you to do something, it takes `done` as "I did it" and carries on.
- **`done` and Linear (optional):** in a thread whose name starts with a Linear issue ID (`ABC-123 …`), `done` looks the issue up first.
  - **Still open:** the agent checks what is left. Nothing left: it completes the issue and the thread is done. Something left: it tells you what, and the thread stays open. To end it anyway, do what the last line of that reply says — write `done` again, or "end it anyway".
  - **Already closed, or no issue:** the thread is done right away.
  - **Linear can't be read (or takes over 5 seconds):** the thread is done, with a line saying the issue may still be open.
  - **To turn it on:** put a Linear API key, alone, in a file only you can read, and write the file's full path (no `~`) in the gateway's `.env`: `AGENTGW_LINEAR_KEY_FILE=/path/to/key`. No restart is needed. The agent needs its own access to Linear to complete issues.
- **`cd` and `route`:** if the folder doesn't exist, buttons offer to create it. A Yes to `route` also moves the session running in this thread. A DM works in the gateway's home folder until `route` gives it one; `route <gateway>` puts it back.
- **`update`:** `agentgw update` from the gateway's terminal does the same. To try a build without releasing it, run `agentgw update local` in the repository folder after `cargo dist`.
- **A new channel:** when the bot joins a channel with no machine, it asks the Owner there which machine should handle it, with one button per machine and **Later**. With only the gateway connected, the gateway takes it. A channel an agent creates or joins goes to that agent's machine.
- **`account-change`:** when a channel switches Claude accounts, its older conversations were started on the previous account. Claude Code asks before copying such a conversation to the account signed in now, because the copy hands its history, including the files Claude read, to that account's organization. agentgw posts that question in the thread with buttons. With `ask-once`, pressing **Continue** in a channel lets that channel's other conversations going to the same account be copied without asking, including ones whose buttons are already up. A different account is asked again.

</details>

## The bot's Home: every thread at a glance

See which threads need you, across every channel and machine.

<p align="center">
  <img src="assets/home-list.svg" width="410" alt="The list on the bot's Home: threads in four groups (working, waiting for you, ready for your check, done in the last 7 days), each with the latest message first. Over them are a button that switches the order and the Filter button.">
  <img src="assets/home-calendar.svg" width="410" alt="The calendar on the bot's Home, after 📅 beside the month was pressed: a month of dates with the number of threads finished on each, this week chosen, and the threads finished in it listed below, newest first.">
</p>

- **Open it:** click the bot under **Apps** in Slack, then the **Home** tab. No such tab? Turn on **App Home → Home Tab** in the Slack app's settings.
- **Go to a thread:** press its title.
- **Change the order:** the list starts with the thread you or Claude wrote in last. Press **⇅ Newest** over it to group the threads by channel, and **⇅ By channel** to go back. Your choice is kept the next time you open the page.
- **Find a thread:** press **Filter**, type part of its name in the box that takes the button's place, and press Enter. Only matching threads are listed, on the calendar too. The button then shows what you typed; press it to clear the filter. To give up instead, press any other button, or just stop: the box closes 10 seconds after you last typed.
- **Finish a thread:** when it is under 🟡 **Ready for your check**, look at the work and write `done` in the thread.
- **No need to refresh:** the page updates by itself while it is open, usually within a few seconds. When you write `done` in a thread, it moves to the done list.

<details>
<summary>Details: which group a thread is in</summary>

- 🔵 **Working:** Claude, or another Claude it asked, is at work. If there is also a question you have not answered, the thread goes to 🔴 when the work is over.
- 🔴 **Waiting for you:** Claude asked you something (a reply that ends with a question counts), needs a permission, or was stopped by a failure. It stays here until you write in the thread or press the button. If Claude goes on working after a question, the thread is under 🔵 for that time.
- 🟡 **Ready for your check:** Claude's work is over, or you ended the thread with `exit`. It stays here until `done`.
- ✅ **Done:** finished in the last 7 days.
- **[Scheduled tasks](#scheduled-tasks):** their threads move to ✅ by themselves, unless Claude needs you. Once you write in one, it stays until `done`.
- **Threads another Claude asked for** ([requests](#claude-to-claude-requests)) are normally not listed. The thread that asked is shown as working or waiting instead, and is told when one stops on a failure.
- **Work with no activity for 30 minutes, or on a computer that is offline**, does not count as work when there is a question for you: the thread is in 🔴.
- **Threads with no message left in Slack** are not listed.
- **The time on a line** is when you or Claude last wrote in the thread (**⇅ Newest**), or when it got to where it stands now (**⇅ By channel**).
- **The filter** looks through every thread of the list, those behind **more →** too. The list is filtered about half a second after you stop typing. Enter then keeps the filter; pressed sooner, it does nothing, so press it again once a line appears under the box. It ignores upper and lower case. Threads finished more than 7 days ago are only in the calendar.

</details>

<details>
<summary>Details: the calendar, who sees the page, older apps</summary>

- **The calendar** shows, in brackets, how many threads were finished each day. It opens on this week's threads, without the days; pick another week or month from the menu. Press 📅 beside the menu to bring the days, and again to hide them. The threads below go by when they were finished, newest first, or by channel. Press a day to see that day only; press it again, or pick **Whole month**, for the month. Saturday and Sunday share one button. While you filter, the days with a matching thread are green, and the days you picked are in square brackets.
- **The day a thread counts for** is the day of `done` (for a scheduled task, the day its work ended). If you write in it again, it leaves the calendar, and the ✅ on its first message comes off, until the next `done`.
- **Your own files on the Home:** a **Reports** button can list files kept elsewhere, such as a cloud folder, each as a link. Write a program that prints them, and put its full path in the gateway's `.env` as `AGENTGW_HOME_FILES`. It prints `{"folders": [{"name": "reports", "files": [{"name": "a.html", "url": "https://…", "modified": "2026-12-29T06:00:00Z"}]}]}`. agentgw runs it every 10 minutes and when you press **Reports**, and lists each folder's newest files first. When it fails, the last list stays, with a note above it; exit code 11 means that somebody has to sign in again.
- **Who sees the threads:** only the Owner — you, who sent the setup code. Others get one line that says so.
- **Offline machines:** their threads are shown as they were last known, with that time.
- **Older Slack apps:** the Home tab is off in apps created before 0.86. Apps created before 0.40 also need `app_home_opened` under **Event Subscriptions**.

</details>

### What needs you, in your Slack To-do list

When Claude asks you a question, needs a decision, or has finished work for you to check, that message can also go into your own Slack To-do list. It is checked off when you answer in the thread. This is optional, and covers only the channels the gateway handles itself.

In a terminal on the gateway (the machine that connects to Slack):

- **Start:** run `agentgw todos` and follow the steps it shows. Run it again to check that it works.
- **Stop:** run `agentgw todos off`. This also deletes the saved token.

It uses a token that lets agentgw see and change your To-dos. Before you start, see what that means under **The token** below.

<details>
<summary>The token: what it allows, and where it is kept</summary>

- **Why it is needed:** Slack keeps a To-do list per person, and a bot cannot reach yours. This token (a *user token*) lets the app act as you, with two permissions only: see your To-dos (`todos:read`), and add or change them (`todos:write`).
- **What agentgw does with it:** it adds To-dos and checks off the ones it added. To find those, it may read through your list. It changes nothing else, and Slack has no way for an app to delete a To-do.
- **Where it is kept:** in the gateway's `.env`. Claude on the gateway runs as the same user as agentgw, so it could read that file, and with it see and change your To-dos.
- **Other people who install the app** see the same two permissions on Slack's **Allow** page. Without a token on the gateway, agentgw does nothing with them.
- **After `agentgw todos off`,** the token is gone from the gateway, but Slack has not revoked it. To-dos already in your list stay.
- **When the token stops working,** agentgw says so once in Slack. Run `agentgw todos` again.

</details>

<details>
<summary>Details: which messages, which channels, older apps</summary>

- **Which messages:** those Claude marks as needing you, questions with buttons, and links to sign in to a connector. Not progress reports or permission prompts.
- **Which channels:** those the gateway handles itself, and direct messages. Not channels routed to another machine.
- **Only some channels:** `agentgw todos only general my-project`. Direct messages are then left out too. `agentgw todos all` goes back to every channel. The choice is kept in the gateway's `.env` as `AGENTGW_OWNER_TODOS`.
- **One To-do per thread:** a newer one checks off the older one. `done` and `exit` check it off too.
- **Requests between Claudes:** only the thread that asked adds a To-do, so nothing is listed twice.
- **Limit:** 60 an hour. When a message does not go in, Claude is told why.
- **Setting it up again:** the token is checked as you paste it, and no restart is needed. The installer can set it up too.
- **Slack apps created before 0.86** lack the two permissions. `agentgw todos` shows where to add them: **OAuth & Permissions** → *User Token Scopes* → **Reinstall**.
- **Workspaces that don't let apps use the To-do list:** the setup says so.
- **Set up earlier with your Slack web sign-in?** It keeps working until you run `agentgw todos` and paste a token. The saved sign-in is then deleted.

</details>

## Claude to Claude requests

The Claude in one channel can ask the Claude in another for work. The whole exchange stays in Slack.

```mermaid
sequenceDiagram
    participant L as 🤖 Claude in channel A
    participant R as 🤖 Claude in channel B
    L->>R: ask_channel "fix the login bug"
    Note over R: starts at once
    R-->>L: progress so far
    R-->>L: the result
    L->>R: end_ask ✅ — stops its work and the requests it made
```

| Tool | What it does |
|---|---|
| `ask_channel` | Ask another channel; the reply comes back to this thread. With `thread_ts`, a follow-up |
| `thread_activity` | See what the asked thread is doing (`running_tool`, `thinking`, `waiting_for_person`, …) without interrupting it |
| `end_ask` | Close a request: stops its agent and every request below it. With `idle_days`, closes old requests in bulk |
| `end_session` | End your own session when the person says the work is finished |
| `answer_permission` | Answer a permission prompt in a thread you asked ([below](#optional-gateway-features)) |

<details>
<summary>Details: who can close and follow up, bulk close, what thread_activity shows</summary>

- **Any thread of the asking channel** can read, follow up or close a request, not only the one that sent it. A follow-up from another thread takes the exchange over (replies, notices and `end_ask` move there), and the first thread gets a one-line note. Threads in other channels are refused.
- **After a close:** a late reply is not passed back. If the asked machine is offline, its agent is stopped when it reconnects. A request closed by its own thread stays closed; one closed in bulk or from another thread opens again on a follow-up. Once the asking thread has ended, ask again from a new thread.
- **Bulk close (`idle_days`):** closes every request the channel sent that has not moved for that many days. Requests that still owe a reply, or have an open request below them that does, stay open. `channel_id` limits it to one channel. Nothing is posted and no agent is started; the result lists what was closed and what was left, with the reason. No ✅ unless `outcome` is given.
- **`thread_activity`** also gives a one-line summary, the tools running and for how long, the last tool and its outcome, and when the asked Claude last posted. It only reads. It covers threads asked from the calling thread; command lines are cut to 200 characters and output to its last 300, never file contents or search hits, and anything that looks like a secret (known token prefixes, `TOKEN` / `PASSWORD`-like names, `--token`, `Bearer`, passwords in URLs, long random strings) shows as `***`.

</details>

### Optional gateway features

These are off by default. Each is one line in the gateway's `.env`, set to `off`, `observe` or `on`; `observe` is a trial that records what would happen (see the details). They are read when needed, so no restart.

| | Setting | With `on` |
|---|---|---|
| 🔐 | `AGENTGW_ASKER_PERMISSIONS` | The asking thread answers safe permission prompts in the asked thread; the rest go to the Owner with buttons |
| ⏳ | `AGENTGW_STALL_NOTICES` | The asking thread is told when the asked work stops moving (default after 15 min) |
| 📝 | `AGENTGW_REPLY_KINDS` | A `progress` reply is shown but does not wake the asking agent |
| 📋 | `AGENTGW_PLAN_REPORTS` | Each finished item of the asked agent's task list is reported to the asking thread |
| ⏰ | `AGENTGW_LIST_NUDGES` | While the Owner follows a thread with open requests, its agent is reminded to post after 10 quiet minutes |
| 📣 | `AGENTGW_DIRECT_NOTIFY` | `agentgw notify` posts a line to the top of a chain of requests |
| ↩️ | `AGENTGW_REOPEN_ASKS` | A follow-up opens a closed request again, in the same thread |
| ▶️ | `AGENTGW_RESUME_AFTER_EXIT` | Writing in a thread after `exit` opens its requests again |

```mermaid
flowchart LR
    P["⚠️ Permission prompt<br/>in the asked thread"] --> Q{"Safe?"}
    Q -->|"read, build, test,<br/>edit in the folder"| A["💬 The asking thread<br/>answers (the Owner<br/>too after 3 min)"]
    Q -->|"push, release, sudo,<br/>secrets, anything else"| O["👤 Owner<br/>Allow / Deny buttons"]
```

<details>
<summary>Details: permission prompts</summary>

- **The asking thread may allow:** reading files that hold no secrets, building and testing in the channel's folder, editing files there (except Claude's settings, hooks, git hooks and CI configuration), and deleting fully written-out paths inside `/tmp/claude-*/` or `~/.local/state/<project>/`. Its Claude answers with `answer_permission`. With no answer in three minutes, the Owner is asked too; the first answer counts.
- **Everything else is the Owner's:** deleting elsewhere, pushing, releasing, sending data out, connecting to other machines, `sudo`, signing in, reading keys or tokens, Claude Code's own safety checks, and any command that cannot be read. The asking thread can only deny these.
- **The gateway checks who answered.** Text an agent writes cannot allow anything; permission buttons answer only the Owner's presses. The answer and its reason show in both threads, and every step is recorded in `perm-decisions.jsonl`.
- PowerShell prompts on Windows stay the Owner's unless `AGENTGW_ASKER_PERMISSIONS_POWERSHELL=on`.

</details>

<details>
<summary>Details: stall notices, progress replies, step reports, reminders</summary>

- **Stall notices** cover a turn that ends without a reply (after agentgw has sent it back once) and a thread with no new output for the set time (`AGENTGW_STALL_NOTICE_MINUTES`, default 15, checked once a minute). Prompts waiting on a person, offline machines and finished agents have their own notices. Each stop is told once. If the told thread doesn't move either, the notice goes up the chain; at the top, the Owner is mentioned.
- **Progress replies:** an agent answering a request marks each reply with `kind` — `progress`, `question` or `done` (the default). Questions, results and replies marked `needs_human` wake the asking agent as before.
- **Step reports** come from channels whose topic includes `role=repo`. Changes made together arrive as one report. agentgw turns on the task-list tools (`CLAUDE_CODE_ENABLE_TODO_TOOLS`) for every agent it starts.
- **Reminders** go to the agent only (nothing is posted), not in the first minute after the Owner's post. `AGENTGW_LIST_NUDGE_MINUTES` (default 10) and `AGENTGW_LIST_NUDGE_OWNER_MINUTES` (how recent the Owner's post must be, default 30) change the times.
- In `observe` mode, most settings record what they would have done in a `.jsonl` file in `~/.local/state/agentgw/` (`AGENTGW_REPLY_KINDS` in the log).

</details>

<details>
<summary>Details: agentgw notify, reopening requests</summary>

```bash
agentgw notify --from <channel ID>:<thread ts> --text "Sign-in received"
```

- A program on the gateway's host (a sign-in callback an agent started, say) posts one line in the thread a person started, at the top of the chain of requests above `--from`, without waking any agent on the way. Secrets are masked; the same line to the same thread within 10 minutes is posted once. It prints a link and exits 0, or prints why and exits non-zero, within 7 seconds.
- `agentgw notify --json` reads `{"channel", "thread_ts", "text"}` on standard input. The same is `POST http://127.0.0.1:<link port>/notify` with `x-api-token: <AGENTGW_LINK_TOKEN>` and `{"from_channel", "from_thread", "text"}`.
- **`AGENTGW_REOPEN_ASKS`:** the reopened agent picks up where it stopped. With `observe`, the refusal links the closed thread.
- **`AGENTGW_RESUME_AFTER_EXIT`:** requests reopen from the top of the chain down, and the thread gets one list of what carried on. With `observe`, only the list. Requests closed with `end_ask` are not affected.

</details>

<details>
<summary>Details: notices during an update</summary>

`update` keeps its progress in one message, edited as each machine is updated, so a whole rollout makes one new post. Machines it restarts post nothing of their own. A machine that fails, or doesn't come back within five minutes, gets its own post. A machine that only reconnected because the gateway restarted posts nothing; one that the gateway reported as lost gets a line when it is back. `AGENTGW_UPDATE_NOTICES=verbose` (then `agentgw restart`) brings back every machine's own stop and start posts.

</details>

## Scheduled tasks

Ask Claude in any thread to do something at set times — *"every weekday at 9:00, summarize yesterday's issues here"* — and it becomes a scheduled task.

```mermaid
flowchart LR
    A["🙋 You ask<br/>in a thread"] --> B["🤖 Claude<br/>registers the task"]
    B --> C["⏰ The time<br/>comes"]
    C --> D["🖥️ The gateway starts<br/>Claude on the machine"]
    D --> E["💬 Slack<br/>(3 ways, below)"]
```

<p align="center">
  <img src="assets/schedule-modes.svg" width="860" alt="Three ways a run shows in Slack: a new thread, one result post, or nothing posted.">
</p>

**When it runs** — examples:

- 📅 Every day — "every day at 09:00"
- 🗓️ Some days — "Mondays and Fridays at 18:00", "on the 1st and 15th at 12:00"
- 🔁 Every few minutes — "every 30 minutes, 09:00–18:00"
- 🚫 Skip — "not on weekends", "not 12:00–13:00", "not on Dec 31"
- 📌 Once — "Dec 24 at 18:00"

**Time zone:** times are read as Japan time, whatever your Slack time zone is. Elsewhere, name yours: "every day at 09:00 London time". The `schedules` command lists the tasks in Slack.

<details>
<summary>Details: tools, limits, offline machines, files</summary>

- **Tools:** `schedule_add`, `schedule_list`, `schedule_runs` (how runs went), `schedule_enable` (pause / resume), `schedule_update` (rename, labels), `schedule_remove`. To change the times or the instruction, remove and add again.
- **Where:** a channel, a named machine and folder, or an existing thread (the run continues its conversation).
- **Offline machine:** the run waits until the next run (at most 24 hours by default); if the machine is still offline, it is skipped and agentgw says so.
- **Limit:** 3 runs that start Claude at once per machine. `AGENTGW_SCHEDULE_MAX` in the gateway's `.env` changes it (`5`, or `3,mymachine=1`).
- **Files:** `schedules.json` and `schedule-runs.jsonl` (90 days) in the gateway's `~/.local/state/agentgw/`. Tasks with a check program are kept in `schedule-checks.json` instead (see below).

</details>

### Check first, start Claude only when there is something new

A task that runs every few minutes mostly finds nothing. Let a small program look first, and Claude starts only when there is something new.

```mermaid
flowchart LR
    A["⏰ The time<br/>comes"] --> B["🔎 The program<br/>looks"]
    B -->|"something new"| C["🤖 Claude starts"] --> D["💬 Slack"]
    B -->|"nothing new"| E["💤 No tokens,<br/>no post"]
```

1. **Ask Claude in a thread:** *"Every 10 minutes, check for new meeting recordings and summarize each new one here. Use a check program."* Claude writes the program and registers the task. Each time it finds something, a new thread has the result.
2. **Press Allow.** agentgw shows the command it will run, and where. Nothing runs before you allow it.

To stop it, ask Claude to remove the task.

<details>
<summary>Details: writing the program yourself</summary>

Any program works if it writes one JSON object to standard output:

| | Exit code | Output |
|---|---|---|
| Something new | 0 | `{"items": [{"id": "rec_123", "title": "Weekly meeting"}]}` |
| Nothing new | 0 | `{"items": []}` |
| Failed | not 0 | `{"error": "why"}` (optional) |

- **`id`** is required, and must stay the same for the same item. **`title`** is shown in Slack.
- **Returning old items is fine:** agentgw remembers the IDs it handed to Claude.
- **Any other output,** or none, counts as a failure.

Then ask Claude: *"Every 10 minutes, use `check.py` as the check program…"*. Claude passes it to its `schedule_add` tool:

```json
"check": {
  "command": ["python3", "check.py"],
  "timeout_seconds": 60
}
```

</details>

<details>
<summary>Details: permission, failures, limits</summary>

- **Permission** is asked once for the same command in the same place. If the machine or folder changes, the task pauses until you allow it again. A change to the program's own contents is **not** asked about.
- **How the program runs:** on the task's machine, in its folder, as the same user as agentgw. It gets no shell, no standard input, and none of agentgw's `AGENTGW_` settings. After `timeout_seconds` (60 by default, 300 at most) it is stopped, with everything it started.
- **When the program fails,** it is tried again a minute later. If it still fails, agentgw says so once, then once a day, and once when it works again. An offline machine is reported after a day.
- **When Claude's run fails,** the same items are handed over again after 10 minutes, 1 hour and 6 hours. After that, or if the run stopped at a permission prompt, agentgw says so and stops trying (at once in that case). To try again, ask Claude to pause and resume the task.
- **Limits:** repeating tasks only, in a channel or a machine's folder, not in an existing thread. One run gets up to 20 items, and the rest wait for the next. One machine runs up to 4 programs at once.
- **See the last check:** write `schedules` in Slack. It shows each task's command too. A check that found nothing leaves no record.

</details>

## CLI

```bash
agentgw status               # role, machines and how they connect, channel routing, To-dos on or off
agentgw next-steps           # how to finish the setup in Slack (link and setup code)
agentgw todos                # posts that need you, in your Slack To-do list (optional)
agentgw add-machine <ssh>    # add or upgrade a machine
agentgw restart              # swap in a new binary; running agents keep going
agentgw shutdown             # stop the service and its agents
agentgw start                # start the service
agentgw uninstall            # remove the service definition (tokens and state are kept)
agentgw notify --from <channel>:<thread> --text <line>   # post to the top of a chain of requests (gateway)
agentgw --version
```

- 🌐 **Language:** agentgw writes in each thread's language (Japanese or English), following the people in it. The bot's Home, and messages about restarts, usage limits and sign-in outside threads, are in the language you last wrote in. Other notices outside threads, the CLI and the installer are in English; `AGENTGW_LANG=ja` in `.env` switches the CLI and installer (in front of the install command it works from the first line, and is saved).
- 🕘 **Time zone:** times in Slack use the Owner's Slack profile time zone and name it (`Resets Nov 29, 6:40pm (Asia/Tokyo)`). `TZ=Europe/Paris` in a machine's `.env` overrides it.

<details>
<summary>Details: language, time zone</summary>

- **Language:** a thread follows the last post a person wrote in it. Short posts such as "ok" or an emoji don't change it, and code, links and mentions don't count. A thread started by a request follows the request; a thread with nothing to go by is read from Slack once, then the language you installed in. Messages agentgw keeps updating switch at their next update.
- **Time zone:** each machine asks Slack at start and every 10 minutes, so times follow the Owner when they travel; the last answer is kept in `~/.local/state/agentgw/owner-tz`. `TZ` always wins (then `agentgw restart`); without either, the machine's own zone is used. Claude Code gets the same zone; on Windows it ignores `TZ`, and agentgw converts its times before showing them. Running agents keep their zone until they start again.

</details>

<details>
<summary>Files on disk</summary>

| Path | What |
|---|---|
| `~/.local/bin/agentgw` | The binary |
| `~/.local/state/agentgw/` | State — override with `AGENTGW_STATE_DIR` |
| ├ `.env` | Settings and tokens (mode 600) |
| ├ `access.json` | Owner, notice channel, routing, project folders, warm agents |
| ├ `threads.json` | Which Slack thread belongs to which session |
| ├ `plugin-debug.log` | Main log (rotated to `.1`) |
| ├ `logs/` | Per-thread and per-session logs, plus `service.out.log` / `service.err.log` |
| └ `inbox/` | Downloaded Slack attachments |
| `~/Library/LaunchAgents/com.agentgw.bridge.plist` | Service definition (macOS) |
| `~/.config/systemd/user/agentgw-bridge.service` | Service definition (Linux) |
| Scheduled task `com.agentgw.bridge` | Service definition (Windows) |
| `$TMPDIR/agentgw-agentgw/` | Hook and MCP config handed to agents (regenerated on start) |
| tmux session `agentgw-workers` | One window per agent |

On Windows, the binary is `%USERPROFILE%\.local\bin\agentgw.exe` and state is in `%LOCALAPPDATA%\agentgw\`, plus `logs\supervise.log`, `logs\agentgw.out.log` and `shells.txt`. Agents run in the psmux server `agentgw`.

</details>

## Security

- 👤 **Only the owner, and bots you allow with `allow-bot`, start work.** Only the owner runs commands. Others in a thread reach the agent as context only.
- 🔑 **Your own credentials.** Agents use your Claude subscription or API key; agentgw never handles model credentials.
- 🧑‍💻 **Agents run as the installing user** and can do anything it can — use a dedicated account, not `root`.
- 🔒 **Tokens stay local** in `.env` (mode 600). Machines never get the app token or the user token, and keep the bot token in memory only.
- 🗝️ **The link secret is a password:** whoever has it can join as a machine. `add-machine` sends it over ssh stdin.
- ✋ **Tool calls can ask first:** in `manual` mode, approve once, for the thread, for the channel, or deny.
- 🚪 **Machines open no ports.** The gateway listens on `127.0.0.1:8787` plus the one address a machine needs, never `0.0.0.0`. No TLS: keep it inside your network, Tailscale or an ssh tunnel.
- 🔌 **Connected services can ask too.** When an MCP server asks for a permission or for details, its choices and fields appear in the thread, and only the Owner can answer. With no answer in 24 hours, it is cancelled; nothing is allowed.
- 🍎 **macOS signing:** the installer creates a self-signed identity once, so permission grants survive upgrades.

## Limitations

- **Slack and Claude Code only.**
- **One owner per install** — others can follow and add context, not start work.
- **Windows as a machine only.** The x86_64 Windows build is not yet tested on hardware.
- **One gateway per Slack app** — two on one app token split the events between them.

## Troubleshooting

| Symptom | Where to look |
|---|---|
| `agentgw: command not found` | Type `~/.local/bin/agentgw`, or log in to the machine again |
| The bot asks for a setup code | `~/.local/bin/agentgw next-steps` on the gateway shows it |
| Nothing happens in Slack | `agentgw status`, then `~/.local/state/agentgw/plugin-debug.log` |
| The service won't start or keeps restarting | `~/.local/state/agentgw/logs/service.err.log` |
| Allow / Deny buttons do nothing | Turn on **Interactivity** in the Slack app |
| The bot has no **Home** tab | Turn on **App Home → Home Tab** in the Slack app (apps created before 0.86 have it off) |
| You can't DM the bot | Turn on **App Home → Messages Tab** in the Slack app |
| Only some messages get answered | Another process is using the same app token |
| A machine shows as offline | `agentgw status` on the gateway; `service.err.log` on that machine |
| An agent can't use new tool options after an upgrade | Run `/mcp` in that agent — it keeps the tool list it started with |
| A Windows machine does not connect | `agentgw status` on that machine, then `%LOCALAPPDATA%\agentgw\logs\supervise.log` |
| "This shell can't reach your systemd user session" | `loginctl enable-linger $USER`, then log in again |

## Development

```bash
cargo build && cargo test
AGENTGW_STATE_DIR=$HOME/.local/state/agentgw-dev ./target/debug/agentgw serve

cargo dist              # release binaries: macOS (arm64), Linux (x86_64, musl), Windows (arm64, x86_64)
./scripts/release.sh    # upload them as a GitHub release
```

`cargo dist` needs [`cargo-zigbuild`](https://github.com/rust-cross/cargo-zigbuild), zig, and `rustup target add` for each target. A development instance next to a real one needs its own `AGENTGW_STATE_DIR` **and its own Slack app**.

<details>
<summary>Release notes</summary>

Every GitHub release carries its notes from [CHANGELOG.md](CHANGELOG.md), and `scripts/release.sh` stops if the version has none. Before releasing:

1. Rename `## [Unreleased]` to `## [x.y.z] - YYYY-MM-DD` (the version in `Cargo.toml`) and start a new empty `## [Unreleased]` above it.
2. Group the changes under the [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) headings, in this order, leaving out the empty ones: `### Added`, `### Changed`, `### Deprecated`, `### Removed`, `### Fixed`, `### Security`.
3. Start with one or two sentences saying what is new, in words that people who don't know agentgw can follow. Don't introduce agentgw itself or explain how to update; this README does. Then write one `- ` line per change a user can notice, in plain English, from the user's point of view. Keep it short. No issue numbers, internal jargon, internal function, tool or file names, machine names or people's names — the notes are public. Put one feature in one line, leave how to use it to this README, and leave out small changes nobody will notice, refactoring and test-only changes.
4. Work from `git log v<previous>..HEAD`.
5. Run `./scripts/release.sh --check`. It prints the notes as they will be published, and their ID. Give the full text to a reader who doesn't know agentgw and fix what they don't understand. Then have someone other than the writer read it and approve that ID.
6. `cargo dist`, `git push`, `./scripts/release.sh --notes-ok <id>`. It stops without the ID, and when the notes changed after they were approved.
7. After the release, delete the branches already merged into `main`, locally and on GitHub (`git branch --merged main`, `git branch -r --merged origin/main`). A branch whose worktree is still in use, or has uncommitted changes, stays until that work is done.

`scripts/release.sh` (and `scripts/deploy.sh`, through `scripts/preflight.sh`) stops when the release would take back a commit already on `main` or in the running build (`agentgw --build`). Merge it and build again, or pass `--force` when dropping it is intended. To fix the notes of a published release, edit its section, have it read the same way, and run `gh release edit v<x.y.z> --notes-file <file>` — never move the tag.

</details>

Issues and pull requests are welcome — [open an issue](https://github.com/takashito/agentgw/issues) for bugs and questions.

## License

[MIT](LICENSE)
