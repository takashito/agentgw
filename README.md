<div align="center">

<h1>agentgw</h1>

<p><b>Slack as the front end for Claude Code on every machine you own — no terminals, no multiplexer to juggle.</b></p>

[![Release](https://img.shields.io/github/v/release/takashito/agentgw?style=flat-square&labelColor=black)](https://github.com/takashito/agentgw/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-green?style=flat-square&labelColor=black)](LICENSE)
[![Platform](https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows-lightgrey?style=flat-square&labelColor=black)](#requirements)
[![Built with Rust](https://img.shields.io/badge/built%20with-Rust-dea584?style=flat-square&labelColor=black&logo=rust)](https://www.rust-lang.org/)

[Quick start](#quick-start) · [Slack app](#slack-app-setup) · [Adding machines](#adding-machines) · [Commands](#slack-commands) · [Security](#security) · [日本語](README.ja.md)

</div>

agentgw is a small service that connects one Slack bot to Claude Code on every machine you own. Post in a channel and a Claude Code agent starts **on the machine that channel belongs to**, in that project's directory, and answers in the thread — showing its progress as it goes and asking for your approval in Slack when it needs it.

<p align="center">
  <img src="assets/thread.svg" width="780" alt="A Slack thread: you ask agentgw to fix flaky tests; a live progress message lists the tools Claude Code runs; a permission request with Allow and Deny buttons; the agent replies with the fix.">
</p>

## Why agentgw?

agentgw drives the **official Claude Code CLI** on your own machines. Compared with Claude Code's own Remote Control, it adds:

### 🚀 Start a session on any machine, any time

Post in Slack and a new Claude Code session starts on the machine that handles the channel. Nothing has to be running there beforehand — no `claude remote-control` left open per project. agentgw runs as a service on every connected machine.

### ↩️ Pick up any past session

When an agent has gone quiet and been put away, reply in its thread: the same conversation resumes on the same machine, whenever you come back to it.

### 🔎 Every session, searchable and linkable

Every session on every machine lives in one Slack workspace. Find past work across all of them with Slack search, and hand another session's result to the agent you're talking to by pasting the thread or message link — even when it ran on a different machine.

### 💬 Slack is the interface

One place for every agent on every machine, so there's no juggling terminals with cmux or herdr. Interrupt an agent with a 🛑 reaction, edit a message to revise the request or delete it to take it back, and send files either way.

### ⚡ Agents that are ready, and tidy up after themselves

Turn on `warm` in a channel and an agent waits in its project ahead of time, so a new thread gets an answer right away (off by default — otherwise the agent starts when the thread does). Agents that sit idle are put away on their own.

## Features

<table>
<tr>
<td width="50%" valign="top">

**🧵 One thread, one session**<br>
Each thread gets its own agent — a real Claude Code session in `tmux`. Reply to continue; sessions survive restarts and upgrades of agentgw.

</td>
<td width="50%" valign="top">

**🖧 A fleet, one Slack app**<br>
One **gateway** holds the Slack connection. Your other **machines** dial out to it, so they need no open ports. `route <machine>:<path>` hands a channel to a machine and picks the folder it works in.

</td>
</tr>
<tr>
<td valign="top">

**🚀 Add a machine in one command**<br>
`agentgw add-machine user@host` ships the binary over ssh, installs the service, connects it, and waits until the gateway sees it.

</td>
<td valign="top">

**🔌 Links that pick themselves**<br>
Tries a direct connection (e.g. over Tailscale) first; if that doesn't come up, the gateway keeps an ssh tunnel open instead.

</td>
</tr>
<tr>
<td valign="top">

**👀 Live progress**<br>
One message per turn, updated as tools run — files read, commands run, edits made — and folded away when the turn ends.

</td>
<td valign="top">

**🔐 Approvals as buttons**<br>
In `manual` mode each tool call asks first, with **Allow** and **Deny** buttons in the thread.

</td>
</tr>
<tr>
<td valign="top">

**🎛️ Control from chat**<br>
Model, effort and permission mode; compact; usage; stop with a 🛑 reaction; `resume` hands the session to your local terminal.

</td>
<td valign="top">

**📦 One static binary**<br>
A single Rust binary per machine, running as a `launchd` agent or a `systemd` user unit. Nothing else to install or babysit.

</td>
</tr>
<tr>
<td valign="top">

**🔔 Bots can start work**<br>
Let a bot's messages through with `allow-bot`, and an alert from monitoring or CI can start an investigation — with a guard against two bots answering each other forever.

</td>
<td valign="top">

**🔑 Sign-in per machine**<br>
Each machine checks its own Claude Code sign-in and tells you when it lapses; send `login` in a channel that machine handles to sign in again.

</td>
</tr>
</table>

## How it works

```mermaid
flowchart LR
    S(["Slack"]) <-->|Socket Mode| P["agentgw<br/>gateway"]
    P --> WP["Claude Code agents<br/>in tmux"]
    C1["agentgw<br/>machine: build-box"] -->|outbound WebSocket| P
    C2["agentgw<br/>machine: homelab"] -->|ssh tunnel| P
    C1 --> W1["Claude Code agents<br/>in tmux"]
    C2 --> W2["Claude Code agents<br/>in tmux"]
```

1. **You post** in a channel or thread.
2. **The gateway** receives it over Slack Socket Mode and passes it to the machine that owns the channel — or keeps it, if the channel has no owner.
3. **That machine** hands it to the thread's agent, starting one in the channel's project directory if needed.
4. **The agent** replies through agentgw's MCP tools, with progress and permission prompts along the way.

An agent has the same MCP servers as a plain `claude` on that machine — your user config, plugins, claude.ai connectors and the directory's `.mcp.json` — plus agentgw's. Servers in a `.mcp.json` are approved without asking, since a prompt would stall the agent.

Only the gateway reads Slack's event stream. Other machines get the bot token over the link and keep it in memory only; the app token never leaves the gateway.

## Requirements

| | |
|---|---|
| **OS** | macOS or Linux for the gateway; macOS, Linux or [Windows](#windows-machines) for the other machines. Prebuilt binaries: Apple Silicon Mac, x86_64 Linux, Windows on ARM64 and x86_64. Other targets build from source. |
| **Claude Code** | [Installed](https://docs.claude.com/en/docs/claude-code) and signed in on every machine |
| **tmux** | Installed by the installer if missing (on Windows, [psmux](https://github.com/marlocarlo/psmux)) |
| **Slack** | A workspace where you can create an app — [one click](#slack-app-setup) |

## Quick start

**1. Create the Slack app**

[![Create the Slack app](https://img.shields.io/badge/Create_the_Slack_app-4A154B?style=for-the-badge&logo=slack&logoColor=white)](https://api.slack.com/apps?new_app=1&manifest_json=%7B%22%5Fmetadata%22%3A%7B%22major%5Fversion%22%3A1%2C%22minor%5Fversion%22%3A1%7D%2C%22display%5Finformation%22%3A%7B%22background%5Fcolor%22%3A%22%23262626%22%2C%22description%22%3A%22Run%20Claude%20Code%20on%20your%20own%20machines%20and%20drive%20it%20from%20Slack%22%2C%22name%22%3A%22agentgw%22%7D%2C%22features%22%3A%7B%22agent%5Fview%22%3A%7B%22agent%5Fdescription%22%3A%22Run%20Claude%20Code%20on%20your%20own%20machines%20and%20drive%20it%20from%20Slack%22%7D%2C%22app%5Fhome%22%3A%7B%22home%5Ftab%5Fenabled%22%3Afalse%2C%22messages%5Ftab%5Fenabled%22%3Atrue%2C%22messages%5Ftab%5Fread%5Fonly%5Fenabled%22%3Afalse%7D%2C%22bot%5Fuser%22%3A%7B%22always%5Fonline%22%3Atrue%2C%22display%5Fname%22%3A%22agentgw%22%7D%7D%2C%22oauth%5Fconfig%22%3A%7B%22scopes%22%3A%7B%22bot%22%3A%5B%22app%5Fmentions%3Aread%22%2C%22assistant%3Awrite%22%2C%22channels%3Ahistory%22%2C%22channels%3Aread%22%2C%22channels%3Awrite%2Einvites%22%2C%22channels%3Awrite%2Etopic%22%2C%22chat%3Awrite%22%2C%22files%3Aread%22%2C%22files%3Awrite%22%2C%22groups%3Ahistory%22%2C%22groups%3Aread%22%2C%22im%3Ahistory%22%2C%22im%3Aread%22%2C%22im%3Awrite%22%2C%22mpim%3Ahistory%22%2C%22mpim%3Aread%22%2C%22reactions%3Aread%22%2C%22reactions%3Awrite%22%2C%22users%3Aread%22%5D%7D%7D%2C%22settings%22%3A%7B%22event%5Fsubscriptions%22%3A%7B%22bot%5Fevents%22%3A%5B%22agent%5Fsession%5Fstopped%22%2C%22agent%5Fsession%5Ftitle%5Fchanged%22%2C%22app%5Fmention%22%2C%22app%5Fhome%5Fopened%22%2C%22member%5Fjoined%5Fchannel%22%2C%22message%2Echannels%22%2C%22message%2Egroups%22%2C%22message%2Eim%22%2C%22message%2Empim%22%2C%22reaction%5Fadded%22%2C%22reaction%5Fremoved%22%5D%7D%2C%22interactivity%22%3A%7B%22is%5Fenabled%22%3Atrue%7D%2C%22socket%5Fmode%5Fenabled%22%3Atrue%2C%22token%5Frotation%5Fenabled%22%3Afalse%7D%7D)

Pick a workspace and click **Create**, then collect two tokens: **Install to Workspace** → *Bot User OAuth Token* (`xoxb-…`), and **Basic Information → App-Level Tokens** → a token with `connections:write` (`xapp-…`).

**2. Install on the gateway machine**

Pick a machine that stays on — a home server, a NAS or a small VM. Everything goes through the gateway, so when it sleeps every machine goes quiet. A laptop you carry around works better as one of the machines: it drops off when it sleeps and comes back when it wakes, without affecting the others.

```bash
bash -c "$(curl -fsSL https://raw.githubusercontent.com/takashito/agentgw/main/scripts/install.sh)"
```

It downloads the binary, installs the service, asks for the two tokens, and shows a **setup code** (`agentgw status` shows it again until an owner is set).

> [!NOTE]
> Use `bash -c "$(curl …)"`, not `curl … | bash` — piping takes the terminal away, and the installer can't ask for your tokens.

**3. Become the owner**

Invite the bot to a channel or send it a DM. While it has no owner, it asks for the setup code. Send the code, and the bot signs Claude Code on the gateway in to **your** Claude account: you get a sign-in link, and paste the code from that page back. When the sign-in succeeds you become the **owner**, the only person the bot works for, and the setup code stops working.

> Already use an API key? If Claude Code on the machine is set up with one, agents use it. agentgw itself never sees model credentials.

**4. Use it**

Mention the bot in a channel (or DM it). Every thread is its own session.

<details>
<summary><b>Build from source</b></summary>

```bash
git clone https://github.com/takashito/agentgw.git && cd agentgw
cargo build --release
./scripts/install.sh --from target/release/agentgw
```

</details>

## Slack app setup

The button above opens Slack's *Create an app from a manifest* page with [`slack-app-manifest.json`](slack-app-manifest.json) filled in: scopes, events, Socket Mode, Interactivity and the DM tab. The installer shows the same link (and opens it) when it asks for your tokens.

<details>
<summary><b>Setting the app up by hand</b></summary>

Create an app **From a manifest** at [api.slack.com/apps](https://api.slack.com/apps) and paste [`slack-app-manifest.json`](slack-app-manifest.json). These fail silently when they're missing:

- **Socket Mode** on — agentgw never opens a public endpoint.
- **Interactivity** on, even with Socket Mode — otherwise the Allow / Deny buttons never arrive.
- **App Home → Messages Tab** on and not read-only — otherwise nobody can DM the bot.

</details>

## Adding machines

From the gateway:

```bash
agentgw add-machine user@host                   # any ssh destination, ~/.ssh/config aliases included
agentgw add-machine user@host --name build-box  # name the machine (default: its hostname)
agentgw add-machine user@host -i ~/.ssh/id_ed25519  # the key to offer
agentgw add-machine user@host -p                # let ssh ask for a password (once)
agentgw add-machine user@host -n                # measure the route again instead of reusing the last one
```

Then hand it a channel — in that channel, mention the bot and type `route build-box:~/dev/app`.

`add-machine` checks the remote OS, sends the matching binary and the installer, links the machine, starts the service and **watches until the link comes up** (the machine's own log and the gateway's view, either one). Run it again later to bring that machine to the gateway's version.

The link is chosen by measuring, not guessing. Every candidate is asked at once, **from the machine**,
and the question is whether the gateway itself answers there — `/status` says `unauthorized` without a
token, which nothing else does. An address the gateway doesn't listen on yet is opened for the length of
the question, and for good once that route is chosen.

| Link | How | Used when |
|---|---|---|
| **Direct** | The machine dials the gateway — its Tailscale name, its LAN address, or `AGENTGW_LINK_PUBLIC_URL` if you set one | The gateway answered there when the machine asked |
| **SSH tunnel** | The gateway keeps `ssh -N -R` open to the machine, which dials its own loopback | Nothing direct answered |

When more than one works you are asked which; one is taken without asking. **Measuring says who answers,
and only a real link says a route works**, so what is measured is an order: each is set up and watched in
turn until one carries the link, with the ssh tunnel last. The one that worked is remembered on the
gateway, so the next `add-machine` starts there — `-n` measures again.

`install` never asks where to listen: a gateway starts on loopback alone, and `add-machine` opens the one
address a machine turns out to need.

`agentgw status` on the gateway lists each machine and how it is connected, and `machines` in Slack shows
where each one is reachable.

### Reassigning channels and removing machines

The same changes can be made from the gateway's terminal, without being in the channel:

```bash
agentgw route C0123456789 build-box:~/dev/app   # hand a channel (ID or #name) to a machine and folder
agentgw unroute '#old-project'                  # take a channel's assignment away; the gateway handles it afterwards
agentgw remove-machine build-box                # forget a machine that is gone, with its channel assignments
```

Each command first shows what would change and changes nothing; add `--yes` to apply it. `route` checks
that the folder exists on that machine before anything changes. Threads already running in a channel stay
on the machine they are on. `remove-machine` refuses a machine that is still connected (stop agentgw on it
first), and a removed machine that connects again does not get its old channels back.

### Windows machines

Windows is supported as a machine; the gateway requires macOS or Linux. Windows does not run an SSH server by default, so a Windows machine is installed on the machine itself with `install.ps1` rather than with `add-machine user@host`.

**Requirements**

| | |
|---|---|
| **OS** | Windows 11, ARM64 or x86_64 |
| **Claude Code** | The standalone CLI ([install](https://docs.claude.com/en/docs/claude-code)), signed in |
| **psmux** | [psmux](https://github.com/marlocarlo/psmux) (tmux for Windows). Installed with `winget` if missing |
| **Network** | The machine must reach the gateway over Tailscale or at `AGENTGW_LINK_PUBLIC_URL`. No inbound ports are opened |

**Installation**

1. On the gateway, generate a connection string for the new machine:

   ```bash
   agentgw add-machine --print win-box
   ```

   The connection string grants access to the gateway. Keep it secret.

2. On the Windows machine, in PowerShell started with **Run as administrator** (Windows PowerShell 5.1 or PowerShell 7):

   ```powershell
   irm https://raw.githubusercontent.com/takashito/agentgw/main/scripts/install.ps1 -OutFile install.ps1
   powershell -ExecutionPolicy Bypass -File install.ps1
   ```

   The installer checks psmux and Claude Code, downloads the binary for the CPU and verifies its checksum, prompts for the machine name and the connection string, and registers the service.

3. Route a channel to the machine: in that channel, mention the bot and type `route win-box:C:\path\to\project`.

**Service**

agentgw runs as a scheduled task, `com.agentgw.bridge`, that starts at boot and runs whether or not the user is signed in. Registering it requires administrator rights and the account password; the password is passed to Task Scheduler and is not stored by agentgw. `restart`, `shutdown`, `start`, `status`, `uninstall` and `update` behave as on macOS and Linux. Updates are delivered by `update`; `install.ps1` is needed only for the first installation.

**Shells**

| Claude Code tool | Shell |
|---|---|
| Bash | Git Bash, when installed |
| PowerShell | PowerShell 7 when available, otherwise Windows PowerShell 5.1 |

The Microsoft Store edition of PowerShell 7 cannot start without an interactive sign-in and is not used. agentgw detects the available shells when the service starts; `agentgw status` reports the result.

## Slack commands

Mention the bot followed by the command (the bot is named `agentgw` unless the Slack app was renamed), or type in a thread it's working in.

| Command | What it does |
|---|---|
| `stop` | Stop the current turn (a 🛑 reaction works too) |
| `exit` · `bye` | End this thread's agent; your next message resumes it. Requests this thread sent to other channels are closed with it and do not resume; a line in the thread lists them |
| `done` | Mark the thread done (✅ on its first message) and end its agent. While the agent is running, `done` goes to it first: if it had asked you to do something, it takes `done` as "I did it" and carries on. Like `exit`, it closes the requests this thread sent |
| `compact` | Compact the context, with a progress bar |
| `model [fable\|opus\|sonnet\|haiku]` | Show or switch the model |
| `effort [low\|medium\|high\|xhigh\|max\|…]` | Show or set the effort level |
| `mode [manual\|plan\|edit\|auto]` | Show or switch the permission mode |
| `context` | This agent's context usage |
| `resume` | The command to continue this session in your own terminal |
| `usage` | Your Claude subscription usage |
| `status` | Version, active threads and warm agents |
| `route` | Which machine handles this channel and the others |
| `machines` | The gateway and every machine: how each one links, the address it links from, and the version it runs |
| `rename-machine <old> <new>` | Give a machine a new name: its channels and threads follow it. The machine has to be connected |
| `update [version]` | Install the latest release on the gateway, then on each machine in turn (`agentgw update` from the gateway's terminal does the same). To try a build without releasing it, run `agentgw update local` in the repository folder after `cargo dist`, on the gateway or any machine |
| `schedules [label]` | List the [scheduled tasks](#scheduled-tasks), or only those with that label |
| `pwd` | Show where this thread works |
| `cd <path>` · `cd <machine>[:<path>]` | Move **this thread** to that folder, or to that machine — conversation and all. If the folder doesn't exist, buttons offer to create it |
| `route <path>` · `route <machine>[:<path>]` | Set **this channel's** folder and machine, which decides where the threads it starts next begin. If the folder doesn't exist, buttons offer to create it, and a Yes also moves the session running in this thread |
| `warm on\|off` | Keep an agent started ahead of time for this channel (off by default) |
| `set-home` | Send notices (online, offline, errors) to this channel |
| `allow-bot @bot` · `remove-bot @bot` | Let another bot's messages start work |
| `login` · `logout` | Sign this machine's Claude Code in to your account · sign it out and stop its agents (the owner is kept) |
| `help` | All commands |

When the bot is added to a channel that has no machine yet, it asks the Owner in that channel which machine should handle it, with one button per connected machine and a **Later** button. The chosen machine works in its home folder; `route <machine>:<path>` picks another folder. When only the gateway is connected, the gateway takes the channel without asking. A channel that an agent creates with `create_channel`, or brings the bot into with `join_channel`, goes to that agent's machine without asking. A channel that already has a machine keeps it.

The Claudes in different channels ask each other for work with the `ask_channel` tool. A request starts in the other channel at once, its reply comes back to the thread that asked, and the asking Claude closes the thread it asked with `end_ask` once it is done — as completed (✅) or as no longer wanted. A Claude can also end its own session with `end_session` when the person says the work is finished. The whole exchange stays in Slack.

Closing a request stops the asked Claude at once, even in the middle of its work, and closes every request that thread sent in turn, all the way down. A reply that arrives after a request was closed is not passed back. If the asked thread's machine is offline, its agent is stopped when the machine reconnects. Ending a thread with `exit`, `done` or `end_session` closes the requests it sent in the same way.

Any thread of the channel that asked can close a request, not only the thread it belongs to. A request closed from another thread is marked, and a follow-up to it (`ask_channel` with its `thread_ts`) opens it again.

To clean up old requests in bulk, call `end_ask` with `idle_days` instead of `thread_ts`. It closes every request the channel sent, from any of its threads, that has not moved for that many days. Requests that still owe a reply, or that have an open request below them that owes one, stay open. Requests into other channels can be left out by giving `channel_id`. A bulk close is quiet: nothing is posted in the closed threads, and no agent is started. The result lists the closed requests and counts the ones left open, with the reason. Each closed request is marked, so a follow-up opens it again. Without `outcome`, a bulk close does not add ✅.

While a request is running, the asking Claude can check on it with `thread_activity` instead of interrupting it. The answer always carries a one-word `state` — `running_tool`, `thinking`, `waiting_for_permission`, `waiting_for_person`, `turn_ended`, `turn_failed`, `idle`, `no_agent`, `machine_offline` or `no_answer` — with a one-line summary, the tools running and for how many seconds, the last tool with its outcome, and when the asked Claude last posted to its thread. Reading changes nothing in the asked thread.

Any thread of the channel that asked can do this, not only the thread that sent the request. This lets a request that has gone quiet be picked up from a fresh thread. A follow-up (`ask_channel` with the asked `thread_ts`) sent from another thread of the same channel takes the exchange over: replies, notices that a person is needed, and `end_ask` move to that thread, and the thread that asked first gets a one-line note. Threads in other channels cannot read or follow up a request, and a request closed by the thread it belongs to stays closed. Once the thread that asked has ended (`exit`, `done`, `end_session`), its requests are closed too and can no longer be taken over: ask again in a new thread.

Two settings in the gateway's `.env` let closed requests carry on in the same thread instead of a new one. Each takes `off` (the default), `observe` or `on`, and is read when it is needed, so no restart is required.

- `AGENTGW_REOPEN_ASKS`: with `on`, a follow-up from the channel that asked opens a closed request again, however it was closed, and its agent picks up the conversation where it stopped. With `observe`, the follow-up is still refused, and the refusal links the closed thread. Requests closed in bulk or from another thread open again on a follow-up in every mode.
- `AGENTGW_RESUME_AFTER_EXIT`: when a person types `exit` in a thread, the requests it had made are closed and their agents stop. With `on`, writing in that thread again opens those requests again, from the top of the chain down, and the thread gets one list of what carried on. With `observe`, the thread only gets the list. Requests closed with `end_ask` are not affected.

- **Scope:** only threads asked from the calling thread with `ask_channel` (ended ones included). Any other thread is refused.
- **Masking:** command lines are cut to 200 characters and output to its last 300. Only a command's output or a failure's message is passed on, never a file's contents or search hits. Values that look like secrets are replaced with `***`: tokens with a known prefix (`xoxb-`, `ghp_`, `sk-`, `AKIA` and others), values of variables and fields whose name contains `TOKEN`, `SECRET`, `PASSWORD`, `API_KEY` and the like, the word after `--token`, `--password`, `Bearer` and similar, passwords in URLs, and long random-looking strings.

### Notices during an update

`update` keeps its progress in one message, edited as each machine is updated. While it runs, the machines it restarts post nothing of their own: no "going offline", no "lost the connection", no "online". Editing a message does not notify anyone, so a whole rollout makes one new post. A machine that fails to update, or does not come back within five minutes, gets a new post of its own in the notice channel. A machine that drops while it is not being updated is reported as usual.

A machine that only reconnected — because the gateway restarted — no longer posts "online": its process kept running. When the gateway has reported a machine as lost, it posts one line when that machine is connected again.

To have every machine post its own stop and start during an update, as before, set `AGENTGW_UPDATE_NOTICES=verbose` in the gateway's `.env` and run `agentgw restart`. The default is `quiet`.

### Permission prompts in asked threads

When the agent in an asked thread stops at a permission prompt, the gateway decides who answers it. The thread that asked for the work may allow a short list of safe actions: reading files that hold no secrets, building and testing in the channel's folder, editing files there (except Claude's settings, hooks, git hooks and CI configuration), and deleting fully written-out paths inside `/tmp/claude-*/` or `~/.local/state/<project>/`. Everything else — deleting elsewhere, pushing, releasing, sending data out, connecting to other machines, `sudo`, signing in, reading keys or tokens, Claude Code's own safety checks, and any command that cannot be read — is the Owner's.

- **Prompts the asking thread may decide** go to that thread. Its Claude answers with the `answer_permission` tool (allow or deny, with a reason). If nobody answers within three minutes, the Owner is asked too; the first answer counts.
- **The Owner's prompts** go to the Owner at once, with **Allow** and **Deny** buttons on the notice. The asking thread can only deny them.
- **Who answered is checked by the gateway**: an answer counts only from the thread that asked for the work, or from the Owner's own button press. Text that an agent writes cannot allow anything.
- **The answer is shown in both threads** as `allowed by #channel` or `denied by #channel` (the channel that asked), or `allowed by @person` for the Owner's button, with the reason.
- **Every step is recorded** in `~/.local/state/agentgw/perm-decisions.jsonl` on the gateway, and the answer and its reason are shown in both threads.

This is off by default. Set `AGENTGW_ASKER_PERMISSIONS` in the gateway's `.env`: `off` (a plain "a person is needed" notice), `observe` (the same notice, with who could decide, and the record) or `on`. The value is read for each prompt, so no restart is needed.

PowerShell prompts on Windows machines stay the Owner's unless `AGENTGW_ASKER_PERMISSIONS_POWERSHELL=on` is also set.

Permission buttons answer only the Owner's presses.

### Stall notices for asked threads

The thread that asked for work can hear when that work stops, so it does not have to keep checking:

- **A turn ends without an answer**: the agent in the asked thread ends its turn without `reply`, `no_reply` or an ask of its own. agentgw first sends it back to the agent once, as before; the asking thread is told only if that turn ends quietly too. It is not told while the asked thread is waiting on an ask of its own, until that ask is closed with `end_ask` (a progress reply from below does not end the wait).
- **No movement**: the asked thread is mid-turn (thinking, or a tool running) with no new output for the set time, or a request is owed and no turn has started. Prompts waiting on a person, machines offline and agents that have gone are reported by their own notices, not this one. The gateway checks once a minute, so a notice comes between the set time and one minute later.
- **Once per stop**: the same stop is told once; it is told again only after the thread has moved.
- **Up the chain**: if the thread that was told does not move within the same time, the thread that asked it is told, and so on. At the top, the Owner is mentioned.

The agent receives these as notices from agentgw, not as answers from the asked thread. This is off by default. Set `AGENTGW_STALL_NOTICES` in the gateway's `.env`: `off`, `observe` (nothing is posted; what would have been told is written to `~/.local/state/agentgw/stall-notices.jsonl`) or `on`. `AGENTGW_STALL_NOTICE_MINUTES` sets the time (default 15). Both are read at each check, so no restart is needed.

### Progress replies from asked threads

An agent answering a request from another channel says what each reply is with `reply`'s `kind`: `progress` (work under way), `question` (the asking agent must answer) or `done` (the result; the default when `kind` is left out). With this on, a progress reply is still linked in the asking thread but does not wake the agent there, and the request stays open, so a stop after a progress reply is still reported as a stall. Questions, results and replies marked `needs_human` wake it as before.

This is off by default. Set `AGENTGW_REPLY_KINDS` in the gateway's `.env`: `off`, `observe` (every reply is delivered as before; each progress reply that would have been held is written to the log) or `on`. It is read for each reply, so no restart is needed.

### Step reports from asked threads

An agent working on a request often keeps a task list (Claude Code's `TaskCreate` / `TaskUpdate` or `TodoWrite` tools). agentgw reads that list as the agent changes it, and each time an item is finished, or items are added or removed, it tells the thread that made the request: the whole plan, which items are finished and which one is under way. This happens whether or not the agent remembers to report, and it wakes the agent in the asking thread (unlike a progress reply), so it can check the work step by step and steer it in time. The request stays open. Changes made together (for example, a new plan of three items) arrive as one report, sent when the agent moves on to other work or its turn ends. The same plan also appears in the progress copy in the asking thread. A request whose agent keeps no task list is not affected. Step reports come only from channels whose topic includes `role=repo`: a lead channel's own task list does not wake the thread that asked it, because the lead is expected to check its repos' work and report that itself. agentgw turns the task-list tools on for every agent it starts (`CLAUDE_CODE_ENABLE_TODO_TOOLS`), since Claude Code leaves them out for current models by default; this applies to agents started after the update.

This is off by default. Set `AGENTGW_PLAN_REPORTS` in the gateway's `.env`: `off`, `observe` (nothing is posted or delivered; each report is written to `~/.local/state/agentgw/plan-reports.jsonl`) or `on`. It is read for each report, so no restart is needed.

### Reminders to report while the Owner is following

When the Owner is following a thread — they posted in it within the last 30 minutes — and that thread has requests of its own still open, agentgw reminds the agent in it to post where the work stands if no progress has shown there for 10 minutes. Progress is what the Owner can see in the thread: a post by the agent, or a change to the progress copy of one of its requests (a progress reply, a step report or an answer from the asked thread). The 10 minutes start again at each of these. The agent working without posting does not restart them, nor does agentgw redrawing the list of requests. The reminder reaches the agent even in the middle of a turn, and nothing is posted in the thread. It does not come in the first minute after the Owner posts, while the agent is picking the post up.

This is off by default. Set `AGENTGW_LIST_NUDGES` in the gateway's `.env`: `off`, `observe` (nothing is sent; each reminder that would have been sent is written to `~/.local/state/agentgw/list-nudges.jsonl`) or `on`. `AGENTGW_LIST_NUDGE_MINUTES` sets the time (default 10) and `AGENTGW_LIST_NUDGE_OWNER_MINUTES` how recent the Owner's post must be (default 30). All are read at each check, so no restart is needed.

### Notices straight to the top of a chain of asks

A program on the gateway's host — a sign-in callback that an agent started, say — can tell the person at the top of a chain of asks that something happened, without waking any agent on the way:

```bash
agentgw notify --from <channel ID>:<thread ts> --text "Sign-in received"
```

`--from` is the thread the program works for (an asked thread). The gateway follows the asks up from it to the thread a person started and posts the line there, prefixed with the channel it came from. The threads in between get nothing. A thread nobody asked gets the line itself. Anything that looks like a secret is masked, and the same line to the same thread within 10 minutes is posted once. On success it prints a link to the post and exits 0; otherwise it prints why and exits non-zero. A caller that already has JSON can pass it on standard input instead: `agentgw notify --json` reads `{"channel": "C…", "thread_ts": "…", "text": "…"}` and ignores other fields. It gives up after 7 seconds. Run it on the gateway: only the gateway keeps the chains of asks. The same request can be sent as `POST http://127.0.0.1:<link port>/notify` with the header `x-api-token: <AGENTGW_LINK_TOKEN>` and the body `{"from_channel": "C…", "from_thread": "…", "text": "…"}`.

This is off by default. Set `AGENTGW_DIRECT_NOTIFY` in the gateway's `.env`: `off` (refused), `observe` (nothing is posted; the answer and the log say where it would go) or `on`. It is read for each call, so no restart is needed.

## Scheduled tasks

A scheduled task is an instruction that agentgw gives to a Claude at set times: a morning summary, a weekly check, a reminder at a given hour. Ask the Claude in any thread to set one up, in plain words ("every weekday at 9:00, summarize yesterday's issues in this channel"); it registers the task with the `schedule_add` tool. The gateway keeps the tasks and starts each run, so they run on any machine. A run for a machine that is offline waits until the task's next run (at most the hold time, 24 hours by default): if the machine connects by then, the run goes ahead; if not, it is skipped and agentgw says the machine stayed offline.

**When it runs.** A task runs at given times (each once), at repeating times, or both:

- every day at a time, on chosen weekdays, or on chosen days of the month;
- every so many minutes (at least one), optionally only between two times of day;
- with exceptions: weekdays, dates, spans of the day (a lunch break), or single times to skip.

Times are wall-clock times in the task's time zone (an IANA name such as `Europe/London`; Japan time when none is given), so "09:00 in London" stays at 09:00 through daylight saving changes. Runs missed while agentgw was stopped run once together when it starts again, or are skipped, as the task says.

**Where it runs.** A task runs in a channel (on that channel's machine and folder), on a named machine and folder, or in an existing thread, where it carries on that thread's conversation.

**How a run shows.** Each task has a mode:

| Mode | What appears in Slack |
|---|---|
| `thread` (default) | A new thread with the work, as if a person had asked. In an existing thread, the run is queued behind the thread's current work. |
| `result` | One post with the result. The Claude works out of sight and writes its result in a single reply. |
| `none` | Nothing. The result is kept for `schedule_runs`. |

Posts can go to another channel or thread than the one the task runs in. A run that fails is always reported, in its thread or in the notice channel.

**Managing tasks.** Each task has an ID (`S12`) and a short name; each run has an ID too (`S12-R5`), shown in its posts. The Claude manages tasks with these tools:

| Tool | What it does |
|---|---|
| `schedule_add` | Register a task. A Claude names it when the person gave no name |
| `schedule_list` | List the tasks: times, mode, on or off, next run, and how the latest run went |
| `schedule_runs` | How a task's latest 20 runs went, or one run in full: times, machine, session, result, links, and optionally an excerpt of its conversation |
| `schedule_enable` | Turn a task off or on. Runs that came due while it was off do not run |
| `schedule_update` | Rename a task or change its labels (up to two words used to group tasks in the list) |
| `schedule_remove` | Remove a task |

To change a task's instruction, times, place or mode, remove it and add it again. In Slack, the `schedules` command lists the tasks, and `schedules <label>` only those with that label.

**Limits.** On each machine, at most three runs that start a Claude go at once. A run over the limit waits for a free slot until the task's next run, and is skipped if none frees up. Set `AGENTGW_SCHEDULE_MAX` in the gateway's `.env` to change it, for every machine (`5`) or per machine (`3,mymachine=1`).

The gateway keeps the tasks in `~/.local/state/agentgw/schedules.json` and a record of every run, kept 90 days, in `schedule-runs.jsonl` next to it.

## CLI

```bash
agentgw status               # role, machines and how they connect, channel routing
agentgw add-machine <ssh>    # add or upgrade a machine
agentgw restart              # swap in a new binary; running agents keep going
agentgw shutdown             # stop the service and its agents
agentgw start                # start the service
agentgw uninstall            # remove the service definition (tokens and state are kept)
agentgw notify --from <channel>:<thread> --text <line>   # post one line to the top of a chain of asks (gateway)
agentgw --version
```

What agentgw posts in a Slack thread (progress, notices, request lines, the list of requests) is written in the language people use in that thread: Japanese when the last post a person wrote there has Japanese in it, English when it is in English. Short posts such as "ok" or an emoji do not change it, and code, links and mentions are not counted. A thread started by a request from another channel's Claude follows the language of the request. A thread with nothing to go by is read from Slack once; if it still says nothing, English is used. When people switch language, the next post follows; messages agentgw keeps updating in place switch at their next update. Notices outside a thread (machines going on and offline, updates) are in English. No setting is needed.

The CLI and the installer speak English. For Japanese there, add `AGENTGW_LANG=ja` to `~/.local/state/agentgw/.env`.

Times shown in Slack — `usage`, the usage-limit notices and the time the limit is expected to be reached — are in **the Owner's time zone, as set in their Slack profile**, and name it (`Resets Nov 29, 6:40pm (Asia/Tokyo)`). Each machine asks Slack when it starts and then every 10 minutes, so the times follow the Owner when they travel; it keeps the last answer in `~/.local/state/agentgw/owner-tz` for when Slack does not answer. To use another zone on a machine, add `TZ` with a zone name to its `.env`, for example `TZ=Europe/Paris`, and run `agentgw restart`: `TZ` always wins. Without either, the machine's own zone is used. Any zone name works on every machine. agentgw hands the zone to the Claude Code it starts, so Claude Code writes its own times in it too. On Windows, Claude Code ignores `TZ` and writes the machine's zone; agentgw converts those times before showing them. Agents already running keep the zone they started with until they are started again.

<details>
<summary><b>Files on disk</b></summary>

Every machine uses the same layout.

| Path | What |
|---|---|
| `~/.local/bin/agentgw` | The binary |
| `~/.local/state/agentgw/` | State — override with `AGENTGW_STATE_DIR` |
| ├ `.env` | Settings and tokens (mode 600) |
| ├ `access.json` | Owner, notice channel, routing, project directories, warm agents |
| ├ `threads.json` | Which Slack thread belongs to which session |
| ├ `plugin-debug.log` | Main log (rotated to `.1`) |
| ├ `logs/` | Per-thread and per-session logs, plus `service.out.log` / `service.err.log` |
| └ `inbox/` | Downloaded Slack attachments |
| `~/Library/LaunchAgents/com.agentgw.bridge.plist` | Service definition (macOS) |
| `~/.config/systemd/user/agentgw-bridge.service` | Service definition (Linux) |
| Scheduled task `com.agentgw.bridge` | Service definition (Windows) |
| `$TMPDIR/agentgw-agentgw/` | Hook and MCP config handed to agents (regenerated on start) |
| tmux session `agentgw-workers` | One window per agent |

On Windows, the binary is `%USERPROFILE%\.local\bin\agentgw.exe` and the state directory is `%LOCALAPPDATA%\agentgw\`, with the same layout plus `logs\supervise.log` and `logs\agentgw.out.log` (scheduled task output) and `shells.txt` (detected shells). Agents run in the psmux server `agentgw`.

</details>

## Security

- **Only the owner can start work or run commands** — the person who sent the gateway's setup code and then signed Claude Code in. Machines take the owner from the gateway. In a thread that's already running, other people's messages reach the agent as context only. agentgw is not a shared bot running on somebody else's account.
- **Agents run on your own credentials** — your Claude subscription, or an API key set up for Claude Code on that machine. agentgw never handles model credentials: signing in goes through Claude Code's own sign-in flow. Each machine keeps its own sign-in; if one lapses, send `login` in a channel that machine handles.
- **Agents run as the user that installed agentgw** and can do anything that user can. Install under a dedicated account (e.g. `agentgw add-machine agent@host`) rather than `root`.
- **Tokens stay local**, in `.env` with mode 600. Other machines never get the app token; they hold the bot token in memory only.
- **The link secret is a password.** Whoever has it can join as a machine and receive that machine's messages. `add-machine` sends it over ssh stdin, never on a command line.
- **Tool calls can ask first.** In `manual` mode each call waits for you in Slack; approve it once, for the rest of the thread, or for the channel, or deny it.
- **Machines open no ports.** The gateway listens on `127.0.0.1:8787` only; `add-machine` opens the one address a machine turns out to need (its LAN or tailnet address, never `0.0.0.0`). There is no TLS on those, so keep them behind your network, Tailscale, or an ssh tunnel.
- **macOS signing.** Run from a terminal, the installer creates a self-signed code-signing identity once, so macOS permission grants survive upgrades.

## Limitations

- **Slack and Claude Code only.** No other chat platforms or agent CLIs.
- **One owner per install.** It isn't a multi-user service: other people can follow a thread and add context, but can't start work or run commands.
- **Windows as a machine only.** The gateway requires macOS or Linux. The Windows x86_64 build has not yet been tested on hardware.
- **One process per Slack app.** Two agentgw gateways on the same app token split Slack's events between them — give each its own app.

## Troubleshooting

| Symptom | Where to look |
|---|---|
| Nothing happens in Slack | `agentgw status`, then `~/.local/state/agentgw/plugin-debug.log` |
| The service won't start or keeps restarting | `~/.local/state/agentgw/logs/service.err.log` |
| Allow / Deny buttons do nothing | Turn on **Interactivity** in the Slack app |
| You can't DM the bot | Turn on **App Home → Messages Tab** in the Slack app |
| Only some messages get answered | Another process is using the same app token |
| A machine shows as offline | `agentgw status` on the gateway; `service.err.log` on that machine |
| An agent can't use new tool options after an upgrade | Run `/mcp` in that agent — it keeps the tool list it started with |
| A Windows machine does not connect | `agentgw status` on that machine, then `%LOCALAPPDATA%\agentgw\logs\supervise.log` |
| "This shell can't reach your systemd user session" | Your Linux user has no running systemd instance to talk to: `loginctl enable-linger $USER`, then log in again |

## Development

```bash
cargo build && cargo test
AGENTGW_STATE_DIR=$HOME/.local/state/agentgw-dev ./target/debug/agentgw serve

cargo dist              # release binaries: macOS (arm64), Linux (x86_64, musl), Windows (arm64, x86_64)
./scripts/release.sh    # upload them as a GitHub release
```

`cargo dist` needs [`cargo-zigbuild`](https://github.com/rust-cross/cargo-zigbuild), zig, and `rustup target add` for each target. For a development instance next to a real one, use a separate `AGENTGW_STATE_DIR` **and a separate Slack app**.

### Release notes

Every GitHub release carries its notes from [CHANGELOG.md](CHANGELOG.md), and `scripts/release.sh` stops if the version has none. Before releasing:

1. Rename `## [Unreleased]` to `## [x.y.z] - YYYY-MM-DD` (the version in `Cargo.toml`) and start a new empty `## [Unreleased]` above it.
2. Group the changes under the [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) headings, in this order, leaving out the empty ones: `### Added`, `### Changed`, `### Deprecated`, `### Removed`, `### Fixed`, `### Security`.
3. Write one `- ` line per change a user can notice, in plain English, from the user's point of view: what they can now do, or what no longer goes wrong. Keep it short. Do not include issue or ticket numbers, internal jargon, internal function, tool or file names, machine names, or people's names — the notes are public. Internal refactoring and test-only changes are left out.
4. Work from `git log v<previous>..HEAD` — the commit subjects and bodies are the source.
5. Run `./scripts/release.sh --check` to see the notes as they will be published. Then `cargo dist`, `git push`, `./scripts/release.sh`.
6. After the release, delete the branches already merged into `main`, both locally and on GitHub: `git branch --merged main` and `git branch -r --merged origin/main` list them. A branch with a worktree that is still in use, or with changes not yet committed, stays until that work is done.

`scripts/release.sh` also stops when the release would take back a commit that is already on `main` or in the build running now (`agentgw --build`) — for example a fix deployed from another branch and not merged yet. Merge that commit and build again. When dropping it is intended, pass `--force`; the commits being dropped are still listed. `scripts/deploy.sh` runs the same checks (`scripts/preflight.sh`).

To fix the notes of a release that is already out, edit its section and run `gh release edit v<x.y.z> --notes-file <file>` — never move the tag.

Issues and pull requests are welcome — [open an issue](https://github.com/takashito/agentgw/issues) for bugs and questions.

## License

[MIT](LICENSE)
