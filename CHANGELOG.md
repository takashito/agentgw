# Changelog

Notable changes to agentgw, newest first. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/). `scripts/release.sh` publishes the section for the
version being released as the release notes, and refuses to release without one. The rules are
in [README.md](README.md#release-notes).

## [Unreleased]

## [0.89.1] - 2027-01-01

This version makes it easier to add a Windows PC to your agentgw setup, so that Claude can work there too: the installer now adds Claude Code for you.

### Changed
- **The Windows installer now installs Claude Code if the PC does not have it.** It does the same for psmux, the program that keeps Claude running in the background, and no longer needs winget, the Windows package manager, for that. The PC still needs a way to reach your gateway, the computer that connects agentgw to Slack: for example, Tailscale on both. At the end it shows how to sign in to Claude from Slack.

### Fixed
- **The installer no longer stops with "No mapping between account names and security IDs was done".** It now always uses the Windows account you run it from, even if the password prompt shows a different name.
- **The installer now finishes in PowerShell 7.** It used to stop when asking for the Windows password.
- **You can run the installer again at any time.** It used to stop if an earlier copy of agentgw was still in use.

## [0.89.0] - 2026-12-29

This version changes the **Home** tab of the agentgw app in Slack, the page that lists all your threads. The calendar is easier to use on a phone, and the tab can also show links to your own files.

### Added
- **Open your own files from the Home tab.** A new **Reports** button can list links to files you keep elsewhere, such as in a cloud folder, newest first. It appears once you give agentgw a small program that prints the list, in the setting `AGENTGW_HOME_FILES`. [How to set it up](https://github.com/takashito/agentgw#the-bots-home-every-thread-at-a-glance) (under **Details**)

### Changed
- **The calendar of finished threads now opens without its date buttons**, which filled several screens on a phone. This week's finished threads are listed right away. Press 📅 to show the dates, and again to hide them.

## [0.88.2] - 2026-12-29

This version fixes a security gap on Windows: Claude could open the files where agentgw keeps sign-ins and tokens without asking you. It also removes warnings from Claude Code's start screen.

### Security
- **On Windows, Claude now asks for your permission before it reads, edits or overwrites the sign-in and token files in agentgw's data folder** (`%LOCALAPPDATA%\agentgw`). Before this version, it could do so without asking.

### Fixed
- **Claude Code's start screen no longer shows five "Ask rule … never matches" warnings** when agentgw starts it.

## [0.88.1] - 2026-12-28

agentgw lets you work from Slack with Claude Code running on your own computers. You talk to Claude in Slack threads.

This version fixes `login` and `logout`, the Slack messages that sign Claude Code in and out.

**Already using agentgw?** Write `@agentgw update` in Slack. Nothing else is needed.

### Fixed
- **`login` works on a Windows PC where Claude Code is not on the PATH.** It used to stop without showing the sign-in link. `logout` works there too: it used to say you were signed out when you were not.
- **When `login` cannot show the sign-in link, the reply gives a command to copy and run on the computer where Claude Code runs**, for the account you were signing in to.
- **A `login` you leave unfinished no longer blocks the channel.** Messages you sent after it used to be taken for the sign-in code and got no answer. Claude now answers them as usual, even if the sign-in failed.
- **You can sign in from two channels at the same time.** An unfinished `login` in one channel used to block `login` in all other channels until agentgw restarted. A new `login` in the same channel still replaces the unfinished one, and the old thread now tells you so.
- **If `logout` fails, it now tells you**, and your conversations keep running.
- **You are told only once, not after every restart, that the account chosen for a channel is not signed in on a computer.** The message also says how to keep using the account Claude is using now.

## [0.88.0] - 2026-12-28

agentgw lets you work from Slack with Claude Code running on your own computers. You talk to Claude in Slack threads.

New in this version: when a service Claude uses, such as Gmail, asks for your permission, you can answer in the Slack thread. Adding a Windows PC also works in more cases.

**Already using agentgw?** Write `@agentgw update` in Slack. Nothing else is needed. Permission buttons work right away; to fill in a form with several fields, start a new thread.

### Added
- **Answer what a connected service asks, from Slack.** A service connected to Claude Code (an MCP server, such as Gmail) can ask for your permission, or for details, before it goes on. A permission now shows every choice as a button in the thread, for example to allow it once or always. A form with several fields can be filled in there too. You can also refuse or cancel. Only the owner of agentgw can answer.

### Fixed
- **Adding a Windows PC no longer stops while installing psmux**, a program agentgw needs on Windows to run Claude. Recent versions of winget, the Windows package installer, refused to install it from an administrator window. If it still cannot be installed, the installer now shows the reason and what to do next.
- **You can leave the Windows password empty when installing.** The installer used to stop with an error.
- **On Windows 10, Claude now starts in your home folder.** It used to stop at Claude Code's question about whether to trust the folder.
- **The first message of a thread reaches Claude whole on a PC with only Windows PowerShell 5.1**, the version that comes with Windows. Part of the message could be lost.

## [0.87.0] - 2026-12-26

agentgw lets you work from Slack with Claude Code running on your own computers. You talk to Claude in Slack threads, and the **Home** tab of the agentgw app in Slack lists all of them: where Claude is working, where it is waiting for you, and what is done.

New in this version: the Home tab updates by itself, shows the threads with the latest messages first, and can find a thread by its name.

**Already using agentgw?** Write `@agentgw update` in Slack. If the app has no Home tab yet, open your Slack app's settings at [api.slack.com/apps](https://api.slack.com/apps), go to **App Home**, and turn on **Home Tab**.

### Added
- **Find a thread by its name.** On the Home tab, press **Filter**, type part of the name and press Enter. It works in the list of threads and in the calendar, which shows the finished threads by day. [More](https://github.com/takashito/agentgw#the-bots-home-every-thread-at-a-glance)

### Changed
- **On the Home tab, a thread is under Working for as long as Claude works in it**, even if you have not answered a question there yet. It moves to **Waiting for you** when the work is over.
- **The Home tab updates by itself while it is open.** For example, when you write `done` in a thread to finish it, the thread moves to the done list within a few seconds. The 🔄 button that refreshed the page is gone.
- **The threads with the latest messages come first**, whatever their channel. The new button above the list says the order, **⇅ Newest**; press it to group the threads by channel, as before.
- **Writing in a finished thread removes its ✅.** agentgw puts a ✅ on the first message of a thread when you finish it. The ✅ now goes away when you, or Claude in another channel, write in the thread again, and comes back when you finish it again.

## [0.86.0] - 2026-12-26

agentgw lets you work from Slack with Claude Code running on your own computers. One computer, the gateway, connects to Slack; you can add more, and use them all from the same Slack app.

New in this version: a page in Slack that shows all your threads, scheduled tasks that start Claude only when there is something new, and installing with one line.

**Already using agentgw?** Write `@agentgw update` in Slack. Two of the new features then need a step from you, if you want them:

1. **The page with all your threads:** in a browser, open your Slack app's settings at [api.slack.com/apps](https://api.slack.com/apps), go to **App Home**, and turn on **Home Tab**.
2. **Requests from Claude in your Slack To-do list:** run `agentgw todos` in a terminal on the gateway, and follow the steps it shows. If you set this up in an earlier version, it keeps working as it is.

### Added
- **All your threads on one page.** In Slack, open the agentgw app and select the **Home** tab. It shows where Claude is working, where it is waiting for you, and what is done, for all channels and computers. [More](https://github.com/takashito/agentgw#the-bots-home-every-thread-at-a-glance)
- **Scheduled tasks that start Claude only when there is something new.** For example, ask Claude in Slack to look for new meeting recordings every 10 minutes and summarize them. Claude writes a small program that does the looking. While it finds nothing, Claude does not start and uses no tokens. [More](https://github.com/takashito/agentgw#check-first-start-claude-only-when-there-is-something-new)

### Changed
- **Installing takes one line** on macOS, Linux and Windows. The installer then guides you through creating the Slack app, and checks each token as you paste it. The gateway must be a Mac or a Linux computer; a Windows PC can be added to it. [Quick start](https://github.com/takashito/agentgw#quick-start)
- **More of what Claude needs from you goes into your Slack To-do list.** When Claude asks you a question, needs a decision, or has finished work for you to look at, that message is now added too. This is optional, and one command now sets it up. [More](https://github.com/takashito/agentgw#what-needs-you-in-your-slack-to-do-list)

### Fixed
- On Linux, a new installation now keeps running after you log out of the computer.
- Adding a second computer right after a new installation no longer fails.

## [0.85.0] - 2026-12-21

### Added
- When Claude waits for you to sign in to a connector (for example, Plaud), the thread now shows the sign-in link with buttons to answer it, in the thread's language. Messages you send meanwhile wait and are passed on after you sign in.
- When Claude in a thread you asked has waited for a person for an hour, the thread that asked is told.
- In a thread you started, you are told once when Claude has been stopped for an hour in the middle of its work or waiting for you. The message says what it is in the middle of.

### Changed
- The `channel` list now groups channels by account under each machine, indented.

### Fixed
- When a message did not reach Claude, the thread now says why, based on what Claude's screen shows, and what to do.
- `stop` now clears a message left unsent in Claude's input box, and closes a screen that covers it.

## [0.84.0] - 2026-12-20

### Added
- You can set one output style for Claude Code on every machine. Put a file named `output-style.md` in the same folder as the gateway's system prompt file. New sessions use it at once. A running session restarts with it after it has been idle for 5 minutes.
- When you type `done` in a thread whose title starts with a Linear issue ID, agentgw checks the issue first. If the issue is still open, Claude tells you what is left instead of closing the thread. To turn this on, set `AGENTGW_LINEAR_KEY_FILE` on the gateway.
- When Claude Code asks you to pick from a list (for example, which account to use), Slack now shows each choice as a button. Before, it showed only Allow and Deny.

### Fixed
- When Claude closes a thread by itself, its closing message is now in the thread's language.
- When Claude reports progress to another thread, its task list now shows only the tasks for the current request. Before, it also showed finished tasks from earlier requests.
- That task list is no longer lost when agentgw restarts.
- agentgw now tells you about a usage limit only when the limit stops a channel, and names that channel.
- agentgw now checks usage limits 1 minute after it starts. Before, it waited 1 hour.
- When Claude is stopped, its permission messages in Slack are now closed. Before, their buttons stayed and did nothing.

## [0.83.1] - 2026-12-11

### Changed
- `login` and `logout` without an account name now act on the account the channel uses, instead of always on the default account. In a direct message, and in channels that use the default account, they still act on the default account.

### Fixed
- On every OS, not only on a Mac, `account` now shows the default account as signed in, with its email and usage, when Claude Code was signed in without agentgw's `login`.
- `login` no longer starts a new sign-in for a default account that is already signed in that way; it says the account is already signed in.
- `account` no longer shows another account as signed in, with the default account's email, after its own sign-in is gone.
- An account signed in without agentgw's `login` is now shown as signed in and can be used, instead of being treated as signed out.
- `logout default` now signs out the sign-in the default account actually uses, instead of reporting success while that sign-in stays active.
- agentgw no longer reports that Claude Code is signed out on a machine whose default account has its own working sign-in.

## [0.83.0] - 2026-12-11

### Added
- On a Mac, `login <name>` can now sign in more Claude accounts besides the default one, so each channel can use its own account, as on Linux and Windows. agentgw first checks that the Mac keeps each account's sign-in apart.

### Changed
- Claude no longer writes tables in Slack replies unless asked; it compares things with headings and bullet lists instead.
- When Claude tells you about a message that could not be delivered, or when a scheduled task will run, it gives the time in your time zone instead of UTC.
- Some Japanese messages are reworded to read more naturally.

### Fixed
- On a Mac, `account` no longer shows the default account as not signed in when Claude Code was signed in without agentgw's `login`.
- When Claude asks another channel for work and that channel's machine goes offline, Claude is now told when the machine is back, even if the answer had already arrived.

## [0.82.0] - 2026-12-09

### Added
- Each channel can use its own Claude account (`login <name>`, `logout <name>`, `account`).
- `channel` lists the channels with their machine, folder, account and running conversations.
- `route` can give a direct message conversation its own folder.
- `account-change` sets whether you are asked before a conversation moves to another Claude account.

### Changed
- Permission prompts go to the Claude that made the request first; you are asked only for risky commands.
- Prompts and on-screen confirmations are described in plain words, in the thread's language.
- Posts sent during a restart or an update are no longer lost.

### Fixed
- Conversations no longer stop silently when Claude Code asks about another account.
- A machine whose agentgw stops responding is restarted automatically.
- Many smaller fixes to reading Slack posts and keeping agentgw responsive.

## [0.81.0] - 2026-12-05

### Added
- Scheduled tasks: Claude can register an instruction to run at set times ("every day at 09:00", "every Monday", "every 30 minutes", or once at a given time), in any time zone (Japan time when none is given). Each task runs in a new thread, carries on in an existing thread, posts only its result, or stays out of Slack altogether. Claude adds, changes, pauses, removes and lists tasks with new tools and can read back what recent runs did; people can list them with the `schedules` command. A run for a machine that is offline waits until the task's next run; if the machine is still offline then, the run is skipped and this is said. Runs that would start more than `AGENTGW_SCHEDULE_MAX` agents at once on one machine (3 by default) wait for a free slot.
- `AGENTGW_OWNER_TODOS` (in the gateway's `.env`, a list of channel IDs; off by default): in those channels, a post in which Claude asks the Owner (the Slack user agentgw works for) to do or decide something is added to the Owner's Slack To-do list. It is checked off when the Owner writes in that thread afterwards or the thread ends, and a thread keeps only its newest one. This uses the Owner's own Slack sign-in in a browser, not the bot token; if that sign-in expires, the channel is told once.
- A request for a machine that is offline is now kept and handed over when the machine is back, instead of being refused. It is kept for up to 24 hours (`AGENTGW_HOLD_HOURS` in the gateway's `.env`), also across restarts, and the Claude that made it is told when it is handed over or given up.
- A machine that was offline during an update is brought up to the gateway's build when it connects again. A machine never moves to an older version, and a new build that fails to start three times in a row is replaced by the previous one.
- The warning before a usage limit now covers the weekly limits as well as the session limit.

### Changed
- When a machine goes offline in the middle of a request, the Claude that made the request is told, and told again when the machine is back, instead of a notice being posted in the thread. A thread a person started still gets a short notice, which now says the machine went offline.
- When a machine went to sleep in the middle of a reply, its Claude is asked to carry on once the machine is back.
- The reminder to post where the work stands now asks for the work that is left even when nothing changed since the last list.
- When the Claude doing a request is stopped by a permission prompt for a command agentgw cannot read through, or by a confirmation on its screen that agentgw does not know, the question now goes to the Claude that made the request. The Owner's permission notice says what the command is for and what runs if allowed, in the thread's language.

### Fixed
- After signing in to Claude Code again, new agents no longer stop at Claude Code's first-run screens.
- When a person's post could not be read (Slack sent it with a part agentgw did not understand), agentgw now reads it again in another way, and if it still cannot, tells the thread instead of skipping the post silently.
- A command copied into Slack as code (inside backticks) is now understood as the command.
- A machine that went to sleep is now seen as offline about a minute after it stopped answering, instead of about 15 minutes.
- A short run of letters and digits (an ID, a version) no longer makes a thread count as written in English.

## [0.80.0] - 2026-12-03

### Added
- `AGENTGW_PLAN_REPORTS` (in the gateway's `.env`; `off` by default, `observe` or `on`): when the Claude doing a request keeps a task list, the thread that made the request is told each time an item is finished or the list changes, with the whole list and what is done. Unlike a progress report, this makes the Claude in that thread respond, so it can check the work step by step. The same list also shows in the progress copy in that thread. Only channels whose topic includes `role=repo` send these. Agents started by agentgw now have Claude Code's task-list tools, which current models do not get by default.
- `AGENTGW_LIST_NUDGES` (in the gateway's `.env`; `off` by default, `observe` or `on`): when the Owner has posted in a thread within the last 30 minutes and that thread has requests still open, the Claude in it is reminded to post where the work stands if nothing new has shown in the thread for 10 minutes. Both times can be changed.
- `AGENTGW_SYSTEM_PROMPT_FILE` (in the gateway's `.env`): a file whose text every Claude that agentgw starts gets at the end of its system prompt, on the gateway and on every machine. The gateway hands the text to each machine whenever it connects, so all of them use the same words. If there is no such file, agents start without it and the log says so.

### Changed
- The list of threads working for a request (`AGENTGW_ASK_BOARD`) no longer sinks out of sight: when what it says changes and the conversation has moved on, it is posted again at the bottom of the thread and the old copy removed (at most every five minutes). It no longer shows the command each thread is running, and its wording says plainly which requests are working, waiting on requests of their own that are still moving, stopped without answering, finished and waiting to be closed, or closed.
- What agentgw posts in a Slack thread (progress, the "working" status, reminders, stall notices, request lines, the list of requests, closing lines) is now written in the language people use in that thread, Japanese or English, and follows when they switch. Notices outside a thread stay in English. No setting is needed.
- Notices meant only for the Claude in a thread are no longer posted there for people to read past: the reminder to post progress, the first notice that a requested task has stopped, permission prompts that Claude decides, step-by-step progress reports, and the note that replies arrived while its machine was away now reach that Claude directly. A stopped task that nobody acts on is still posted, for a person to look at.
- When a person stops a Claude in the middle of its work, the progress message now says that a person stopped it, in the thread's language.
- Closing lines and stall notices that people see now say plainly what happened and who was told.
- The copy of a request's progress shown in the thread that made the request is now wholly in that thread's language. Text the Claude doing the work wrote in another language is left out of the copy, with a link to where it can be read, and that Claude is told which language each thread uses so it writes in it.
- When a request is answered, the copy of its progress in the thread that made the request is now removed instead of being kept above the answer marked as done. A copy for a request that is closed without an answer stays, marked as closed.
- The copy of a request's progress moves to the bottom of the thread only when there is a new progress report or the task list changes. Changes in the commands it shows are now updated in place, so people following the thread are not notified for each one.
- A request a thread makes into its own channel now starts an independent task instead of a linked request. Its replies stay in its own thread, and closing either thread no longer stops the other. Links of this kind made by earlier versions are removed on restart.

### Fixed
- Tokens, passwords and API keys are now masked as `***` in the progress message each thread shows while its agent works: in the command that is running, in the list of finished commands, and in the changes shown for an edited file. Before, they were shown as typed.
- After agentgw restarts (for example on an update), a request's thread no longer reads as "no activity" or as just received when its Claude had already stopped or finished, and a task list whose last item is finished right after the restart is no longer shown as that one item. What each thread was doing and its task list are now kept across restarts.
- When the Claude doing a request posts a progress update ("building now") and then stops without having started anything that is still running, it is now told right away to carry on, or to reply with the result or a question. Before, the requester waited on work nobody was doing until the stall notice minutes later. A Claude waiting on a background task or on another channel's answer can still stop.
- When the Claude doing a request gets back the answer to a request of its own and chooses not to reply to it, the thread that asked it is no longer told that it chose not to reply. The request stays open until the real answer comes.
- A request no longer carries the Owner's earlier posts from the thread it was made in when it is about other work than those posts.
- On Windows, messages are now pasted into the agent's input box in one piece, as on macOS and Linux, instead of being typed one key at a time. Typing was slow enough that a message could stay in the input box unsent.
- A message that stays in the agent's input box after it was typed in is now submitted again (Enter is pressed up to three times, 20 seconds apart), instead of sitting there until the notice that it never arrived. Nothing is typed twice. The log now records what the agent's screen showed when this happens.

### Security
- The file in which agentgw records what each thread's agent is running is now readable only by the user agentgw runs as. It holds the agents' command lines.

## [0.79.0] - 2026-11-30

Most of this release improves requests: the Claude in one Slack channel can hand a piece of work to the Claude in another channel with `ask_channel`. The work runs in a new thread in that channel, and its reply comes back to the thread that made the request. A thread doing a request can make requests of its own, so one piece of work can pass through several threads.

### Added
- New settings for requests, in the `.env` file of the gateway (the machine that holds the Slack connection). Each one is `off` (the default), `observe` (only writes to the log what it would do) or `on`, and a change takes effect without a restart:
  - `AGENTGW_STALL_NOTICES`: when work on a request stops (a turn ends without a reply, or nothing happens for `AGENTGW_STALL_NOTICE_MINUTES` minutes, 15 by default), the thread that made the request is told. If nothing happens there either, the notice is passed on to the thread that made that thread's request, and so on. When it reaches the first thread, the Owner (the Slack user agentgw works for) is mentioned there.
  - `AGENTGW_REPLY_KINDS`: a reply can be marked as a progress report. It shows in the thread that made the request without making that thread's Claude respond. Questions and final answers make it respond as before.
  - `AGENTGW_ASK_BOARD`: the thread that made requests keeps one message listing every thread working for it and what each is doing, edited in place.
  - `AGENTGW_AUTO_TITLES`: both threads of a new request are named after the request.
  - `AGENTGW_OWNER_QUOTES`: the Owner's messages in the thread that made a request are attached to the request word for word.
  - `AGENTGW_DIRECT_ASKS`: a follow-up can go straight to the thread that actually does the work, several requests down, without passing through the threads in between.
  - `AGENTGW_AUTO_CLOSE_ASKS`: requests that nobody closed are closed after `AGENTGW_AUTO_CLOSE_ASK_DAYS` days without activity (3 by default).
  - `AGENTGW_REOPEN_ASKS`: a follow-up to a closed request opens it again in the same thread, and its Claude continues the same conversation.
  - `AGENTGW_RESUME_AFTER_EXIT`: when you write again in a thread that was ended with `exit`, the requests that `exit` closed are opened again, and the thread lists them once.
  - `AGENTGW_SAME_ISSUE_ASKS`: a new request for an issue that already has an open thread in the same channel is pointed at that thread instead, unless a new thread is asked for on purpose.
  - `AGENTGW_DIRECT_NOTIFY`: the new `agentgw notify` command lets a script on the gateway post one line to the first thread of a request, without starting any Claude on the way.
- The latest progress report of a request is shown in the thread that made it, as one message edited in place.
- Any thread of the channel that made a request can close it with `end_ask`. `end_ask` with `idle_days` closes all requests that have been quiet for that many days.
- Times passed to Claude are in the Owner's time zone.

### Changed
- When a thread is ended with `done` or `exit`, it gets one short message: whether the thread was marked done or only its session ended, then the requests closed with it and whether each one had answered. After `exit`, it also says how to continue.
- A reply from another channel names the request it answers.

### Fixed
- `ask_channel`, `end_ask` and `thread_activity` now accept a thread given as the number in its Slack link, instead of refusing it.
- The same conversation no longer runs twice at the same time. When that happened, every new message to it failed and was retried every 30 seconds without end; now the conversation is started again and the message is delivered, or the thread is told that it could not be delivered.
- After you sign in with another Claude account, messages no longer get the usage-limit notice until the old account's limit resets.
- The list of threads working for a request (`AGENTGW_ASK_BOARD`) no longer grows past Slack's message size limit.

## [0.78.1] - 2026-11-29

### Fixed
- When a request hits the usage limit, its thread gets the notice once, instead of once a minute until the limit resets.

## [0.78.0] - 2026-11-29

### Added
- Times shown in Slack follow the Owner's time zone from their Slack profile, and follow it when they travel. Setting `TZ` in a machine's `.env` (for example `TZ=Europe/Paris`) overrides it.

### Fixed
- `usage`, the usage-limit notices and the time the limit is expected to be reached are no longer shown in UTC on machines whose clock is on UTC, and every time names its time zone.

### Removed
- The old `AGENTGW_TUNNELS` and `AGENTGW_ROUTES` settings in `.env` are no longer read. The way to each machine is kept by `add-machine`.

## [0.77.1] - 2026-11-28

### Fixed
- On machines whose clock is not on Tokyo time, new requests are no longer refused after the usage limit has reset, and the "paused until" notice shows the right time.
- When a request hits the usage limit, the thread now gets the usage-limit notice with the reset time, instead of "No reply was written" or "Claude is busy right now".

## [0.77.0] - 2026-11-28

### Added
- The owner is now set with a setup code: the gateway's installer shows it, the bot asks for it when it is invited to a channel or sent a direct message, and whoever sends it signs Claude Code in and becomes the owner once the sign-in succeeds. `agentgw status` shows the code until then.

### Changed
- A machine's connection string pasted in a direct message no longer makes anyone the owner, and is not passed on.
- An update now keeps its progress in one edited message: the machines it restarts no longer post when they go offline, lose the connection and come back. A machine that fails to update, or does not come back in time, still gets its own post. Set `AGENTGW_UPDATE_NOTICES=verbose` on the gateway for the previous behavior.
- Messages agentgw posts in Slack are now always in English. `AGENTGW_LANG=ja` applies to the command line and the installer only.
- Machines no longer post "online" when they only reconnect because the gateway restarted. A machine reported as lost gets one line when it is connected again.

### Fixed
- Machines added with `add-machine` and given channels from the gateway's terminal now get the owner from the gateway, instead of ignoring every message.
- The "going offline" notice names the machine as every other notice does, instead of the computer's host name.
- Sending `login` in Slack works again with recent Claude Code versions; it had stopped with "Couldn't start the sign-in".
- `logout` now only signs the machine's Claude Code out; it no longer removes the owner, which left agentgw ignoring every message.
- When `login` cannot start a sign-in, the reply says why, shows what the sign-in screen said, and how to sign in on the machine instead.

## [0.76.0] - 2026-11-26

### Added
- When an agent working on another channel's request stops at a permission prompt, the agent that asked can allow safe actions or deny any; everything else goes straight to the Owner with Allow and Deny buttons. The answer shows as `allowed by #channel` or `denied by #channel`. Off by default (`AGENTGW_ASKER_PERMISSIONS`).
- An agent checking on a request it sent can see when that request is waiting at a permission prompt, what it wants to run, and who can decide.

### Changed
- Closing a request, or ending a thread (with `exit` or `done`, or when its agent ends its own session), now also closes every request that thread sent to other channels, all the way down the chain. A thread ended this way lists the requests it closed.
- A closed request's agent is stopped at once, even in the middle of its work. If its machine is offline, it is stopped as soon as the machine reconnects.

### Fixed
- A thread closed while its own request to another channel was still open no longer wakes up again when that request is answered.
- An agent that was closed in the middle of its work is no longer reported as having stopped unexpectedly.
- A Slack message link given where a thread or message is expected is understood, and a malformed one is reported as such instead of as a deleted thread.
- `--help` (or `-h`) after a command now shows that command's usage instead of running it, and an option a command does not take stops it before it does anything.

### Security
- Permission buttons in Slack only take the Owner's presses.

## [0.75.0] - 2026-11-23

### Added
- New gateway commands `route`, `unroute` and `remove-machine` reassign a channel, take its assignment away, or forget a machine that is gone, from the terminal. Each shows what would change first and applies only with `--yes`.

## [0.74.1] - 2026-11-22

### Fixed
- An agent waiting for the answer to a request it sent to another channel is no longer stopped to free a seat. Agents with a request still open are stopped only after every other idle agent.
- Checking on a thread whose agent was stopped to free a seat now says it is resting and wakes up when a message arrives, instead of saying it has ended.

## [0.74.0] - 2026-11-22

### Added
- A machine that was offline during an update is brought up to the gateway's version as soon as it connects again, without restarting the others. The notice channel shows it.

## [0.73.2] - 2026-11-22

### Changed
- When an agent in another channel needs a person, the notice now says what it is stopped at and what to do to let it go on, with secrets hidden. It is sent once per stop instead of again when a permission prompt expires.

### Fixed
- Messages sent to an agent that was waiting out a usage limit are now delivered once the limit lifts, instead of waiting silently until the stated reset time. If the limit still holds, the thread is told.
- A thread no longer keeps showing as waiting for a person after the prompt has been answered, has expired, or the agent has moved on.
- A message quoting an agent's "waiting on a dialog" notice is no longer mistaken for a dialog, so it is delivered instead of being posted to Slack as buttons.

## [0.73.1] - 2026-11-22

### Fixed
- When Claude renames a thread without saying which channel it is in, the thread is now renamed instead of the request failing. Claude is also told whether the new name took, so a failed rename no longer looks like a success.
- Reading a thread or channel no longer fails when one of its messages contains a heading or another newer kind of formatting. Such threads can be read again, and the Owner's posts linked from them are recognized again.

## [0.73.0] - 2026-11-19

### Added
- Any thread of a channel can check on, and follow up, a request that channel sent to another channel, not only the thread that sent it. The thread that follows up takes the request over and gets its replies.

### Changed
- Agents started by agentgw no longer show the grey prompt suggestion in their input box.
- When a request from Claude in another channel never reaches the agent there, the asking Claude is now told it was not delivered, when, and why, instead of being told the other agent failed.

### Fixed
- When a request from Claude in another channel cannot be handed to the agent there for a couple of minutes, the asking Claude is now told it has not arrived yet, instead of waiting without a word.
- On Windows, agents are no longer stopped while they run a command.
- If an agent stops in the middle of its work, the thread and any Claude waiting on it are now told, instead of it showing as still working.

## [0.72.0] - 2026-11-18

### Added
- Claude can now end its own session when you tell it the work is finished, with or without marking the thread done.
- When Claude asks Claude in another channel for help, it can close that request as done or as canceled.
- Requests still waiting for an answer when a machine restarts are picked up again automatically. If that is not possible, you are told to send the request again.
- If an agent is stuck on a prompt that nobody answers, it is closed after 30 minutes and you are told. You can continue the thread later.

### Changed
- Only `done` marks a thread as finished with ✅. `exit` and `bye` just stop the agent.
- Typing `done` while Claude is working tells Claude you finished what it asked you to do. If it was not waiting on you, the thread is marked finished.
- The message posted when a thread ends now says what happened, instead of a generic farewell.
- A finished thread shows as closed in Slack, and opens again when you write in it.
- Signing in from Slack waits longer for the code to be accepted, and tells you clearly when it timed out.

### Fixed
- Agents that are still working are no longer shut down to make room for new ones.
- Folders you have already approved are no longer asked about again when opened through a linked path.
- Some permission prompts were not recognized and got no buttons in Slack. They now do.
- When an agent is stuck waiting for a person, the channel that asked it for help is now always told.
- After a restart, requests that were already answered are no longer woken up again.
- Empty progress messages no longer stay in the thread after Claude finishes.

## [0.71.1] - 2026-11-18

### Security
- Passwords typed directly after `-p` (for example `mysql -pSECRET`) are now hidden when one Claude checks on another's progress.
- Login tokens (JWTs) are now hidden in full in the same view, not only in part.

## [0.71.0] - 2026-11-18

### Added
- Claude can check how a request it sent to another channel is going, without interrupting it. Passwords and keys are hidden.
- Ending a session marks the thread's first message with ✅.
- When the bot is added to a channel that no machine handles yet, it asks you which machine should take it.

### Changed
- Requests from another channel show a shorter heading.

### Fixed
- Some messages went unanswered because a program started by an agent could connect to Slack as the bot. Agents can no longer see the bot's credentials.
- A reply's summary and timer settings no longer appear again below the answer.

[Unreleased]: https://github.com/takashito/agentgw/compare/v0.72.0...HEAD
[0.72.0]: https://github.com/takashito/agentgw/compare/v0.71.1...v0.72.0
[0.71.1]: https://github.com/takashito/agentgw/compare/v0.71.0...v0.71.1
[0.71.0]: https://github.com/takashito/agentgw/compare/v0.70.0...v0.71.0
