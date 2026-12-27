//! Reading Claude Code's terminal screen: the prompts shown while it starts, the status
//! lines, `/model`, `/context` and `/usage` output. Pure text in, facts out — no tmux here.

use super::{CompactProgress, ContextReport, LoginOutcome, UsageRow};

/// Model names in the form `/model` takes as is. This is **claude's vocabulary**, so this table
/// is the source of truth; `Claude::models` returns it too.
pub const MODEL_NAMES: [&str; 4] = ["fable", "opus", "sonnet", "haiku"];

/// Levels shown on the slider's status line. `auto` is **not** among them: under auto the line
/// names the level it resolved to.
const STATUS_LEVELS: [&str; 6] = ["low", "medium", "high", "xhigh", "max", "ultracode"];

/// Permission-mode footer line → our name for it. Below the input box the TUI states the
/// current mode as `⏵⏵ auto mode on (shift+tab to cycle)`
/// (table in cli 2.1.220: default→`manual mode` / plan→`plan mode` / acceptEdits→`accept edits` /
/// auto→`auto mode` / bypassPermissions→`bypass permissions` / dontAsk→`don't ask`).
///
/// **Checked on a real agent 2026-07-31** (`send-keys BTab` four times on a dev agent): the cycle
/// goes `auto → manual → accept edits → plan → auto`, and manual also shows a
/// `⏸ manual mode on` line. The `(shift+tab to cycle)` note comes and goes, so it is not used
/// as a marker.
/// bypass / dontask are not arguments of the `mode` command, but reading their lines keeps
/// them from being mistaken for manual, so they are in the table.
const MODE_LABELS: [(&str, &str); 6] = [
    ("plan mode on", "plan"),
    ("accept edits on", "edit"),
    ("auto mode on", "auto"),
    ("bypass permissions on", "bypass"),
    ("don't ask on", "dontask"),
    ("manual mode on", "manual"),
];

/// Markers of a failed sign-in.
const LOGIN_ERROR_MARKERS: [&str; 9] = [
    "invalid code",
    "please make sure the full code",
    "invalid",
    "expired",
    "failed",
    "incorrect",
    "denied",
    "not valid",
    "try again",
];

/// Decoration that can lead a line **the screen printed itself** (frame, selector, option number).
const MODAL_DECORATION: &[char] = &[
    ' ', '\t', '│', '┃', '|', '┆', '╎', '▏', '▕', '>', '❯', '➤', '·', '•', '-', '–', '—',
    // The "more above / more below" arrows a long list wears on its first and last visible row.
    // Without these the row keeps its arrow, loses its number, and is read as the description of
    // the row above it -- the model list came through with nine rows instead of ten
    '\u{2193}', '\u{2191}',
];

/// Characters a modal draws its frame and rules with. A line of nothing else is a separator,
/// not something to read out in the thread.
const MODAL_RULE: &[char] = &[
    '\u{2594}', '\u{2581}', '\u{2500}', '\u{2501}', '\u{2550}', '\u{2504}', '\u{2508}', '\u{254c}',
    '\u{2014}', '\u{2013}', '-', '_', '=',
];

/// True for a line that is only a rule. The model screen draws one above its title, and joining
/// it in put a row of box-drawing characters in the thread where the question should be.
fn is_rule(line: &str) -> bool {
    let t = line.trim();
    !t.is_empty() && t.chars().all(|c| MODAL_RULE.contains(&c))
}

/// Usage-limit modal prompts.
const LIMIT_PROMPTS: Prompts = &[
    (
        &["", "you've ", "you have "],
        &[
            "hit your session limit",
            "hit your usage limit",
            "hit your weekly limit",
            "hit your 5-hour limit",
        ],
    ),
    (
        &["", "claude ", "claude code "],
        &[
            "session limit reached",
            "weekly limit reached",
            "usage limit reached",
        ],
    ),
    (
        &["you've ", "youve "],
        &[
            "reached your session limit",
            "reached your usage limit",
            "reached your weekly limit",
        ],
    ),
    (
        &["", "stop and "],
        &["wait for limit to reset", "wait for the limit to reset"],
    ),
];

/// Sign-in screen prompts.
const LOGIN_PROMPTS: Prompts = &[(&[""], &["select login method:"])];

/// workspace-trust. **Anchored at line start** (not a plain substring match). The wording was
/// captured from a real screen on 2026-08-02: ` ❯ 1. Yes, I trust this folder` → decoration
/// stripped to `yes, i trust…`.
const TRUST_PROMPTS: Prompts = &[(&[""], &["yes, i trust this folder"])];

/// "Claude in Chrome extension detected" — shown at startup when the Chrome extension is installed
/// (seen on a Windows machine 2026-11-14, Claude Code 2.1.325). Its default is "No, keep browser
/// tools off" and Esc means the same, so it is answered with Esc.
const BROWSER_TOOLS_PROMPTS: Prompts = &[(&[""], &["claude in chrome extension detected"])];

/// The first-run screens, shown when `~/.claude.json` says onboarding is not done (it is set back by
/// signing out). Captured on 2.1.336 on 2026-12-04: the text style (` To change this later, run /theme`,
/// with the default selected) and then ` Security notes:` (`Press Enter to continue`). Enter goes on
/// from both, keeping the default.
const ONBOARDING_PROMPTS: Prompts = &[(&[""], &["to change this later, run /theme", "security notes:"])];

/// Screens that can appear in a freshly started window. **Until someone answers, claude reads
/// not a single character of the prompt.**
///
/// Of the four, the first two can be answered with Enter and the last two **cannot** (they are
/// about the account, so restarting hits the same wall every time).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnScreen {
    /// claude's own workspace-trust. Shown when the cwd is not in `~/.claude.json`'s
    /// `projects[cwd].hasTrustDialogAccepted` (2026-08-02, real machine)
    Trust,
    /// dev channels confirmation. The default option is Yes, so Enter gets through
    Confirm,
    /// Sign-in screen. Enter does not dismiss it
    LoginRequired,
    /// Usage-limit modal. Enter does not dismiss it
    UsageLimited,
    /// "Use my browser?" for the Chrome extension. Esc keeps browser tools off
    BrowserTools,
    /// Claude Code's first-run screens (text style, security notes). Enter keeps the default
    Onboarding,
    None_,
}


/// "Optional prefix" × "stem": a way to express the patterns without `regex`
/// (`(?:…)?` also allows empty, hence the `""` prefix).
type Prompts = &'static [(&'static [&'static str], &'static [&'static str])];

/// claude's screen (`capture-pane` output) and headless run output. Read only.
///
/// The TUI can drift from one day to the next (two cases confirmed on real machines).
/// **These methods are the only place that absorbs that drift**; the `mod tests` below guards it.
pub struct Pane<'a>(&'a str);

/// An MCP server's form as Claude Code's screen shows it ([`Pane::form_screen`]).
#[derive(Debug, Default, PartialEq)]
pub struct FormScreen {
    pub title: String,
    pub message: String,
    footer: String,
    /// Each field's label and what it shows as its value.
    pub fields: Vec<(String, String)>,
    /// The choices of the field that is opened.
    pub choices: Vec<String>,
    /// The choice the cursor is on.
    pub at: Option<usize>,
    /// The cursor is on Accept.
    pub on_accept: bool,
}

impl FormScreen {
    /// One field, and it is a list still closed (`▸`): → opens it and shows what there is to pick.
    pub fn opens(&self) -> bool {
        matches!(self.fields.as_slice(), [(_, v)] if v.starts_with('\u{25b8}')) && !self.on_accept
    }

    /// A list is open (`▾`): Esc closes it, and the form stays.
    pub fn list_open(&self) -> bool {
        self.fields.iter().any(|(_, v)| v.starts_with('\u{25be}'))
    }

    /// The form as a dialog: its rows are the choices of its one list, once that is opened. No rows
    /// = it cannot be answered by picking one.
    fn as_dialog(&self) -> crate::agent::Dialog {
        let options = if self.fields.len() == 1 { self.choices.clone() } else { Vec::new() };
        crate::agent::Dialog {
            title: self.title.clone(),
            footer: self.footer.clone(),
            details: vec![String::new(); options.len()],
            options,
            selected: self.at.unwrap_or(0),
            asked: false,
            context: std::iter::once(self.message.clone()).chain(self.fields.iter().map(|(l, _)| l.clone())).collect(),
        }
    }
}

impl<'a> Pane<'a> {
    pub fn new(text: &'a str) -> Self {
        Pane(text)
    }

    /// What a freshly started window is showing.
    ///
    /// **Account refusals are checked first**: the sign-in screen and the usage-limit modal can
    /// share the screen with other text, and pressing Enter after mistaking them for a slow
    /// confirmation prompt does not dismiss them.
    pub fn spawn_screen(&self) -> SpawnScreen {
        if self.0.is_empty() {
            return SpawnScreen::None_;
        }
        if shows_prompt(self.0, LOGIN_PROMPTS) {
            return SpawnScreen::LoginRequired;
        }
        if shows_prompt(self.0, LIMIT_PROMPTS) {
            return SpawnScreen::UsageLimited;
        }
        if shows_prompt(self.0, TRUST_PROMPTS) {
            return SpawnScreen::Trust;
        }
        if shows_prompt(self.0, BROWSER_TOOLS_PROMPTS) {
            return SpawnScreen::BrowserTools;
        }
        if shows_prompt(self.0, ONBOARDING_PROMPTS) {
            return SpawnScreen::Onboarding;
        }
        // Plain substring match here only. There is no real capture of this screen, and anchoring
        // on a guessed decoration would hurt more by **missing the real one**
        if self.0.to_ascii_lowercase().contains("local development") {
            return SpawnScreen::Confirm;
        }
        SpawnScreen::None_
    }

    /// Which first-run screen this is, for the startup watcher to press Enter once on each:
    /// `"text style"` or `"security notes"`.
    pub fn onboarding_step(&self) -> &'static str {
        if self.0.to_ascii_lowercase().contains("run /theme") {
            "text style"
        } else {
            "security notes"
        }
    }

    /// On the workspace-trust dialog: is the selected answer (the `❯` row) Yes? `None` if no
    /// row is selected or it is neither. Claude Code 2.1.276 lists "No, exit" first and
    /// selects it; older versions selected Yes.
    pub fn trust_selected_is_yes(&self) -> Option<bool> {
        let row = self.0.lines().find(|l| l.trim_start().starts_with('\u{276f}'))?.to_ascii_lowercase();
        if row.contains("yes") {
            Some(true)
        } else if row.contains("no, exit") {
            Some(false)
        } else {
            None
        }
    }

    /// Parse the Markdown of `claude -p "/context"`. A leading warning (such as "workspace not
    /// trusted") is passed over; None without the Model/Tokens headers, so the caller can say
    /// "couldn't read it" instead of posting garbage.
    pub fn context_report(&self) -> Option<ContextReport> {
        let raw = self.0;
        let model = header_value(raw, "**Model:**")?;
        let (used, total, pct) = tokens_header(raw)?;
        let mut categories = Vec::new();
        let mut in_table = false;
        for line in raw.split('\n') {
            let t = line.trim();
            // `/^###\s+Estimated usage by category/i`
            if t.strip_prefix("###").is_some_and(|r| {
                r.starts_with(char::is_whitespace)
                    && starts_with_ci(r.trim_start(), "Estimated usage by category")
            }) {
                in_table = true;
                continue;
            }
            if !in_table {
                continue;
            }
            if t.starts_with('#') {
                break; // the next heading ends the table
            }
            if !t.starts_with('|') {
                if !categories.is_empty() {
                    break;
                }
                continue;
            }
            // Drop both ends of `split('|')` (outside the table's vertical rules)
            let parts: Vec<&str> = t.split('|').map(str::trim).collect();
            let cells = parts.get(1..parts.len() - 1).unwrap_or(&[]);
            let [name, tokens, pct, ..] = cells else {
                continue;
            };
            if name.eq_ignore_ascii_case("category") {
                continue; // header row
            }
            if !name.is_empty() && name.chars().all(|c| c == '-') {
                continue; // markdown separator row
            }
            categories.push((name.to_string(), tokens.to_string(), pct.to_string()));
        }
        Some(ContextReport {
            model_label: ModelId::new(&model).friendly(&total),
            model,
            used,
            total,
            pct,
            categories,
        })
    }

    /// Parse the plain text of `claude -p "/usage"`. Only the limit rows
    /// `<label>: <n>% used [· resets <when>]` are taken; the "What's contributing…" breakdown after
    /// them is ignored. `· resets <when>` is **optional**: it is not printed at 0% (e.g. Current
    /// session right after a reset), but the row is still kept (dropping it was a bug). None if
    /// there are no rows.
    pub fn usage_rows(&self) -> Option<Vec<UsageRow>> {
        let rows: Vec<UsageRow> = self.0.split('\n').filter_map(parse_usage_line).collect();
        (!rows.is_empty()).then_some(rows)
    }

    /// Whether the screen is Claude Code's wait after a usage limit
    /// (`Continuing automatically at 3:40pm · Esc to cancel · /usage-credits to continue now`).
    ///
    /// It looks like a modal (it carries the cancel hint) but answering it with Escape only drops
    /// the timer: the conversation is untouched and the input box is live again. Left alone it
    /// holds every message until the stated time, even after the limit has lifted — a real thread
    /// sat on it while other threads of the same account were working (2026-11-22).
    pub fn waiting_out_usage_limit(&self) -> bool {
        self.modal_footer()
            .is_some_and(|f| f.to_ascii_lowercase().contains(AUTO_CONTINUE_HINT))
    }

    /// Sign that a modal **holds the keyboard**. Every Claude Code dialog shows a cancel hint at
    /// its foot (real screens 2026-08-18: the auto mode onboarding's
    /// `Enter to confirm · Esc to cancel` / `/model`'s
    /// `Enter to set as default · s to use this session only · Esc to cancel`).
    ///
    /// A running turn says `esc to interrupt`, a **different phrase**, so a working agent is not
    /// mistaken for a stuck one. The check ignores the dialog type: modals we don't know by name
    /// are exactly what causes silence, so no table of wordings.
    pub fn modal_footer(&self) -> Option<&'a str> {
        let lines: Vec<&str> = self.0.split('\n').collect();
        // **Counted from the last line with anything on it**, not the last line of the pane. A
        // worker that has barely spoken draws its conversation, modal and all, at the top of a
        // tall pane, and the capture carries every empty row beneath it — enough of them and
        // the hint fell outside the window, so a modal on a fresh worker was never seen at all
        let end = lines
            .iter()
            .rposition(|l| !l.trim().is_empty())
            .map_or(0, |i| i + 1);
        let from = end.saturating_sub(MODAL_FOOTER_TAIL);
        (from..end)
            .find(|&i| {
                let t = lines[i].trim().to_ascii_lowercase();
                // **Not always last on its line.** A tool's permission screen goes on after it
                // (`Esc to cancel · Tab to amend`): read as no modal, it sat unanswered on a real
                // machine after its Slack prompt timed out, and nobody was told
                ([CANCEL_HINT, EXIT_HINT]
                    .iter()
                    .any(|h| t.ends_with(h) || t.contains(&format!("{h} \u{b7} ")))
                    // **Esc that goes on without something** (`enter to confirm · esc to continue
                    // without claude.ai Plaud`, the question before a connector's sign-in,
                    // 2026-12-20): a modal all the same, with Enter and Esc named side by side
                    || (t.starts_with("enter to ") && t.contains(" \u{b7} esc to ")))
                    // **Our own notice quotes a footer** ("the agent is waiting on a dialog
                    // (… · Esc to cancel · …)"), and that notice is relayed to other agents. Typed
                    // into a worker's box it was read as a modal: the envelope's lines went to
                    // Slack as buttons and the delivery was refused (2026-11-22)
                    && !t.contains(OWN_NOTICE)
                    && !inside_input_box(&lines, i)
            })
            .map(|i| lines[i])
    }

    /// The rows a modal is offering and which one the cursor sits on. `None` when no modal
    /// holds the screen, or when the `❯` above the hint is the input box rather than a
    /// choice list (nothing to pick from).
    ///
    /// Shape taken from real screens: the rows are one unbroken block just above the cancel
    /// hint, exactly one of them carrying the `❯` cursor. They may be numbered
    /// (`❯ 1. Set it up`) or not (`❯ Try again`), and the rows that are not selected
    /// are indented with NBSP or spaces.
    ///
    /// **The dialog is not looked up by name.** Modals we do not know are exactly the ones
    /// that get stuck, so everything shown comes off the screen itself.
    pub fn dialog(&self) -> Option<crate::agent::Dialog> {
        // **The sign-in wait first**: its foot reads as a modal's (`enter to check sign-in · esc to
        // continue without …`), but it has no rows, and the `❯` above it is the prompt already sent
        if let Some(d) = self.sign_in_wait() {
            return Some(d);
        }
        // **An MCP server's form has fields, not rows**: read as a list, its one row was the name of
        // an unfilled field, and pressing it only led to an Accept that sent the field empty
        if let Some(f) = self.form_screen() {
            return Some(f.as_dialog());
        }
        let footer = self.modal_footer()?;
        let lines: Vec<&str> = self.0.split('\n').collect();
        let at = lines.iter().position(|l| *l == footer)?;
        let from = at.saturating_sub(DIALOG_LOOK_BACK);
        // The cursor row, and only one near the hint: a `❯` further up is the echo of a
        // line that was already sent, which would drag scrollback in as options
        let cursor = from
            + lines[from..at]
                .iter()
                .rposition(|l| l.trim_start().starts_with('❯'))?;
        // Leading whitespace in bytes - enough to tell a row of the block from the paragraph
        // above it, which is written further left
        let indent = |l: &str| l.len() - l.trim_start().len();
        let cursor_indent = indent(lines[cursor]);
        let is_row = |l: &str| !l.trim().is_empty() && indent(l) >= cursor_indent;
        let top = lines[from..cursor]
            .iter()
            .rposition(|l| !is_row(l))
            .map_or(from, |i| from + i + 1);
        let bottom = cursor
            + lines[cursor..at]
                .iter()
                .position(|l| !is_row(l))
                .unwrap_or(at - cursor);
        // A numbered list writes each row's description on the line below it, indented further
        // (seen on the question dialog 2026-09-25). Those lines are the row's continuation, not
        // rows of their own: where numbers are used, they are what marks a row.
        let block = &lines[top..bottom];
        let numbered = block.iter().any(|l| row_number(l).is_some());
        let text = |l: &str| strip_modal_decoration(l.trim()).trim_end().to_string();
        // A numbered list writes each row's description on the line below it, indented further
        // (the question dialog, seen 2026-09-25). Those lines belong to the row above: where
        // numbers are used, a number is what marks a row.
        let mut rows: Vec<(usize, String, String)> = Vec::new();
        for (i, l) in block.iter().enumerate() {
            // **The cursor's line is a row, numbered or not.** A several-choice list has a
            // "Submit" line the cursor can stand on; left out, the cursor had nowhere to be, and a
            // dialog plainly on screen read as no dialog at all (real machine, 2026-09-25)
            if !numbered || row_number(l).is_some() || top + i == cursor {
                let (label, detail) = split_column(strip_checkbox(&text(l)));
                rows.push((top + i, label, detail));
            } else if let Some((_, _, detail)) = rows.last_mut() {
                if !detail.is_empty() {
                    detail.push(' ');
                }
                detail.push_str(&text(l));
            }
        }
        // An empty row means that `\u{276f}` was the input box under the modal, not a choice
        if rows.is_empty() || rows.iter().any(|(_, label, _)| label.is_empty()) {
            return None;
        }
        let selected = rows.iter().position(|(i, _, _)| *i == cursor)?;
        let (title, context) = dialog_head(&lines[from..top], footer);
        Some(crate::agent::Dialog {
            title,
            context,
            footer: footer.trim().to_string(),
            selected,
            asked: false,
            options: rows.iter().map(|(_, label, _)| label.clone()).collect(),
            details: rows.into_iter().map(|(_, _, detail)| detail).collect(),
        })
    }

    /// The form an MCP server asks a person to fill, on Claude Code's own screen. It is drawn when
    /// nobody took the hook that carries the form (agentgw restarted while it waited, or the agent
    /// was started before agentgw had that hook). Real screen, its one list opened (2.1.358):
    ///
    /// ```text
    /// ────────────────────────────────────────────
    ///   MCP server “gmail” requests your input
    ///   This agent needs your permission to read …
    ///
    ///   ❯ Allow claude-code to use search_threads for thi…*: ▾
    ///                              ❯ ◯ Allow once
    ///                                ◯ Don't allow
    ///
    ///     Accept    Decline
    ///
    ///   ↑/↓ to navigate · backspace to unset · space to select · esc to cancel
    /// ```
    pub fn form_screen(&self) -> Option<FormScreen> {
        let footer = self.modal_footer()?;
        let lines: Vec<&str> = self.0.split('\n').collect();
        let foot = lines.iter().rposition(|l| *l == footer)?;
        let head = lines[..foot].iter().rposition(|l| {
            let t = l.trim();
            t.starts_with(crate::agent::FORM_TITLE) && [crate::agent::FORM_TITLE_END, crate::agent::LINK_TITLE_END].iter().any(|e| t.ends_with(e))
        })?;
        let link = lines[head].trim().ends_with(crate::agent::LINK_TITLE_END);
        // Drawn by Claude Code, not quoted in the conversation: right under the modal's rule
        if head == 0 || !is_rule(lines[head - 1]) {
            return None;
        }
        let plain = |l: &str| l.replacen('\u{276f}', " ", 1);
        let buttons = head + lines[head..foot].iter().rposition(|l| {
            let l = plain(l);
            let mut w = l.split_whitespace();
            (w.next(), w.next(), w.next()) == (Some("Accept"), Some("Decline"), None)
        })?;
        let body: Vec<&str> = lines[head + 1..buttons].to_vec();
        // The fields are the last paragraph over the buttons; what comes before is the message
        let end = body.iter().rposition(|l| !l.trim().is_empty()).map_or(0, |i| i + 1);
        let start = body[..end].iter().rposition(|l| l.trim().is_empty()).map_or(0, |i| i + 1);
        let said = |ls: &[&str]| ls.iter().map(|l| l.trim()).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ");
        let mut f = FormScreen {
            title: lines[head].trim().to_string(),
            footer: footer.trim().to_string(),
            on_accept: lines[buttons].trim_start().starts_with('\u{276f}'),
            ..Default::default()
        };
        // **No fields**: a page to open (its link is the last paragraph), or a plain yes or no. Taken
        // for some other dialog, the lines of the conversation above it became the buttons
        if link || start == 0 {
            let message = if link { body.iter().position(|l| l.trim().starts_with("http")).unwrap_or(end) } else { end };
            f.message = said(&body[..message]);
            return Some(f);
        }
        let block = &body[start..end];
        let indent = |l: &str| l.chars().take_while(|c| c.is_whitespace()).count();
        let left = block.iter().map(|l| indent(&plain(l))).min().unwrap_or(0);
        let mark = |l: &str| l.trim().trim_start_matches('\u{276f}').trim_start().strip_prefix(['\u{25ef}', '\u{25c9}', '\u{25cf}', '\u{25cb}']).map(|r| r.trim().to_string());
        f.message = said(&body[..start]);
        for l in block {
            if indent(&plain(l)) == left {
                let Some((label, value)) = plain(l).trim().rsplit_once(':').map(|(a, b)| (a.trim_end().trim_end_matches('*').to_string(), b.trim().to_string())) else {
                    // The last paragraph of a message of several, not a field
                    f.message = said(&body[..end]);
                    f.fields.clear();
                    f.choices.clear();
                    return Some(f);
                };
                f.fields.push((label, value));
            } else if let Some(c) = mark(l) {
                if l.trim_start().starts_with('\u{276f}') {
                    f.at = Some(f.choices.len());
                }
                f.choices.push(c);
            }
        }
        Some(f)
    }

    /// Claude Code waiting for a sign-in in the browser, which takes the whole screen and has no
    /// cancel hint at its foot, so [`Self::modal_footer`] does not see it. Real screen (a
    /// connector's sign-in tool, 2026-12-20, Claude Code 2.1.353):
    ///
    /// ```text
    ///   Sign in to claude.ai Plaud
    ///   ✢ Waiting for you to sign in with your browser…
    ///   ⚠ Not signed in yet. Finish in your browser.
    ///   Use the URL below to sign in (c to copy)
    /// https://claude.ai/api/organizations/…/mcp/start-auth/mcpsrv_…
    /// ```
    ///
    /// Read as a dialog of one row: Enter has Claude Code check the sign-in again, Esc gives it up.
    /// Missed, it held an agent for ten hours (2026-12-20): every message was typed into it and
    /// the thread was told to press a stop button that would not have helped.
    pub fn sign_in_wait(&self) -> Option<crate::agent::Dialog> {
        let lines: Vec<&str> = self.0.split('\n').map(str::trim_end).filter(|l| !l.trim().is_empty()).collect();
        let from = lines.len().saturating_sub(SIGN_IN_TAIL);
        let title_at = from + lines[from..].iter().rposition(|l| l.trim().starts_with(crate::agent::SIGN_IN_TITLE))?;
        let rest = &lines[title_at + 1..];
        if !rest.iter().any(|l| l.to_ascii_lowercase().contains(SIGN_IN_WAITING)) {
            return None;
        }
        let url_at = rest.iter().position(|l| l.trim().starts_with("https://"))?;
        // A link wider than the pane wraps onto the next lines: they carry no spaces
        let mut url = rest[url_at].trim().to_string();
        for l in &rest[url_at + 1..] {
            let t = l.trim();
            if l.starts_with(' ') || t.contains(char::is_whitespace) || is_rule(t) {
                break;
            }
            url.push_str(t);
        }
        if url.contains(char::is_whitespace) {
            return None;
        }
        Some(crate::agent::Dialog {
            title: lines[title_at].trim().to_string(),
            footer: String::new(),
            options: vec![crate::agent::SIGN_IN_ROW.to_string()],
            details: vec![String::new()],
            selected: 0,
            asked: false,
            context: vec![url],
        })
    }

    /// Whether the input box is the one Claude Code is drawing now: its `❯` line sits right under
    /// a rule, and a rule closes it below. The `❯` of a line already sent stays in the scrollback,
    /// and a screen that covers the box (a sign-in wait) leaves only that one to find.
    pub fn input_box_drawn(&self) -> bool {
        let lines: Vec<&str> = self.0.split('\n').filter(|l| !l.trim().is_empty()).collect();
        let Some(at) = lines.iter().rposition(|l| l.trim_start().starts_with('\u{276f}')) else {
            return false;
        };
        at > 0 && is_rule(lines[at - 1]) && lines[at + 1..].iter().any(|l| is_rule(l))
    }

    /// A turn is running: the line just above the input box is the spinner with its clock
    /// (`✻ Forging… (8s · ↓ 82 tokens)`, Claude Code 2.1.353 — the foot no longer says
    /// `esc to interrupt` there).
    pub fn working(&self) -> bool {
        let lines: Vec<&str> = self.0.split('\n').filter(|l| !l.trim().is_empty()).collect();
        let Some(at) = lines.iter().rposition(|l| l.trim_start().starts_with('\u{276f}')) else {
            return false;
        };
        at >= 2 && is_rule(lines[at - 1]) && parse_elapsed(lines[at - 2]).is_some()
    }

    /// The TUI's live input box = the **last** `❯` line of the pane. A command **already sent**
    /// stays on screen as the echoed `❯ /effort high`, shaped exactly like a line being typed;
    /// only its position tells them apart.
    pub fn input_line(&self) -> &str {
        self.0
            .split('\n')
            .rfind(|l| l.trim_start().starts_with('❯'))
            .unwrap_or("")
    }

    /// True only while `cmd` (e.g. `/effort`) sits **unsent** in the input box. Asking the whole
    /// pane would say yes forever because of the echo above.
    pub fn still_has_command(&self, cmd: &str) -> bool {
        self.input_line().contains(cmd)
    }

    /// Input box empty = **it was sent**. The `❯` line itself stays even when empty (followed by
    /// U+00A0, not a plain space; `trim` uses White_Space, so both go). A long message wraps
    /// inside the box and the `❯` line holds **the first line currently visible**. Whatever the
    /// content, "not empty = not sent yet" holds.
    ///
    /// Also returns empty when there is no `❯` line at all (a permission prompt covers the box /
    /// the screen can't be read), so we never press Enter on something we can't see.
    pub fn input_box_empty(&self) -> bool {
        self.input_line()
            .trim_start()
            .trim_start_matches('❯')
            .trim()
            .is_empty()
    }

    /// Lines printed when `/effort <level>` takes effect. Each names the level:
    /// `Set effort level to high (saved as your default …)`, auto's `Effort level set to auto`,
    /// and, **when the same level is picked again**, `Kept effort level as xhigh`.
    ///
    /// The third, `Kept effort level as`, was confirmed on a real machine 2026-07-29 (it pairs with
    /// `model`'s `Kept model as`). Code written against the 2026-07-17 TUI missed it and timed out
    /// every time.
    pub fn effort_confirmed(&self, level: &str) -> bool {
        let pane = self.0;
        [
            "set effort level to",
            "effort level set to",
            "kept effort level as",
        ]
        .iter()
        .any(|marker| {
            match_indices_ci(pane, marker).into_iter().any(|i| {
                let rest = &pane[i + marker.len()..];
                let t = rest.trim_start();
                // `\s+` needs at least one char / `\b` after the level (a following word char makes another word: `highest`)
                t.len() < rest.len()
                    && starts_with_ci(t, level)
                    && !t[level.len()..].starts_with(is_word)
            })
        })
    }

    /// Lines printed when `/model <name>` takes effect. The model is named by its **friendly
    /// name**, which contains the requested alias (`opus` → "Set model to Opus 4.8 …"). If already
    /// on that model it says "Kept model as Opus 4.8"; both mean "on the requested model".
    pub fn model_confirmed(&self, name: &str) -> bool {
        let pane = self.0;
        let name = name.to_ascii_lowercase();
        ["set model to", "kept model as"].iter().any(|marker| {
            match_indices_ci(pane, marker).into_iter().any(|i| {
                let rest = &pane[i + marker.len()..];
                // `\b` after the marker, and `[^\n]*`: look within the same line only
                !rest.starts_with(is_word) && {
                    let line = rest.split('\n').next().unwrap_or("");
                    // `\b` before the name (`myopus` is not opus)
                    match_indices_ci(line, &name)
                        .into_iter()
                        .any(|j| !line[..j].ends_with(is_word))
                }
            })
        })
    }

    /// Whether the `/effort` slider is on the pane (the footer hint line is a stable marker).
    pub fn effort_slider_open(&self) -> bool {
        self.0.contains("←/→ to adjust")
    }

    /// In a session **with history**, `/effort <level>` makes the TUI show a confirmation dialog
    /// before applying it (2026-07-29, real machine; a warning that the cache stops helping):
    /// ```text
    /// Change effort level?
    /// This conversation is cached for the current effort level. Switching to xhigh …
    /// ❯ 1. Yes, switch to xhigh
    ///   2. No, go back
    /// ```
    /// Only the heading is used as the marker; the option rows vary with the level. **The
    /// 2026-07-17 TUI had no such dialog.**
    pub fn effort_confirm_dialog_open(&self) -> bool {
        self.0.contains("Change effort level?")
    }

    /// Read the current effort level from the status line the TUI prints after the `/effort`
    /// slider is closed with Escape (right-aligned above the input box; both wordings measured):
    ///     ● high · /effort            (sometimes ○; the dot changes)
    ///     ✦ ultracode · xhigh effort + dynamic workflows for maximum thoroughness
    /// None if not on screen (not shown yet / replaced by another notice).
    ///
    /// `◉` (U+25C9) was added: the real machine on 2026-07-29 shows `◉ xhigh · /effort`.
    /// `●○✦` came from the 2026-07-17 TUI and the dot may change again (add new ones only here).
    pub fn effort_status(&self) -> Option<&'static str> {
        let pane = self.0;
        for (i, glyph) in pane
            .char_indices()
            .filter(|(_, c)| matches!(c, '●' | '○' | '✦' | '◉'))
        {
            let rest = pane[i + glyph.len_utf8()..].trim_start();
            for lv in STATUS_LEVELS {
                if rest
                    .strip_prefix(lv)
                    .is_some_and(|r| r.trim_start().starts_with('·'))
                {
                    return Some(lv);
                }
            }
        }
        None
    }

    /// The permission mode named by the footer **below** the input box. `manual` if there is no
    /// such line (the default is not announced).
    ///
    /// Only below the input box, so the same words in the conversation (a transcript discussing
    /// this feature) are not picked up; same anchor as `input_line`.
    pub fn mode_status(&self) -> &'static str {
        let foot = match self.0.rfind('❯') {
            Some(i) => &self.0[i..],
            None => self.0,
        };
        MODE_LABELS
            .iter()
            .find(|(label, _)| foot.contains(label))
            .map(|(_, name)| *name)
            .unwrap_or("manual")
    }

    /// Parse a captured pane. The anchor is the live compaction spinner, the line containing
    /// `Compacting conversation`, and from it we read:
    ///   • the elapsed timer in that line's parentheses, `(33s)` / `(1m 4s · …)` (if shown yet);
    ///   • the completion percent on the bar line just below (**limited** to the spinner line + the
    ///     next two, so a distant status line's `ctx:NN%` is never taken). Starting at the spinner
    ///     line also catches versions that put the % on the same line.
    /// A live spinner always shows one of them. A static mention (code, a comment, a transcript
    /// quoting this feature) has neither, so it is not mistaken for progress (the first version
    /// hung for minutes on this).
    pub fn compact_progress(&self) -> CompactProgress {
        let lines: Vec<&str> = self.0.split('\n').collect();
        let Some(idx) = lines
            .iter()
            .position(|l| !match_indices_ci(l, "compacting conversation").is_empty())
        else {
            return CompactProgress::default();
        };
        let spinner = lines[idx];
        let seconds = parse_elapsed(spinner);
        let tok = parse_tokens(spinner);
        let percent = lines[idx..(idx + 3).min(lines.len())]
            .iter()
            .filter(|l| !l.is_empty() && match_indices_ci(l, "ctx:").is_empty())
            .find_map(|l| parse_percent_line(l).filter(|v| *v <= 100));
        // No live progress signal at all → just static text that happens to contain the words
        if seconds.is_none() && percent.is_none() {
            return CompactProgress::default();
        }
        CompactProgress {
            active: true,
            seconds,
            tokens: tok.as_ref().map(|(_, n)| n.clone()),
            tokens_dir: tok.map(|(d, _)| d),
            percent: percent.map(|v| v as u8),
        }
    }

    /// Extract the sign-in URL (`https://…/oauth/authorize?…`) from the `claude auth login` pane.
    /// The URL follows `visit:` — on the same line in older CLIs (`claude.com/cai/…`), on the next
    /// line since 2.1.332 (`claude.ai/…`). So only the shape is pinned, not the host or the layout.
    /// A **wide** pane (the driver uses `-x 400`) fits it on one line; if a narrow pane wraps it,
    /// the continuation lines contain no whitespace, so they are joined back (stopping at a blank
    /// line, a line with spaces like "Paste code", or the end). None if absent.
    pub fn auth_login_url(&self) -> Option<String> {
        const MARKER: &str = "visit:";
        const SCHEME: &str = "https://";
        const PATH: &str = "/oauth/authorize?";
        let pane = self.0;
        let idx = pane.find(MARKER)?;
        let rest = pane[idx + MARKER.len()..].trim_start(); // skip the space or the line break
        let mut lines = rest.split('\n');
        let mut joined = lines.next().unwrap_or("").trim().to_string();
        for seg in lines {
            let seg = seg.trim();
            if seg.is_empty() || seg.contains(char::is_whitespace) {
                break; // blank line = end of URL / a line with spaces is body text ("Paste code"), not a wrap
            }
            joined.push_str(seg); // soft-wrap continuation: join it back
        }
        let i = joined.find(SCHEME)?;
        let url: String = joined[i..]
            .chars()
            .take_while(|c| !c.is_whitespace())
            .collect();
        let query = url.find(PATH)? + PATH.len();
        (url.len() > query).then_some(url) // needs at least one char of query
    }

    /// Classify the pane by the real markers of `claude auth login` (checked against real success
    /// and failure output):
    ///   success → "Login successful." (printed inline after "Paste code here …")
    ///   invalid → "Invalid code. Please make sure the full code was copied."
    /// Success **requires the explicit success marker**, so a bad code (or a crash / abort) never
    /// looks like success, and the Owner is bound only on a real sign-in.
    /// pending = still waiting.
    pub fn login_outcome(&self) -> LoginOutcome {
        let low = self.0.to_ascii_lowercase();
        if low.contains("login successful") {
            return LoginOutcome::Success;
        }
        // Only `\berror\b` uses word boundaries (not `errorless` or inside an identifier)
        let bare_error = low
            .match_indices("error")
            .any(|(i, m)| !low[..i].ends_with(is_word) && !low[i + m.len()..].starts_with(is_word));
        if bare_error || LOGIN_ERROR_MARKERS.iter().any(|m| low.contains(m)) {
            LoginOutcome::Error
        } else {
            LoginOutcome::Pending
        }
    }

    /// From the tail of a transcript, take the model id named by the **last** assistant record
    /// (`/"model"\s*:\s*"(claude-[^"]+)"/g` as a string scan).
    /// Only ids starting with `claude-` count, so an error record's `"model":"<synthetic>"` is
    /// skipped. The tail may be cut mid-line (a partial line doesn't match and is ignored).
    pub fn last_model_id(&self) -> Option<String> {
        let tail = self.0;
        let mut last = None;
        for (i, m) in tail.match_indices("\"model\"") {
            let rest = tail[i + m.len()..].trim_start();
            let Some(rest) = rest.strip_prefix(':').map(str::trim_start) else {
                continue;
            };
            let Some(rest) = rest.strip_prefix("\"claude-") else {
                continue;
            };
            // `[^"]+`: nothing after `claude-` means it is not an id
            let Some(end) = rest.find('"').filter(|e| *e > 0) else {
                continue;
            };
            last = Some(format!("claude-{}", &rest[..end]));
        }
        last
    }
}

/// A claude model identifier (a **full id** such as `claude-opus-4-8[1m]`).
pub struct ModelId<'a>(&'a str);

impl<'a> ModelId<'a> {
    pub fn new(id: &'a str) -> Self {
        ModelId(id)
    }

    /// The friendly name inside a full model id (`claude-fable-5` → `fable`). None if it contains
    /// none of the known names.
    pub fn alias(&self) -> Option<&'static str> {
        let lower = self.0.to_lowercase();
        MODEL_NAMES.iter().find(|n| lower.contains(**n)).copied()
    }

    /// Human-readable model name for headings: `("claude-opus-4-8", "1m")` → `Opus 4.8（1M context）`.
    /// The window note comes from the **Tokens total** (not the id's `[1m]` suffix): some versions
    /// omit the suffix even at 1M, while the total is always there. Falls back to the suffix only
    /// when the total can't be read. Non-claude ids are returned as is.
    pub fn friendly(&self, total: &str) -> String {
        let id = self.0;
        let t = total.trim();
        // `/^[\d.]+[mk]$/i`: ends in m/k with only digits and dots before it
        let numeric_total = matches!(t.chars().next_back(), Some('m' | 'M' | 'k' | 'K'))
            && t.len() > 1
            && t[..t.len() - 1]
                .chars()
                .all(|c| c.is_ascii_digit() || c == '.');
        let ctx = if numeric_total {
            t.to_ascii_uppercase()
        } else {
            id_context_suffix(id).unwrap_or_default()
        };
        let note = if ctx.is_empty() {
            String::new()
        } else {
            format!("（{ctx} context）")
        };
        let base = strip_brackets(id);
        let parts: Vec<&str> = base.split('-').collect();
        let label = match parts.split_first() {
            Some((&"claude", tail)) if !tail.is_empty() => {
                let family = capitalize(tail[0]);
                let ver = tail[1..].join(".");
                if ver.is_empty() {
                    family
                } else {
                    format!("{family} {ver}")
                }
            }
            _ => base,
        };
        format!("{label}{note}")
    }
}

// ── parsing helpers ──
// Hand-written scanning helpers (no `regex` dependency)

/// Prefix match ignoring ASCII case (in place of regex `/i`).
fn starts_with_ci(s: &str, prefix: &str) -> bool {
    s.get(..prefix.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
}

/// regex `\w` (word character). `\b` checks both sides with this.
fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// All match positions ignoring ASCII case (like regex `/i` plus the engine advancing).
/// `to_ascii_lowercase` changes only ASCII, so byte positions match the original. Pass `needle` in lowercase.
fn match_indices_ci(hay: &str, needle: &str) -> Vec<usize> {
    hay.to_ascii_lowercase()
        .match_indices(needle)
        .map(|(i, _)| i)
        .collect()
}

/// The **value** of `**Key:**`: the line after skipping following whitespace (newlines included,
/// as `\s*` does). None if the value is empty.
fn header_value(raw: &str, key: &str) -> Option<String> {
    let i = raw.find(key)?;
    let rest = raw[i + key.len()..].trim_start();
    let line = rest.split('\n').next().unwrap_or("").trim_end();
    (!line.is_empty()).then(|| line.to_string())
}

/// `**Tokens:** <used> / <total> (<pct>)`, like a regex with three captures.
/// A malformed header is skipped and the next `**Tokens:**` is tried (as a regex would advance).
fn tokens_header(raw: &str) -> Option<(String, String, String)> {
    const KEY: &str = "**Tokens:**";
    for (i, _) in raw.match_indices(KEY) {
        let s = raw[i + KEY.len()..].trim_start();
        // `[^/\s]+`: a run with no slash and no whitespace
        let used: String = s
            .chars()
            .take_while(|c| !c.is_whitespace() && *c != '/')
            .collect();
        if used.is_empty() {
            continue;
        }
        let Some(s) = s[used.len()..].trim_start().strip_prefix('/') else {
            continue;
        };
        let s = s.trim_start();
        let total: String = s
            .chars()
            .take_while(|c| !c.is_whitespace() && *c != '(')
            .collect();
        if total.is_empty() {
            continue;
        }
        let Some(s) = s[total.len()..].trim_start().strip_prefix('(') else {
            continue;
        };
        let Some(end) = s.find(')') else { continue };
        return Some((used, total, s[..end].trim().to_string()));
    }
    None
}

/// The rest after `used`, like `(?:.*?\bresets\s+(.+?))?\s*$`.
/// `Some("")` = the line ends with no reset clause / `Some(when)` = has a clause /
/// **None = not a limit row** (extra text that isn't `resets` remains).
fn usage_reset_clause(tail: &str) -> Option<String> {
    let lower = tail.to_ascii_lowercase(); // ASCII-only, so byte positions match tail
    let mut from = 0;
    while let Some(rel) = lower[from..].find("resets") {
        let i = from + rel;
        // `\b`: no boundary if the previous char is a word char (`presets` is not resets)
        let word_before = tail[..i]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let after = &tail[i + "resets".len()..];
        if !word_before && after.starts_with(char::is_whitespace) {
            return Some(after.trim().to_string());
        }
        from = i + "resets".len();
    }
    tail.trim().is_empty().then(String::new)
}

/// Read one line as a limit row. Hand-written `^\s*(.+?):\s*(\d+)%\s+used\b…$`:
/// the label is a lazy match, so split at **the first colon that parses**.
fn parse_usage_line(line: &str) -> Option<UsageRow> {
    for (ci, _) in line.match_indices(':') {
        let label = line[..ci].trim();
        if label.is_empty() {
            continue; // `(.+?)` needs at least one char
        }
        let after = line[ci + 1..].trim_start();
        let pct: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
        if pct.is_empty() {
            continue;
        }
        let Some(rest) = after[pct.len()..].strip_prefix('%') else {
            continue;
        };
        let trimmed = rest.trim_start();
        if trimmed.len() == rest.len() {
            continue; // `\s+` needs at least one char
        }
        if !starts_with_ci(trimmed, "used") {
            continue;
        }
        let rest = &trimmed["used".len()..];
        // `\b` right after `used`: a following word char makes another word (`usedxx`)
        if rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        // continue here too: if the rest is not a reset clause, only this colon was the wrong
        // split, and a lazy match tries the next colon (`A: 12% used, X: 66% used` matches at the second)
        let Some(reset) = usage_reset_clause(rest) else {
            continue;
        };
        return Some(UsageRow {
            label: label.to_string(),
            pct,
            reset,
        });
    }
    None
}

/// Elapsed seconds from `(33s)` / `(1m 4s · ↑ 876 tokens)`. Hand-written
/// `\((?:(\d+)m\s*)?(\d+)s\b[^)]*\)`: digits start **right after** `(` (`(elapsed 33s)` does not match).
fn parse_elapsed(spinner: &str) -> Option<u32> {
    for (i, _) in spinner.match_indices('(') {
        let s = &spinner[i + 1..];
        let d1: String = s.chars().take_while(char::is_ascii_digit).collect();
        if d1.is_empty() {
            continue;
        }
        let after = &s[d1.len()..];
        // `Nm` means minutes. Otherwise the first number is the seconds (the regex optional group backtracking)
        let (mins, secs, rest) = match after.strip_prefix(['m', 'M']) {
            Some(r) => {
                let r = r.trim_start();
                let d2: String = r.chars().take_while(char::is_ascii_digit).collect();
                if d2.is_empty() {
                    continue;
                }
                (d1.parse().unwrap_or(0), d2.clone(), &r[d2.len()..])
            }
            None => (0u32, d1.clone(), after),
        };
        // After `s\b` comes `[^)]*\)`; `[^)]*` can't cross `)`, so this just means "a `)` follows"
        let Some(tail) = rest.strip_prefix(['s', 'S']) else {
            continue;
        };
        if tail.starts_with(is_word) || !tail.contains(')') {
            continue;
        }
        return Some(mins * 60 + secs.parse().unwrap_or(0));
    }
    None
}

/// Token count in the spinner line's parentheses, like `([↑↓])\s*([\d.]+[km]?)\s*tokens`.
fn parse_tokens(spinner: &str) -> Option<(char, String)> {
    for (i, dir) in spinner
        .char_indices()
        .filter(|(_, c)| matches!(c, '↑' | '↓'))
    {
        let s = spinner[i + dir.len_utf8()..].trim_start();
        let mut num: String = s
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        if num.is_empty() {
            continue;
        }
        let after = &s[num.len()..];
        // `[km]?` is inside the capture (`1.6k` is printed as one token)
        let after = match after.strip_prefix(['k', 'm', 'K', 'M']) {
            Some(r) => {
                num.push_str(&after[..after.len() - r.len()]);
                r
            }
            None => after,
        };
        if starts_with_ci(after.trim_start(), "tokens") {
            return Some((dir, num));
        }
    }
    None
}

/// The **first** match of `(\d{1,3})\s*%` in a line. Skip whitespace before `%` and take up to 3 digits backwards.
fn parse_percent_line(line: &str) -> Option<u32> {
    for (i, _) in line.match_indices('%') {
        let head = line[..i].trim_end();
        let digits: String = head
            .chars()
            .rev()
            .take_while(char::is_ascii_digit)
            .take(3)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        if !digits.is_empty() {
            return digits.parse().ok(); // only the first match in the line
        }
    }
    None
}

/// Strip leading decoration, in order: decoration → option number → whitespace.
/// How far above the cancel hint a modal's own text can be. Past that is scrollback.
/// The words every cancel hint ends with.
const CANCEL_HINT: &str = "esc to cancel";

/// The hint of a modal whose Esc ends Claude Code instead of backing out (the screen saying a
/// conversation was started on another account). It is a modal all the same: read as none,
/// a resumed agent sat in front of it with its messages queued and nobody told.
const EXIT_HINT: &str = "esc to exit";

/// How long a line of rule characters has to be to count as a modal's top edge. Short ones
/// (`---`, `—`) are text.
const MODAL_TOP_RULE_MIN: usize = 10;

/// Words of our own "waiting on a dialog" notice (see `Claude::not_accepting_keys`), which
/// quotes the footer it saw.
const OWN_NOTICE: &str = "waiting on a dialog";

/// Whether line `i` sits in the input box: between the box's two rules, at or below its `❯`.
/// A message being typed in (or a long one wrapping) can carry any words, a footer's included.
fn inside_input_box(lines: &[&str], i: usize) -> bool {
    let Some(top) = lines[..i].iter().rposition(|l| is_rule(l)) else {
        return false;
    };
    let below = lines[i + 1..].iter().any(|l| is_rule(l));
    below
        && lines[top + 1..=i]
            .iter()
            .any(|l| l.trim_start().starts_with('\u{276f}'))
}

/// The words of the usage-limit wait's footer (see [`Pane::waiting_out_usage_limit`]).
const AUTO_CONTINUE_HINT: &str = "continuing automatically";

/// How close to the foot of the pane a real hint line sits. The TUI draws it just above the
/// input box: the tallest real case (the auto mode onboarding) leaves 5 lines below it.
///
/// **Both anchors earn their keep.** The check used to be "these words appear anywhere on the
/// screen", and a thread that merely *talked* about dialogs jammed itself: an agent's own
/// sentence with the words in the middle was read as a modal, every delivery was refused, and
/// the person was told to answer a dialog that was not there (57 refusals over an hour on a
/// real machine 2026-09-25). Ending with the words drops the sentence that runs on; the tail
/// drops the same words quoted higher up the conversation.
const MODAL_FOOTER_TAIL: usize = 10;

const DIALOG_LOOK_BACK: usize = 30;

/// How many lines from the foot of the screen the sign-in wait's title may sit. The real screen
/// takes five, and a long link wraps onto a few more.
const SIGN_IN_TAIL: usize = 10;

/// What the sign-in wait says under its title, in lower case.
const SIGN_IN_WAITING: &str = "sign in with your browser";

/// Characters of the modal's question kept for the thread. A paragraph, not an essay.
const DIALOG_TITLE_CAP: usize = 300;

/// The line shown above the rows: the modal's question, or, when it does not ask one, the
/// paragraph sitting just above them. The hint line stands in when there is neither, which at
/// least says "this is a dialog".
///
/// **Whole paragraphs, not single lines.** The screen wraps a question over several lines, so
/// the `?` is rarely at the end of one — looking line by line missed the workspace-trust
/// question entirely and fell back to the hint. Only the lines above the rows are searched:
/// a `?` taken from the whole pane would pick up something a person said that is still in the
/// scrollback.
/// The modal's title (see above) and what it shows above and under that title: on a
/// permission screen, the kind of call ("Bash command", "Read file"), the line saying what it is
/// for, and the command or the path itself — a title such as "Reads outside the working
/// directories are blocked" says nothing of *which* folder (2026-12-06: the Owner could not judge
/// one). Only the lines below the modal's top rule count: above it is the conversation.
fn dialog_head(head: &[&str], footer: &str) -> (String, Vec<String>) {
    let rule = head
        .iter()
        // **Any long rule, not only `─`.** The account screens draw theirs with `▔`; read as
        // no rule, the conversation above went into the thread as what the modal showed
        .rposition(|l| {
            let t = l.trim();
            (!t.is_empty() && t.chars().all(|c| c == '\u{2500}' || c == '\u{2501}'))
                || (is_rule(l) && t.chars().count() >= MODAL_TOP_RULE_MIN)
        });
    let modal = rule.map_or(head, |i| &head[i + 1..]);
    // **The title is looked for under the rule too.** A read block's screen asks no question,
    // and a `?` in the conversation above (a link's query) was taken for its title (2026-12-06)
    let paragraphs: Vec<Vec<String>> = modal
        // A rule is a separator like a blank line, not a line of text: the model screen draws
        // one above its title, and joining it in wrote box-drawing characters into the thread
        .split(|l| l.trim().is_empty() || is_rule(l))
        .map(|p| {
            p.iter()
                .map(|l| strip_modal_decoration(l.trim()).trim_end().to_string())
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|p: &Vec<String>| !p.is_empty())
        .collect();
    // A boxed block shows what the call runs: a `?` in it (a URL's query) is not the modal asking
    let boxed: Vec<bool> = modal
        .split(|l| l.trim().is_empty() || is_rule(l))
        .filter(|p| p.iter().any(|l| !strip_modal_decoration(l.trim()).trim_end().is_empty()))
        .map(|p| p.iter().all(|l| l.trim().is_empty() || l.trim_start().starts_with('\u{2502}')))
        .collect();
    let asks = |i: usize, p: &Vec<String>| !boxed.get(i).copied().unwrap_or(false) && p.iter().any(|l| l.contains('?'));
    let chosen = paragraphs
        .iter()
        .enumerate()
        .rev()
        .find(|(i, p)| asks(*i, p))
        // **A table of labels is not a heading.** With no question, the paragraph just above the
        // rows stands in; on the account screen that is "Started as … / Logged in as …", which
        // made the first of them the title (2026-12-08). The paragraph before it is the heading
        .or_else(|| {
            let mut it = paragraphs.iter().enumerate().rev();
            let last = it.next()?;
            if last.1.iter().all(|l| is_label_row(l)) {
                it.next().or(Some(last))
            } else {
                Some(last)
            }
        })
        .map(|(i, p)| (asks(i, p), p));
    let title = match chosen {
        // **A question is joined, a heading is not.** The screen wraps a question over several
        // lines, so its words have to be put back together; a heading is followed by its own
        // blurb, and reading that out as well buried the two words that said what was being
        // asked ("Select model", under a paragraph about default models).
        Some((true, p)) => p.join(" "),
        Some((false, p)) => p[0].clone(),
        None => footer.trim().to_string(),
    };
    let cap = |s: String| {
        if s.chars().count() <= DIALOG_TITLE_CAP {
            s
        } else {
            s.chars().take(DIALOG_TITLE_CAP - 1).collect::<String>() + "\u{2026}"
        }
    };
    // What the modal shows besides its title, line by line. A boxed block (`│ …`, a command the
    // screen wrapped over several lines) is put back together as one line.
    let clean = |l: &str| strip_modal_decoration(l.trim()).trim_end().to_string();
    let mut context: Vec<String> = Vec::new();
    for p in modal.split(|l| l.trim().is_empty() || is_rule(l)).filter(|p| !p.is_empty()) {
        let lines: Vec<String> = p.iter().map(|l| clean(l)).filter(|l| !l.is_empty()).collect();
        // The title's own paragraph, when the title is a question put back together from it
        if lines.is_empty() || lines.join(" ") == title {
            continue;
        }
        let boxed = p.iter().all(|l| l.trim_start().starts_with('\u{2502}'));
        if boxed {
            context.push(lines.join(" "));
        } else {
            context.extend(lines);
        }
    }
    // **A heading the screen wrapped is read whole.** The title is a heading's first line only, so a
    // sentence that runs on ("… Add the directory with /add-dir, or remove") was cut, and then
    // shown again whole as context (2026-12-06). The whole line takes its place
    let mut title = title;
    if let Some(i) = context.iter().position(|c| c.len() > title.len() && c.starts_with(&title)) {
        title = context.remove(i);
    }
    // The title is not context
    context.retain(|c| !c.is_empty() && *c != title);
    let context = context.into_iter().map(cap).collect();
    (cap(title), context)
}

/// `Logged in as  alice@example.com`: a label, two or more spaces, then its value.
fn is_label_row(line: &str) -> bool {
    line.trim().split_once("  ").is_some_and(|(label, value)| !label.is_empty() && !value.trim().is_empty())
}

/// A multi-choice row's box, ticked or not (`[ ] Alpha`, `[\u{2714}] Bravo`), is not part of its
/// name. Left on, it went into every button and — worse — made the screen's rows never match
/// the question the hook had already posted, so the watch took the form down and put the raw
/// screen up in its place.
fn strip_checkbox(row: &str) -> &str {
    for mark in ["[ ] ", "[\u{2714}] ", "[\u{2713}] ", "[x] ", "[X] "] {
        if let Some(rest) = row.strip_prefix(mark) {
            return rest;
        }
    }
    row
}

/// Split a row into what it is called and what it says about itself.
///
/// **The TUI lays a row out in columns**, padding with spaces so the descriptions line up:
/// `Opus 5.5               Most capable for ambitious work`. A button has no columns, so the
/// padding came through as one long label with the end cut off ("Opus 5.5    Most capable for
/// ambitio…"). Two spaces in a row are that padding — a name does not contain them.
fn split_column(row: &str) -> (String, String) {
    match row.find("  ") {
        Some(i) => (
            row[..i].trim_end().to_string(),
            row[i..].trim_start().to_string(),
        ),
        None => (row.to_string(), String::new()),
    }
}

/// The number the TUI writes in front of a row (`\u{276f} 1. Set it up` -> `Some(1)`).
/// A row's description, written on the line below it, carries none.
fn row_number(line: &str) -> Option<u32> {
    let t = line.trim().trim_start_matches(MODAL_DECORATION);
    let digits = t.len() - t.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    if digits == 0 || !(t[digits..].starts_with('.') || t[digits..].starts_with(')')) {
        return None;
    }
    t[..digits].parse().ok()
}

fn strip_modal_decoration(line: &str) -> &str {
    let t = line.trim_start_matches(MODAL_DECORATION);
    let digits = t.len() - t.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    if digits == 0 {
        return t;
    }
    match t[digits..]
        .strip_prefix('.')
        .or_else(|| t[digits..].strip_prefix(')'))
    {
        Some(rest) => rest.trim_start(),
        None => t,
    }
}

/// "Is the screen **itself** printing this prompt?" **The line-start anchor is everything**: the
/// same words in the middle of a line (this repo's source, grep output, a quoted Slack message)
/// are not the screen.
fn shows_prompt(pane: &str, prompts: Prompts) -> bool {
    pane.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        let body = strip_modal_decoration(&lower);
        prompts.iter().any(|(prefixes, stems)| {
            prefixes.iter().any(|p| {
                body.strip_prefix(p)
                    .is_some_and(|rest| stems.iter().any(|s| rest.starts_with(s)))
            })
        })
    })
}

/// Drop every `[...]` and trim (like `id.replace(/\[[^\]]*\]/g, '').trim()`).
/// An unclosed `[` is not a bracket; leave it.
fn strip_brackets(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('[') {
        let Some(j) = rest[i + 1..].find(']') else {
            break;
        };
        out.push_str(&rest[..i]);
        rest = &rest[i + 1 + j + 1..];
    }
    out.push_str(rest);
    out.trim().to_string()
}

/// Window size (`"1M"`) from the id's `[<n>m]` suffix. None if absent. `/\[(\d+)\s*m\]/i`
fn id_context_suffix(id: &str) -> Option<String> {
    for (i, _) in id.match_indices('[') {
        let s = &id[i + 1..];
        let digits: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            continue;
        }
        let r = s[digits.len()..].trim_start();
        if matches!(r.chars().next(), Some('m' | 'M')) && r[1..].starts_with(']') {
            return Some(format!("{digits}M"));
        }
    }
    None
}

fn capitalize(s: &str) -> String {
    let mut cs = s.chars();
    match cs.next() {
        Some(c) => c.to_uppercase().collect::<String>() + cs.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The sign-in wait that held an agent ten hours on 2026-12-20, from the log of the thread
    /// (Claude Code 2.1.353, a pane 150 wide). Above the rule: the conversation, with the `❯` of the
    /// prompt that started the turn still on screen.
    pub const SIGN_IN_SCREEN: &str = "\u{276f} plaud \u{8b70}\u{4e8b}\u{9332}\u{3068}\u{308a}\u{3053}\u{3093}\u{3067}\n\
        \u{25cf} Bash(cd ~/dev/3d-it && git log --oneline -8)\n  \
        \u{23bf}  $ cd ~/dev/3d-it && git log --oneline -8 -- meetings/3dmatrix\n     bin 2>/dev/null | head\n\
        \u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n  \
        Sign in to claude.ai Plaud\n  \
        \u{2722} Waiting for you to sign in with your browser\u{2026}\n  \
        \u{26a0} Not signed in yet. Finish in your browser.\n  \
        Use the URL below to sign in (c to copy)\n\
        https://claude.ai/api/organizations/479723fc-8ef0-44df-980f-f5b341aeb5da/mcp/start-auth/mcpsrv_01NaPTnrmHLcj5q77PhN9EWf\n\n\n";

    /// The real screens, captured whole from a test Claude Code (2.1.353, 150 by 45) on the account
    /// whose Plaud sign-in had lapsed, 2026-12-20 11:32 JST: the question first, then the wait.
    pub const SIGN_IN_ASK_REAL: &str = "\n \u{2590}\u{259b}\u{2588}\u{2588}\u{2588}\u{259b}\u{2588}   Claude Code v2.1.353\n\u{259d}\u{259c}\u{2588}\u{2588}\u{2588}\u{2588}\u{2588}\u{2588}\u{2580}  Opus 5.5 \u{b7} Claude Team\n \u{259d}\u{259d}   \u{259d}\u{259d}   /tmp/claude-1000/s/288600556345/scratchpad/probe\n\n\u{258e} Claim up to $500/month in API credits: https://clau.de/api-credits\n\n\u{276f} ToolSearch \u{3067} mcp__claude_ai_Plaud__authenticate \u{3092}\u{8aad}\u{307f}\u{8fbc}\u{307f}\u{3001}\u{5f15}\u{6570}\u{306a}\u{3057}\u{3067}1\u{56de}\u{3060}\u{3051}\u{547c}\u{3093}\u{3067}\u{304f}\u{3060}\u{3055}\u{3044}\u{3002}\u{307b}\u{304b}\u{306e}\u{64cd}\u{4f5c}\u{306f}\u{3057}\u{306a}\u{3044}\u{3067}\u{304f}\u{3060}\u{3055}\u{3044}\u{3002}\n\n\u{25cf} Calling Plaud \u{b7} 36s\u{2026}\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n  Sign in to claude.ai Plaud?\n\n  Sign in with your browser. Claude then continues your request here.\n\n  \u{276f} Yes, sign in\n    Not now\n\n  enter to confirm \u{b7} esc to continue without claude.ai Plaud\n\n\n\n\n\n";
    pub const SIGN_IN_WAIT_REAL: &str = "\n \u{2590}\u{259b}\u{2588}\u{2588}\u{2588}\u{259b}\u{2588}   Claude Code v2.1.353\n\u{259d}\u{259c}\u{2588}\u{2588}\u{2588}\u{2588}\u{2588}\u{2588}\u{2580}  Opus 5.5 \u{b7} Claude Team\n \u{259d}\u{259d}   \u{259d}\u{259d}   /tmp/claude-1000/s/288600556345/scratchpad/probe\n\n\u{258e} Claim up to $500/month in API credits: https://clau.de/api-credits\n\n\u{276f} ToolSearch \u{3067} mcp__claude_ai_Plaud__authenticate \u{3092}\u{8aad}\u{307f}\u{8fbc}\u{307f}\u{3001}\u{5f15}\u{6570}\u{306a}\u{3057}\u{3067}1\u{56de}\u{3060}\u{3051}\u{547c}\u{3093}\u{3067}\u{304f}\u{3060}\u{3055}\u{3044}\u{3002}\u{307b}\u{304b}\u{306e}\u{64cd}\u{4f5c}\u{306f}\u{3057}\u{306a}\u{3044}\u{3067}\u{304f}\u{3060}\u{3055}\u{3044}\u{3002}\n\n\u{25cf} Calling Plaud \u{b7} 54s\u{2026}\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n  Sign in to claude.ai Plaud\n\n  \u{b7} Waiting for you to sign in with your browser\u{2026}\n\n  Use the URL below to sign in (c to copy)\n\nhttps://claude.ai/api/organizations/479723fc-8ef0-44df-980f-f5b341aeb5da/mcp/start-auth/mcpsrv_01NaPTnrmHLcj5q77PhN9EWf?product_surface=cli\n\n  Hold Shift (Option in iTerm2, Fn in Terminal.app) while selecting to use your terminal's native copy\n\n  enter to check sign-in \u{b7} esc to continue without claude.ai Plaud\n\n\n\n\n\n";

    #[test]
    fn the_real_sign_in_screens_are_read() {
        let ask = Pane::new(SIGN_IN_ASK_REAL).dialog().expect("the question before the sign-in");
        assert_eq!(ask.title, "Sign in to claude.ai Plaud?");
        assert_eq!(ask.options, vec!["Yes, sign in", "Not now"]);
        assert_eq!(ask.sign_in(), None);
        let wait = Pane::new(SIGN_IN_WAIT_REAL).dialog().expect("the sign-in wait");
        assert_eq!(
            wait.sign_in(),
            Some((
                "claude.ai Plaud",
                "https://claude.ai/api/organizations/479723fc-8ef0-44df-980f-f5b341aeb5da/mcp/start-auth/mcpsrv_01NaPTnrmHLcj5q77PhN9EWf?product_surface=cli"
            ))
        );
    }

    #[test]
    fn the_sign_in_wait_reads_as_a_dialog_with_its_link() {
        let p = Pane::new(SIGN_IN_SCREEN);
        let d = p.dialog().expect("the sign-in wait");
        assert_eq!(
            d.sign_in(),
            Some((
                "claude.ai Plaud",
                "https://claude.ai/api/organizations/479723fc-8ef0-44df-980f-f5b341aeb5da/mcp/start-auth/mcpsrv_01NaPTnrmHLcj5q77PhN9EWf"
            ))
        );
        assert_eq!((d.options.len(), d.selected, d.asked), (1, 0, false));
        // The `❯` above is the prompt already sent, not a box with text in it
        assert!(!p.input_box_drawn());
        assert!(!p.input_box_empty(), "the old reading, which took the echo for an unsent box");
    }

    #[test]
    fn a_sign_in_link_wider_than_the_pane_is_joined_up() {
        let narrow = "  Sign in to claude.ai Plaud\n  \u{2722} Waiting for you to sign in with your browser\u{2026}\n  \
            Use the URL below to sign in (c to copy)\nhttps://claude.ai/api/organizations/o-1/mcp/st\nart-auth/mcpsrv_01X\n";
        let d = Pane::new(narrow).dialog().unwrap();
        assert_eq!(d.sign_in().map(|(_, u)| u), Some("https://claude.ai/api/organizations/o-1/mcp/start-auth/mcpsrv_01X"));
    }

    #[test]
    fn talk_of_signing_in_is_not_a_sign_in_wait() {
        // The words in the conversation, with the input box drawn under them
        let talk = "\u{25cf} Sign in to claude.ai Plaud first.\n  Waiting for you to sign in with your browser is what it says.\n\
            \u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n\u{276f} \u{a0}\n\
            \u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n  \u{23f5}\u{23f5} auto mode on\n";
        assert_eq!(Pane::new(talk).dialog(), None);
        assert!(Pane::new(talk).input_box_drawn());
    }

    /// Ctrl+C stops a running turn (measured 2026-12-20), so the box is emptied only when the
    /// spinner is not over it.
    #[test]
    fn the_spinner_over_the_box_says_a_turn_is_running() {
        let rule = "\u{2500}".repeat(20);
        let working = format!("\u{2733} Forging\u{2026} (8s \u{b7} \u{2193} 82 tokens)\n{rule}\n\u{276f} \u{9014}\u{4e2d}\n{rule}\n  \u{23f5}\u{23f5} auto mode on\n");
        let idle = format!("\u{25cf} done\n{rule}\n\u{276f} \u{9014}\u{4e2d}\n{rule}\n  \u{23f5}\u{23f5} auto mode on\n");
        assert!(Pane::new(&working).working());
        assert!(!Pane::new(&idle).working());
        assert!(Pane::new(&idle).input_box_drawn());
    }

    // ── Reading the screen and output ─────────────────────────────────────────
    // Everything below **guards against TUI drift** (two cases confirmed on real machines).
    // Do not drop a single one; without them the next drift goes unnoticed.

    /// Same sample as the const of this name in the old `command.rs` (shared with the rendering tests).
    const CONTEXT_RAW: &str = "\
some preamble\n\n**Model:** claude-opus-4-8[1m]\n**Tokens:** 43.8k / 1m (4%)\n\n\
### Estimated usage by category\n\n| Category | Tokens | % |\n| --- | --- | --- |\n\
| System prompt | 3.2k | 0.3% |\n| Messages | 40.6k | 4.1% |\n| Free space | 956k | 95.6% |\n\n\
### Custom Agents\nignored\n";

    #[test]
    fn parses_context_output() {
        let r = Pane::new(CONTEXT_RAW).context_report().unwrap();
        assert_eq!(
            (
                r.model.as_str(),
                r.used.as_str(),
                r.total.as_str(),
                r.pct.as_str()
            ),
            ("claude-opus-4-8[1m]", "43.8k", "1m", "4%")
        );
        assert_eq!(r.categories.len(), 3);
        assert_eq!(r.categories[0].0, "System prompt");
        assert!(Pane::new("no headers here").context_report().is_none());
    }

    /// The 1M note comes from the **Tokens total** (some versions have the id's `[1m]`, some don't).
    #[test]
    fn context_window_note_comes_from_total() {
        assert_eq!(
            ModelId::new("claude-opus-4-8").friendly("1m"),
            "Opus 4.8（1M context）"
        );
        // Falls back to the id's `[<n>m]` suffix only when the total can't be read
        assert_eq!(
            ModelId::new("claude-opus-4-8[1m]").friendly("-"),
            "Opus 4.8（1M context）"
        );
        assert_eq!(
            ModelId::new("claude-haiku").friendly("200k"),
            "Haiku（200K context）"
        );
        assert_eq!(ModelId::new("gpt-4").friendly(""), "gpt-4"); // non-claude ids stay raw
    }

    /// Coverage for the old `command::model_alias` / `command::last_model_id`
    /// (split from the old `id_shapes_and_mentions`; the rest of the id-shape coverage is in `command.rs`).
    #[test]
    fn model_id_alias_and_transcript_tail() {
        assert_eq!(ModelId::new("claude-fable-5").alias().unwrap(), "fable");
        assert_eq!(ModelId::new("gpt-4").alias(), None);
        // The **last** claude- id wins. `<synthetic>` is not a model
        let tail = "{\"model\":\"claude-opus-4-5\"}\n{\"model\" : \"claude-fable-5\"}\n\
                    {\"model\":\"<synthetic>\"}\n";
        assert_eq!(
            Pane::new(tail).last_model_id().as_deref(),
            Some("claude-fable-5")
        );
        assert_eq!(
            Pane::new("{\"model\":\"<synthetic>\"}").last_model_id(),
            None
        );
        assert_eq!(Pane::new("model claude-fable-5 の話").last_model_id(), None);
    }

    #[test]
    fn parses_usage_rows() {
        let raw = "\
Opening usage…\nCurrent session (all models): 12% used · resets Jul 29 at 5pm\n\
Current week (all models): 66% used · resets Aug 1 at 9am\nCurrent session: 0% used\n\
What's contributing to your limits\nignored: 55% something\n";
        let rows = Pane::new(raw).usage_rows().unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].pct, "12");
        assert_eq!(rows[2].reset, ""); // a 0% row is kept even without resets
        assert!(Pane::new("garbage").usage_rows().is_none());
        // The lazy label match **does not drop the row**; it moves to the next colon
        let two = Pane::new("A: 12% used, X: 66% used").usage_rows().unwrap();
        assert_eq!(two.len(), 1);
        assert_eq!(
            (
                two[0].label.as_str(),
                two[0].pct.as_str(),
                two[0].reset.as_str()
            ),
            ("A: 12% used, X", "66", "")
        );
        // Real output from 2026-07 (`claude -p /usage` pasted as is): resets with a time zone, and
        // a "What's contributing" breakdown containing `%` and colons. Take **only** the limit rows
        let live = "\
You are currently using your subscription to power your Claude Code usage\n\n\
Current session: 21% used · resets Jul 29 at 12:29am (Asia/Tokyo)\n\
Current week (all models): 42% used · resets Jul 29 at 4:59pm (Asia/Tokyo)\n\n\
What's contributing to your limits usage?\n\
Last 24h · 2120 requests · 21 sessions\n\
  98% of your usage came from subagent-heavy sessions\n\
  Top skills: /superpowers:writing-plans 2%, /claude-api 1%\n";
        let rows = Pane::new(live).usage_rows().unwrap();
        assert_eq!(
            rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
            ["Current session", "Current week (all models)"]
        );
        assert_eq!(rows[0].reset, "Jul 29 at 12:29am (Asia/Tokyo)"); // don't split at the `12:29` in the line
    }

    #[test]
    fn input_line_is_the_last_prompt() {
        let pane = "❯ /effort high\nSet effort level to high (saved)\n❯ ";
        assert_eq!(Pane::new(pane).input_line().trim(), "❯"); // a sent echo is not the input line
        assert!(!Pane::new(pane).still_has_command("/effort"));
        assert!(Pane::new("❯ /effort").still_has_command("/effort"));
    }

    #[test]
    fn confirmations_match_both_wordings() {
        assert!(Pane::new("Set effort level to high (saved as default)").effort_confirmed("high"));
        assert!(Pane::new("Effort level set to auto").effort_confirmed("auto"));
        assert!(!Pane::new("Set effort level to highest").effort_confirmed("high")); // word boundary
        // The third wording, for re-picking the same level (the exact line from a real machine, 2026-07-29)
        assert!(Pane::new("Kept effort level as xhigh").effort_confirmed("xhigh"));
        assert!(!Pane::new("Kept effort level as xhigh").effort_confirmed("high")); // word boundary
        assert!(Pane::new("⏺ Set model to Opus 4.8 (claude-opus-4-8)").model_confirmed("opus"));
        assert!(Pane::new("Kept model as Opus 4.8").model_confirmed("opus"));
        assert!(!Pane::new("model: opus is nice").model_confirmed("opus"));
    }

    #[test]
    fn compact_pane_reads_live_signals_only() {
        let live = "✳ Compacting conversation… (1m 4s · ↑ 1.6k tokens)\n▐▏████░░░░ 31%\n";
        let p = Pane::new(live).compact_progress();
        assert!(p.active);
        assert_eq!((p.seconds, p.percent), (Some(64), Some(31)));
        assert_eq!(p.tokens.as_deref(), Some("1.6k"));
        // A static mention (no timer, no %) is inactive
        assert!(
            !Pane::new("the words Compacting conversation appear in prose")
                .compact_progress()
                .active
        );
        // ctx:NN% is not taken as the percent
        let ctx = "✳ Compacting conversation… (3s)\n  ctx:42%\n";
        assert_eq!(Pane::new(ctx).compact_progress().percent, None);
    }

    /// Read the current permission mode from the footer line (real lines from 2026-07-31).
    #[test]
    fn mode_status_reads_the_footer_below_the_input_box() {
        let pane = |foot: &str| {
            format!(
                "user: mode を実装した\n\
                 ─────\n\
                 ❯ \n\
                 ─────\n\
                   ~  ctx:4%  14:38  Opus 5\n{foot}"
            )
        };
        assert_eq!(
            Pane::new(&pane("  ⏵⏵ auto mode on (shift+tab to cycle) · ← 1 agent")).mode_status(),
            "auto"
        );
        assert_eq!(
            Pane::new(&pane("  ⏸ plan mode on (shift+tab to cycle)")).mode_status(),
            "plan"
        );
        assert_eq!(
            Pane::new(&pane("  ⏵⏵ accept edits on (shift+tab to cycle)")).mode_status(),
            "edit"
        );
        assert_eq!(
            Pane::new(&pane("  ⏸ manual mode on · ← 1 agent")).mode_status(),
            "manual"
        );
        // No such line → manual (if it ever disappears again, this falls back to the default)
        assert_eq!(Pane::new(&pane("")).mode_status(), "manual");
        // The same words in the conversation are above the input box, so they are not picked up
        assert_eq!(
            Pane::new(&pane("").replace("mode を実装した", "plan mode on の話")).mode_status(),
            "manual"
        );
    }

    #[test]
    fn effort_status_and_slider() {
        assert!(Pane::new("… ←/→ to adjust …").effort_slider_open());
        assert_eq!(
            Pane::new("  ● high · /effort").effort_status(),
            Some("high")
        );
        assert_eq!(
            Pane::new("✦ ultracode · xhigh effort + …").effort_status(),
            Some("ultracode")
        );
        // 2026-07-29 real machine (the exact line that failed E2E twice in a row): the dot drifted to ◉
        assert_eq!(
            Pane::new("                  ◉ xhigh · /effort").effort_status(),
            Some("xhigh")
        );
        assert_eq!(Pane::new("nothing here").effort_status(), None);
    }

    #[test]
    fn effort_change_dialog_is_detected_and_not_mistaken_for_a_confirmation() {
        // Full dialog from a real machine, 2026-07-29 (`/effort xhigh` in a session with history)
        let dialog = "\
Change effort level?
Your next response will be slower and use more tokens
This conversation is cached for the current effort level. Switching to xhigh means \
the full history gets re-read on your next message.
❯ 1. Yes, switch to xhigh
  2. No, go back";
        assert!(Pane::new(dialog).effort_confirm_dialog_open());
        // The dialog is **not yet** applied. Don't read it as done even though a line names the level
        assert!(!Pane::new(dialog).effort_confirmed("xhigh"));
        assert_eq!(Pane::new(dialog).effort_status(), None);
        // The option's `❯` row looks like the input box, but no command is left (don't invite an Enter retry)
        assert!(!Pane::new(dialog).still_has_command("/effort"));
        assert!(!Pane::new("… ←/→ to adjust …").effort_confirm_dialog_open());
    }

    #[test]
    fn login_pane_parsers() {
        let pane =
            "… visit: https://claude.com/cai/oauth/authorize?code=abc\ndef\n\nPaste code here";
        assert_eq!(
            Pane::new(pane).auth_login_url().unwrap(),
            "https://claude.com/cai/oauth/authorize?code=abcdef"
        ); // soft-wrap joined back
        // Claude Code 2.1.332: the URL moved to the line after `visit:` and to another host
        let pane = "takashi@host:~$ claude auth login\nOpening browser to sign in…\n\
                    If the browser didn't open, visit:\n\
                    https://claude.ai/oauth/authorize?code=true&state=xyz\n\
                    Paste code here if prompted >";
        assert_eq!(
            Pane::new(pane).auth_login_url().unwrap(),
            "https://claude.ai/oauth/authorize?code=true&state=xyz"
        );
        // ...and a narrow pane wraps it there too
        let pane = "If the browser didn't open, visit:\nhttps://claude.ai/oauth/auth\norize?a=1\nPaste code here";
        assert_eq!(
            Pane::new(pane).auth_login_url().unwrap(),
            "https://claude.ai/oauth/authorize?a=1"
        );
        // Still waiting for the URL to print, or some other link
        assert!(Pane::new("If the browser didn't open, visit:\n").auth_login_url().is_none());
        assert!(Pane::new("visit: https://example.com/help\n").auth_login_url().is_none());
        assert!(Pane::new("no marker").auth_login_url().is_none());
        assert!(matches!(
            Pane::new("… Login successful.").login_outcome(),
            LoginOutcome::Success
        ));
        assert!(matches!(
            Pane::new("Invalid code. …").login_outcome(),
            LoginOutcome::Error
        ));
        assert!(matches!(
            Pane::new("waiting").login_outcome(),
            LoginOutcome::Pending
        ));
    }

    // ── Classifying and watching startup screens ─────────────────────────────
    // The real-screen wording was captured on 2026-08-02.

    /// Verbatim `tmux capture-pane` output from a real machine, 2026-08-02.
    pub(crate) const TRUST_PANE: &str = "\
 Accessing workspace:

 /root

 Quick safety check: Is this a project you created or one you trust? (Like your
 own code, a well-known open source project, or work from your team). If not,
 take a moment to review what's in this folder first.

 Claude Code'll be able to read, edit, and execute files here.

 Security guide

 \u{276f} 1. Yes, I trust this folder
   2. No, exit

 Enter to confirm \u{b7} Esc to cancel";

    /// Real screen from Claude Code 2.1.276 (2026-09-18). **No comes first and is selected by
    /// default**: pressing just Enter picks exit
    pub(crate) const TRUST_PANE_NO_FIRST: &str = "\
 Accessing workspace:

 /tmp

 Quick safety check: Is this a project you created or one you trust? (Like your own code, a well-known open source project, or work from your team). If not, take a moment to review what's in this
 folder first.

 Claude Code'll be able to read, edit, and execute files here.

 Security guide

 \u{276f} No, exit
   Yes, I trust this folder

 Enter to confirm \u{b7} Esc to cancel";

    /// The screen above after pressing Down once.
    pub(crate) const TRUST_PANE_YES_SECOND: &str = "\
 Accessing workspace:

 /tmp

 Security guide

   No, exit
 \u{276f} Yes, I trust this folder

 Enter to confirm \u{b7} Esc to cancel";

    /// A real modal that stopped a thread on 2026-09-24, read back from a screenshot of the
    /// pane. Two things the numbered dialogs do not have: **the rows carry no numbers**, and
    /// the modal's heading is not the paragraph nearest them.
    ///
    /// Transcribed from an image, so the exact decoration (space or NBSP) cannot be sworn to.
    /// What the reading leans on — one block of rows above the hint, exactly one of them
    /// carrying the cursor — is plain in the picture.
    const PERMISSION_MODAL: &str = "\
\u{25cf} Calling a tool, running 2 shell commands \u{b7} 5m 47s\u{2026}\n\
 \u{2514} $ grep -rn 'something' docs/notes.md | head -20\n\
\n\
 Computer Use needs macOS permissions\n\
\n\
 Accessibility: \u{2718} not granted\n\
 Screen Recording: \u{2718} not granted\n\
\n\
 Grant the missing permissions in System Settings, then select \"Try again\".\n\
\n\
 \u{276f} Open System Settings \u{2192} Accessibility\n\
   Open System Settings \u{2192} Screen Recording\n\
   Try again\n\
\n\
 Enter to confirm \u{b7} Esc to cancel";

    /// A **real** pane, captured 2026-09-25 while a thread jammed. Nothing was on screen but
    /// the conversation — and the agent's own sentence about dialogs was read as a modal, so
    /// every delivery was refused for an hour (57 retries) and the person was told to go and
    /// answer a dialog that did not exist.
    ///
    /// Local details taken out; the load-bearing parts are kept as captured: the sentence runs
    /// on past the words, it sits 14 lines above the foot, and the status line at the very
    /// bottom says `esc to interrupt`, which a working agent always shows.
    const JAMMED_PANE: &str = "\
\u{25cf} The test never reached the new code path: the bridge only looks at the screen when a\n\
  \u{2014} then Slack's stop button sent ESC and cancelled it. The dialog's footer does contain Esc to cancel, so detection should fire.\n\
\n\
  I've asked whether to add the deferred screen watch.\n\
\n\
\u{273b} Cooked for 1m 16s \u{b7} done 1:47 AM\n\
\n\
\u{276f} [Image #1] I am seeing issue.\n\
  \u{23bf}  [Image #1]\n\
\n\
\u{25cf} Capturing the pane and finding the false footer\n\
\n\
\u{2500}\u{2500}\u{2500}\u{2500}\n\
\u{276f} \u{a0}\n\
\u{2500}\u{2500}\u{2500}\u{2500}\n\
  \u{23f5}\u{23f5} auto mode on (shift+tab to cycle) \u{b7} esc to interrupt \u{2190} for agents\n";

    /// A worker that has barely spoken: its conversation, the modal with it, sits at the top of
    /// the pane and the capture runs on through every empty row below. The hint was counted from
    /// the bottom of the pane, so thirty blank rows put it out of reach and the modal was never
    /// seen (a fresh worker on a real machine, 2026-09-25 — eleven minutes and nothing posted).
    #[test]
    fn a_modal_on_a_short_screen_is_seen_through_the_blank_rows_under_it() {
        let pane = format!("{TRUST_PANE}{}", "\n".repeat(30));
        let d = Pane::new(&pane).dialog().expect("the modal is up");
        assert_eq!(d.options, ["Yes, I trust this folder", "No, exit"]);
    }

    /// 2026-11-22: a relayed message carrying our own "waiting on a dialog (… · Esc to cancel · …)"
    /// notice was read as a modal while it sat in the input box. The envelope's lines went to
    /// Slack as buttons and the delivery was refused.
    #[test]
    fn a_message_in_the_input_box_is_not_a_dialog() {
        let pane = "\u{25cf} Done.\n\n\u{2500}\u{2500}\u{2500}\u{2500}\n\
                    \u{276f} <channel source=\"plugin:agentgw:agentgw\" channel_id=\"C1\">\n  \
                    This is the result of your ask.\n  \
                    Your message has not reached the other agent yet (the agent is waiting on a\n  \
                    dialog (Continuing automatically at 12:40am \u{b7} Esc to cancel \u{b7} /usage-credits\n  \
                    to continue now)\n\
                    \u{2500}\u{2500}\u{2500}\u{2500}\n  \
                    \u{23f5}\u{23f5} auto mode on (shift+tab to cycle)\n";
        let p = Pane::new(pane);
        assert_eq!(p.modal_footer(), None);
        assert_eq!(p.dialog(), None);
        assert!(!p.waiting_out_usage_limit());
        // The notice quoted on one line, anywhere near the foot, is not a footer either
        let quoted = "  the agent is waiting on a dialog (Continuing automatically at 12:40am \u{b7} Esc to cancel \u{b7} x)\n";
        assert_eq!(Pane::new(quoted).modal_footer(), None);
    }

    /// The usage-limit wait sits **below** the box's bottom rule, so it is still seen.
    #[test]
    fn the_usage_limit_wait_is_seen() {
        let pane = "\u{2500}\u{2500}\u{2500}\u{2500}\n\u{276f} \n\u{2500}\u{2500}\u{2500}\u{2500}\n  \
                    \u{26a0} Usage limit reached \u{b7} limit resets 3:40pm\n    \
                    Continuing automatically at 3:40pm \u{b7} Esc to cancel \u{b7} /usage-credits to continue now\n  \
                    \u{23f5}\u{23f5} auto mode on (shift+tab to cycle)\n";
        assert!(Pane::new(pane).waiting_out_usage_limit());
    }

    #[test]
    fn a_sentence_about_dialogs_is_not_a_dialog() {
        let p = Pane::new(JAMMED_PANE);
        assert_eq!(
            p.modal_footer(),
            None,
            "the agent's own words were read as a modal"
        );
        assert_eq!(p.dialog(), None);
        // The same words at the foot of the pane, written as the TUI writes them, still count
        let real = format!("{JAMMED_PANE}\n \u{276f} 1. Go ahead\n   2. Stop\n\n Enter to confirm \u{b7} Esc to cancel");
        assert!(Pane::new(&real).modal_footer().is_some());
    }

    /// The **real** `/model` screen, captured from a live pane 2026-09-25. Three things the
    /// other fixtures do not have: a rule above the title, a heading with its own blurb
    /// under it, and a list long enough to wear a scroll arrow on its last visible row.
    const MODEL_SCREEN: &str = "\
\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\n\
   Select model\n\
   Switch between Claude models. Your pick becomes the default for new sessions. For other/previous model names, specify with --model.\n\
\n\
     1.  Default (recommended)  Opus 5.5 \u{b7} Best for everyday, complex tasks\n\
     2.  Opus 5.5               Most capable for ambitious work\n\
     3.  Fable 5.1              For your toughest challenges\n\
     4.  Sonnet 5               Most efficient for everyday tasks\n\
     5.  Haiku 4.5              Fastest for quick answers\n\
   \u{276f} 6.  Opus 5 \u{2714}               Best for everyday, complex tasks\n\
     7.  Fable 5                Most capable for your hardest and longest-running tasks\n\
     8.  Opus 4.8               Best for everyday, complex tasks\n\
     9.  Opus 4.7               Best for everyday, complex tasks\n\
   \u{2193} 10. Opus 4.6               Best for everyday, complex tasks\n\
      \u{2026} +1 model\n\
\n\
   \u{25cf} High effort (default) \u{2190}/\u{2192} to adjust\n\
\n\
   Use /fast to turn on Fast mode (Opus 5.5).\n\
\n\
   Enter to set as default \u{b7} s to use this session only \u{b7} Esc to cancel";

    /// Everything the live screen broke at once: the title came out as a row of box-drawing
    /// characters followed by the blurb, and the tenth row -- the one wearing the scroll arrow --
    /// was swallowed as the ninth row's description, so it had no button.
    #[test]
    fn the_real_model_screen_reads_as_a_heading_and_ten_rows() {
        let d = Pane::new(MODEL_SCREEN).dialog().expect("a modal is up");
        assert_eq!(d.title, "Select model");
        assert_eq!(d.options.len(), 10, "{:?}", d.options);
        // **The name alone.** The screen aligns each description in a column, and carrying that
        // padding into a button gave "Opus 5.5      Most capable for ambitio\u{2026}"
        assert_eq!(d.options[1], "Opus 5.5");
        assert_eq!(d.details[1], "Most capable for ambitious work");
        assert_eq!(d.options[0], "Default (recommended)");
        assert_eq!(d.options[9], "Opus 4.6");
        assert!(d.options.iter().all(|o| !o.contains("  ")), "{:?}", d.options);
        assert_eq!(d.selected, 5, "the cursor is on the sixth row");
        assert_eq!(d.footer, "Enter to set as default \u{b7} s to use this session only \u{b7} Esc to cancel");
    }

    /// A resumed conversation that was started on another account (Claude Code, 2026-12-08).
    /// The conversation above the rule is made up; the screen is as captured.
    pub const OTHER_ACCOUNT_SCREEN: &str = "\u{25cf} Nothing changed since the last list.\n  One task is left, due on 12/10.\n\
        \u{273b} Baked for 9s \u{b7} done 1:33 AM\n\n\
        \u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\n\
        \x20 This session belongs to another account\n\n\
        \x20 Started as    another account\n\
        \x20 Logged in as  alice@example.com (Example Inc)\n\n\
        \x20   Exit Claude Code\n\
        \x20   Change login\n\
        \x20 \u{276f} Copy to alice@example.com (Example Inc) and continue\n\n\n\
        \x20 Enter to confirm \u{b7} Esc to exit\n\n\n\n";

    /// The confirmation after "Copy to … and continue" (same day, same window).
    pub const COPY_SESSION_SCREEN: &str = "\u{25cf} Nothing changed since the last list.\n  It is waiting for the Owner.\n\
        \u{273b} Crunched for 7s \u{b7} done 1:27 AM\n\
        \u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\u{2594}\n\
        \x20 Copy this session to alice@example.com (Example Inc)?\n\n\
        \x20 Continuing this conversation in a new account shares its history, including the files that Claude read, with that account. Its organization's\n\
        \x20 admins may be able to read it.\n\n\
        \x20   Continue\n\
        \x20 \u{276f} Go Back\n\n\n\
        \x20 Enter to confirm \u{b7} Esc to cancel\n";

    #[test]
    fn the_other_account_screen_is_a_modal_and_shows_only_its_own_lines() {
        let d = Pane::new(OTHER_ACCOUNT_SCREEN).dialog().expect("a modal is up");
        assert_eq!(d.title, "This session belongs to another account");
        assert_eq!(
            d.options,
            ["Exit Claude Code", "Change login", "Copy to alice@example.com (Example Inc) and continue"]
        );
        assert_eq!(d.selected, 2);
        assert_eq!(d.footer, "Enter to confirm \u{b7} Esc to exit");
        // Nothing of the conversation above the rule
        assert!(d.context.iter().all(|c| !c.contains("Nothing changed") && !c.contains("Baked")), "{:?}", d.context);
        assert!(d.context.iter().any(|c| c.contains("Logged in as")), "{:?}", d.context);
    }

    #[test]
    fn the_copy_session_screen_shows_only_its_own_lines() {
        let d = Pane::new(COPY_SESSION_SCREEN).dialog().expect("a modal is up");
        assert_eq!(d.title, "Copy this session to alice@example.com (Example Inc)?");
        assert_eq!(d.options, ["Continue", "Go Back"]);
        assert_eq!(d.selected, 1);
        assert!(d.context.iter().all(|c| !c.contains("Nothing changed") && !c.contains("Crunched")), "{:?}", d.context);
        assert_eq!(d.context.len(), 2, "{:?}", d.context);
    }

    #[test]
    fn dialog_reads_rows_that_carry_no_numbers() {
        let d = Pane::new(PERMISSION_MODAL).dialog().expect("a modal is up");
        assert_eq!(
            d.options,
            [
                "Open System Settings \u{2192} Accessibility",
                "Open System Settings \u{2192} Screen Recording",
                "Try again",
            ]
        );
        assert_eq!(d.selected, 0);
        assert_eq!(d.footer, "Enter to confirm \u{b7} Esc to cancel");
        // No question on this screen, so the paragraph just above the rows stands in. The
        // heading two paragraphs up would read better, but nothing on the screen marks it as
        // the heading, and guessing is what put the hint line in the notice before this
        assert_eq!(
            d.title,
            "Grant the missing permissions in System Settings, then select \"Try again\"."
        );
    }

    /// Captured from 2.1.358 asked by a test server the way Google's asks (2026-12-27): its list
    /// closed, opened, and picked.
    const FORM_CLOSED: &str = "\u{276f} find the mail\n\n\u{25cf} Calling gmail\n\n\
────────────────────────────────────────────────────────────────────────────────\n  \
MCP server \u{201c}gmail\u{201d} requests your input\n  \
This agent needs your permission to read content from outside its approved list based on your organization's\n  \
policy. Do you want to allow this?\n\n  \
\u{276f} Allow claude-code to use search_threads for thi\u{2026}*: \u{25b8} not set\n\n    \
Accept    Decline\n\n  \
\u{2191}/\u{2193} to navigate \u{b7} backspace to unset \u{b7} \u{2192} to expand \u{b7} esc to cancel\n\n\n";
    const FORM_OPEN: &str = "\
────────────────────────────────────────────────────────────────────────────────\n  \
MCP server \u{201c}gmail\u{201d} requests your input\n  \
Do you want to allow this?\n\n  \
\u{276f} Allow claude-code to use search_threads for thi\u{2026}*: \u{25be}\n                               \
\u{25ef} Allow once\n                             \
\u{276f} \u{25ef} Always allow this tool\n                               \
\u{25ef} Don't allow\n\n    \
Accept    Decline\n\n  \
\u{2191}/\u{2193} to navigate \u{b7} backspace to unset \u{b7} space to select \u{b7} esc to cancel\n";
    const FORM_PICKED: &str = "\
────────────────────────────────────────────────────────────────────────────────\n  \
MCP server \u{201c}gmail\u{201d} requests your input\n  \
Do you want to allow this?\n\n    \
Allow claude-code to use search_threads for thi\u{2026}*: Always allow this tool\n\n  \
\u{276f} Accept    Decline\n\n  \
\u{2191}/\u{2193} to navigate \u{b7} esc to cancel\n";
    const FORM_FIELDS: &str = "\
────────────────────────────────────────────────────────────────────────────────\n  \
MCP server \u{201c}cal\u{201d} requests your input\n  \
Where should the event go?\n\n  \
\u{276f} Calendar*:       \u{25b8} not set\n    \
Notify guests*:  not set\n                     \
Sends an email to each guest\n\n    \
Accept    Decline\n\n  \
\u{2191}/\u{2193} to navigate \u{b7} backspace to unset \u{b7} \u{2192} to expand \u{b7} esc to cancel\n";

    #[test]
    fn a_servers_form_offers_what_its_list_holds_and_never_its_empty_field() {
        let closed = Pane::new(FORM_CLOSED);
        assert!(closed.form_screen().unwrap().opens());
        let d = closed.dialog().unwrap();
        assert!(d.options.is_empty(), "nothing to press yet: {:?}", d.options);
        assert_eq!(d.title, "MCP server \u{201c}gmail\u{201d} requests your input");
        assert!(d.context[0].ends_with("based on your organization's policy. Do you want to allow this?"), "{:?}", d.context);

        let d = Pane::new(FORM_OPEN).dialog().unwrap();
        assert_eq!(d.options, ["Allow once", "Always allow this tool", "Don't allow"]);
        assert_eq!(d.selected, 1);

        let f = Pane::new(FORM_PICKED).form_screen().unwrap();
        assert!(f.on_accept && !f.opens());
        assert_eq!(f.fields[0].1, "Always allow this tool");

        let f = Pane::new(FORM_FIELDS).form_screen().unwrap();
        assert!(!f.opens(), "two fields are not one pick");
        assert_eq!(f.fields.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>(), ["Calendar", "Notify guests"]);
        assert!(Pane::new(FORM_FIELDS).dialog().unwrap().options.is_empty());
        // Several can be taken from this list: it is not one pick either
        let many = FORM_OPEN.replace('\u{25ef}', "\u{2610}").replace("select", "toggle");
        assert!(Pane::new(&many).form_screen().unwrap().list_open());
        assert!(Pane::new(&many).dialog().unwrap().form().unwrap().unreadable);
        assert!(Pane::new(&FORM_OPEN.replace('─', "x")).form_screen().is_none(), "words in the conversation are not the screen");
    }

    /// Captured from 2.1.358 after agentgw restarted (2026-12-28): a plain yes or no, and a page to
    /// open. The first offered the lines of the conversation as buttons, the second a bare "Accept".
    #[test]
    fn a_servers_form_with_no_field_offers_nothing_but_to_cancel_it() {
        let rule = "\u{2500}".repeat(80);
        let above = "\u{276f} <channel source=\"x\">\n  delete it\n  </channel>\n\n\u{25cf} Calling gmail\n\n";
        let ask = format!(
            "{above}{rule}\n  MCP server \u{201c}gmail\u{201d} requests your input\n  Delete the draft?\n\n    Accept  \u{276f} Decline\n\n  \u{2191}/\u{2193} to navigate \u{b7} esc to cancel\n"
        );
        let link = format!(
            "{above}{rule}\n  MCP server \u{201c}gmail\u{201d} wants to open a URL\n\n  Open the page to connect\n\n  https://example.com/connect\n\n  \u{276f} Accept    Decline\n\n  \u{2190}/\u{2192} to switch \u{b7} esc to cancel\n"
        );
        let paragraphs = ask.replace("Delete the draft?", "Delete the draft?\n\n  It cannot be undone.");
        for (pane, message) in [(&ask, "Delete the draft?"), (&link, "Open the page to connect"), (&paragraphs, "Delete the draft? It cannot be undone.")] {
            let d = Pane::new(pane).dialog().unwrap();
            assert!(d.options.is_empty(), "{:?}", d.options);
            let c = d.form().unwrap();
            assert!(c.unreadable && c.server == "gmail", "{c:?}");
            assert_eq!(c.message, message);
        }
    }

    /// The question dialog (`AskUserQuestion`), read back from a screenshot of a real pane
    /// 2026-09-25. **Every row carries a description on the line below it**, and Claude Code
    /// adds rows of its own past the ones that were asked for.
    ///
    /// From an image, so the decoration cannot be sworn to; the shape it is read for — a number
    /// in front of every row, descriptions indented under them — is plain in the picture.
    const QUESTION_MODAL: &str = "\
 Which one next?\n\
\n\
 \u{276f} 1. Watch the screen\n\
      Look at a quiet worker now and then, so nobody has to speak first\n\
   2. Update the laptop\n\
      It is the only one left behind\n\
   3. Nothing for now\n\
      Stop once this is confirmed\n\
   4. Type something.\n\
\n\
 Enter to select \u{b7} \u{2191}/\u{2193} to navigate \u{b7} Esc to cancel";

    /// The descriptions under each row used to be counted as rows of their own, which made a
    /// 4-row list look like 7 and put the buttons out of step with the screen.
    /// A multi-choice row's box is not part of its name. Left on, it made the screen never match
    /// the question already posted from the hook, and the watch swapped the form for the raw
    /// screen. Shape as captured from a live dialog 2026-09-25.
    #[test]
    fn a_checkbox_is_not_part_of_a_rows_name() {
        let pane = "\
\u{2190}  \u{2612} Q1  \u{2610} Q2  \u{2714} Submit  \u{2192}\n\
Which ones?\n\
\n\
  1. [\u{2714}] Alpha\n\
         first\n\
\u{276f} 2. [ ] Bravo\n\
         second\n\
  3. [ ] Type something\n\
\n\
Enter to select \u{b7} Tab/Arrow keys to navigate \u{b7} Esc to cancel";
        let d = Pane::new(pane).dialog().expect("a modal is up");
        assert_eq!(&d.options[..2], ["Alpha", "Bravo"]);
        assert_eq!(d.selected, 1);
    }

    /// The **real** screen from a machine where answering failed (2026-09-25): the cursor on the
    /// unnumbered "Submit" line of a several-choice list. It read as no dialog, and the answer
    /// was refused with the dialog in plain sight.
    const CURSOR_ON_SUBMIT: &str = "\
\u{2190}  \u{2610} Next step  \u{2714} Submit  \u{2192}\n\
\n\
What would you like to look at next? (pick any)\n\
\n\
  1. [ ] The build\n\
         run cargo build / test and see whether it passes\n\
  2. [ ] Production\n\
         run status and check the versions and routes\n\
  3. [ ] Recent commits\n\
         list what went in over the last few days\n\
  4. [ ] The sticky\n\
         check how the progress message is drawn\n\
  5. [ ] Type something\n\
\u{276f}    Submit\n\
\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n\
  6. Chat about this\n\
\n\
Enter to select \u{b7} \u{2191}/\u{2193} to navigate \u{b7} ctrl+g to edit in VS Code \u{b7} Esc to cancel";

    #[test]
    fn the_cursor_on_an_unnumbered_line_still_reads_as_a_dialog() {
        let d = Pane::new(CURSOR_ON_SUBMIT).dialog().expect("the dialog is on screen");
        assert_eq!(&d.options[..5], ["The build", "Production", "Recent commits", "The sticky", "Type something"]);
        assert_eq!(d.options[d.selected], "Submit");
    }

    #[test]
    fn a_rows_description_is_not_a_row_of_its_own() {
        let d = Pane::new(QUESTION_MODAL).dialog().expect("a modal is up");
        assert_eq!(
            d.options,
            [
                "Watch the screen",
                "Update the laptop",
                "Nothing for now",
                "Type something.",
            ]
        );
        assert_eq!(d.selected, 0);
        assert_eq!(d.title, "Which one next?");
    }

    #[test]
    fn dialog_reads_numbered_rows_and_where_the_cursor_is() {
        let d = Pane::new(TRUST_PANE).dialog().expect("a modal is up");
        assert_eq!(d.options, ["Yes, I trust this folder", "No, exit"]);
        assert_eq!(d.selected, 0);
        // The question wins over the paragraph nearest the rows ("Security guide")
        assert!(d.title.starts_with("Quick safety check"), "{}", d.title);

        let moved = Pane::new(TRUST_PANE_YES_SECOND)
            .dialog()
            .expect("a modal is up");
        assert_eq!(moved.options, ["No, exit", "Yes, I trust this folder"]);
        assert_eq!(moved.selected, 1);
    }

    /// A tool's permission screen left on the agent after its Slack prompt timed out (a real
    /// Windows machine, 2026-11-18). Its hint goes on past "Esc to cancel", and it was not read as
    /// a modal at all, so it never reached anyone.
    #[test]
    fn a_permission_screen_whose_hint_goes_on_is_a_dialog() {
        let pane = concat!(
            "\u{25cf} Finding keymap.ahk on the dock dev share\n",
            "\u{2500}\u{2500}\u{2500}\u{2500}\n",
            " PowerShell command\n",
            " Find keymap.ahk on the dock dev share\n",
            " \u{2502} Get-ChildItem \\\\DOCK\\dev -Recurse -Include *.ahk\n",
            " \u{2502} PowerShell can load code while reading `#requires`, so Claude Code did not let it read\n",
            "\n",
            " Do you want to proceed?\n",
            " \u{276f} 1. Yes\n",
            "   2. No\n",
            "\n",
            " Esc to cancel \u{b7} Tab to amend\n",
        );
        let d = Pane::new(pane).dialog().expect("a modal is up");
        assert_eq!(d.options, ["Yes", "No"]);
        assert_eq!(d.selected, 0);
        assert_eq!(d.title, "PowerShell command");
        assert_eq!(
            d.context,
            [
                "Find keymap.ahk on the dock dev share",
                "Get-ChildItem \\\\DOCK\\dev -Recurse -Include *.ahk",
                "PowerShell can load code while reading `#requires`, so Claude Code did not let it read",
            ]
        );
        // The working footer is not a modal's
        assert_eq!(Pane::new(" \u{276f} \u{a0}\n esc to interrupt \u{b7} ctrl+t to hide").dialog(), None);
    }

    /// The read block's screen names no folder in its title, so the command and what it is for
    /// come with it (a real screen, 2026-12-06; the conversation above the modal's rule is left out).
    #[test]
    fn a_read_block_screen_carries_its_command_and_purpose() {
        let pane = concat!(
            "\u{25cf} Downloading the PDFs into my scratchpad to read them.\n",
            "\n",
            "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n",
            " Bash command\n",
            " Download the before and after PDFs to read them\n",
            "\n",
            "\u{254c}\u{254c}\u{254c}\u{254c}\u{254c}\u{254c}\n",
            " \u{2502} d=/tmp/claude-1000/s/1/scratchpad/w424pdf; mkdir -p $d; cd $d\n",
            " \u{2502} curl -s -o wide.pdf 'https://uploads.example/a?sig=x'\n",
            " \u{2502} file *.pdf; ls -la\n",
            "\u{254c}\u{254c}\u{254c}\u{254c}\u{254c}\u{254c}\n",
            "\n",
            " \u{2502} file names a path that is computed at run time, which cannot be checked against the read block (permissions.blockReadsOutsideWorkingDirectories)\n",
            "\n",
            " Do you want to proceed?\n",
            " \u{276f} 1. Yes\n",
            "   2. No\n",
            "\n",
            " Esc to cancel \u{b7} Tab to amend \u{b7} ctrl+x r to report unwanted prompt\n",
        );
        let d = Pane::new(pane).dialog().expect("a modal is up");
        assert!(d.title.starts_with("file names a path that is computed at run time"), "{}", d.title);
        assert_eq!(
            d.context,
            [
                "Bash command",
                "Download the before and after PDFs to read them",
                "d=/tmp/claude-1000/s/1/scratchpad/w424pdf; mkdir -p $d; cd $d curl -s -o wide.pdf 'https://uploads.example/a?sig=x' file *.pdf; ls -la",
            ]
        );
    }

    /// A read block's screen that asks no question: a `?` in the conversation above its rule (a
    /// link's query in a message) is not its title (seen on a real screen, 2026-12-06).
    #[test]
    fn a_question_above_the_modal_rule_is_not_its_title() {
        let pane = concat!(
            "\u{276f} see https://example.slack.com/archives/C1/p1?thread_ts=1 and run it again\n",
            "\n",
            "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n",
            " Bash command\n",
            "\n",
            "   d=/mnt/dev/agentgw; head -3 $d/README.md\n",
            "   Read the first 3 lines of the README\n",
            "\n",
            " Reads outside the working directories are blocked (permissions.blockReadsOutsideWorkingDirectories).\n",
            "\n",
            " \u{276f} 1. Yes\n",
            "   2. No\n",
            "\n",
            " Esc to cancel \u{b7} Tab to amend \u{b7} ctrl+x r to report unwanted prompt\n",
        );
        let d = Pane::new(pane).dialog().expect("a modal is up");
        assert!(d.title.starts_with("Reads outside the working directories are blocked"), "{}", d.title);
        assert!(d.context.iter().all(|c| !c.contains("thread_ts")), "{:?}", d.context);
        assert!(d.context.iter().all(|c| !c.contains("Reads outside")), "{:?}", d.context);
        assert!(d.context.iter().any(|c| c.contains("head -3 $d/README.md")), "{:?}", d.context);
    }

    /// The read block's note, wrapped over two lines, is the title whole and not shown twice
    /// (the real post, 2026-12-06: "… Add the directory with /add-dir, or remove", then the whole line again).
    #[test]
    fn a_wrapped_read_block_note_is_one_title() {
        let pane = concat!(
            "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n",
            " Bash command\n",
            "\n",
            "   g=/etc/lsb-release; head -1 $g\n",
            "   Check the LSB name\n",
            "\n",
            " \u{2502} Reads outside the working directories are blocked (permissions.blockReadsOutsideWorkingDirectories). Add the directory with /add-dir, or remove\n",
            " \u{2502} that setting.\n",
            "\n",
            " \u{276f} 1. Yes\n",
            "   2. No\n",
            "\n",
            " Esc to cancel \u{b7} Tab to amend \u{b7} ctrl+x r to report unwanted prompt\n",
        );
        let d = Pane::new(pane).dialog().expect("a modal is up");
        assert!(d.title.ends_with("or remove that setting."), "{}", d.title);
        assert_eq!(d.context, ["Bash command", "g=/etc/lsb-release; head -1 $g", "Check the LSB name"]);
    }

    /// The same, on the screen as it was captured (boxed lines, the question under the warning).
    #[test]
    fn a_question_mark_above_the_modal_is_not_its_title_on_the_captured_screen() {
        let pane = concat!(
            "  <https://example.slack.com/archives/C1/p1?thread_ts=1.2&cid=C1> about the buttons\n",
            "  One more time, please: run this one line.\n",
            "\n",
            "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n",
            " Bash command\n",
            " \u{2502} Test: read the first 3 lines of the README via a path in a variable\n",
            "\n",
            "\u{254c}\u{254c}\u{254c}\u{254c}\u{254c}\u{254c}\n",
            " d=/mnt/dev/agentgw; head -3 $d/README.md\n",
            "\u{254c}\u{254c}\u{254c}\u{254c}\u{254c}\u{254c}\n",
            "\n",
            " \u{2502} Reads outside the working directories are blocked (permissions.blockReadsOutsideWorkingDirectories). Add the directory with /add-dir, or remove\n",
            " \u{2502} that setting.\n",
            "\n",
            " Do you want to proceed?\n",
            " \u{276f} 1. Yes\n",
            "   2. No\n",
            "\n",
            " Esc to cancel \u{b7} Tab to amend \u{b7} ctrl+x r to report unwanted prompt\n",
        );
        let d = Pane::new(pane).dialog().expect("a modal is up");
        assert!(d.title.starts_with("Reads outside the working directories"), "{}", d.title);
        assert!(!d.title.contains("thread_ts"), "{}", d.title);
        assert!(d.context.iter().any(|l| l == "d=/mnt/dev/agentgw; head -3 $d/README.md"), "{:?}", d.context);
    }

    /// Why the reading refuses an empty row: under a modal the input box keeps its own
    /// `\u{276f}`, and taking that for a choice would send Enter into the box.
    #[test]
    fn dialog_does_not_take_a_bare_input_box_for_a_choice() {
        let pane = " \u{276f} \u{a0}\n\n Enter to confirm \u{b7} Esc to cancel";
        assert_eq!(Pane::new(pane).dialog(), None);
        assert_eq!(Pane::new("nothing is up here").dialog(), None);
    }

    #[test]
    fn the_trust_dialog_says_which_answer_is_selected() {
        assert_eq!(Pane::new(TRUST_PANE).trust_selected_is_yes(), Some(true));
        assert_eq!(Pane::new(TRUST_PANE_NO_FIRST).trust_selected_is_yes(), Some(false));
        assert_eq!(Pane::new(TRUST_PANE_YES_SECOND).trust_selected_is_yes(), Some(true));
        assert_eq!(Pane::new("no dialog here").trust_selected_is_yes(), None);
    }

    /// Sign-in screen (noted as real output from Claude Code v2.1.207).
    pub(crate) const LOGIN_PANE: &str = " Claude Code can be used with your Claude subscription\u{2026}\n \
Select login method:\n \u{276f} 1. Claude account with subscription \u{b7} Pro, Max, Team, or Enterprise\n \
  2. Anthropic Console account \u{b7} API usage billing";

    /// Captured on a Windows machine through psmux, 2026-11-14 (Claude Code 2.1.325)
    #[test]
    fn spawn_screen_reads_the_browser_tools_prompt() {
        let pane = "\u{2500}\u{2500}\u{2500}\n  Claude in Chrome extension detected\n  Claude will use your Chrome \
                    browser by default — navigating sites, filling forms, and capturing screenshots in your existing session.\n\
                    \n  \u{276f} No, keep browser tools off\n    Yes, use my browser\n\n  Enter to confirm · Esc to keep browser tools off\n";
        assert_eq!(Pane::new(pane).spawn_screen(), SpawnScreen::BrowserTools);
        // A sentence that mentions it in passing is not the prompt
        assert_eq!(
            Pane::new("● I read about the Claude in Chrome extension detected message.").spawn_screen(),
            SpawnScreen::None_
        );
    }

    /// Captured with a throwaway `CLAUDE_CONFIG_DIR` whose `hasCompletedOnboarding` was `false`
    /// (Claude Code 2.1.336, 2026-12-04).
    pub const THEME_PANE: &str = " Let's get started.\n\n Choose the text style that looks best with your terminal\n \
                              To change this later, run /theme\n\n     Auto (match terminal)\n \u{276f} \u{2714} Dark mode\n     \
                              Light mode\n     Dark mode (colorblind-friendly)\n";
    pub const SECURITY_NOTES_PANE: &str = " Security notes:\n 1. Claude can make mistakes.\n    You're responsible for \
                                       Claude's actions and should always\n\n Press Enter to continue\n";

    #[test]
    fn spawn_screen_reads_the_first_run_screens() {
        assert_eq!(Pane::new(THEME_PANE).spawn_screen(), SpawnScreen::Onboarding);
        assert_eq!(Pane::new(SECURITY_NOTES_PANE).spawn_screen(), SpawnScreen::Onboarding);
        // A reply that mentions them in passing is not the screen
        assert_eq!(
            Pane::new("\u{25cf} To change this later, run /theme — or set it in settings.").spawn_screen(),
            SpawnScreen::None_
        );
        assert_eq!(Pane::new("\u{25cf} The security notes: read them first.").spawn_screen(), SpawnScreen::None_);
    }

    #[test]
    fn spawn_screen_reads_the_real_trust_dialog() {
        assert_eq!(Pane::new(TRUST_PANE).spawn_screen(), SpawnScreen::Trust);
    }

    #[test]
    fn spawn_screen_reads_the_real_login_screen() {
        assert_eq!(
            Pane::new(LOGIN_PANE).spawn_screen(),
            SpawnScreen::LoginRequired
        );
    }

    #[test]
    fn spawn_screen_reads_the_limit_modal_with_its_frame() {
        // How the real screen was drawn, as recorded by the earlier implementation (one line in a frame)
        assert_eq!(
            Pane::new("\u{2502} You've hit your session limit").spawn_screen(),
            SpawnScreen::UsageLimited
        );
        // Numbered option
        assert_eq!(
            Pane::new("\u{276f} 1. Stop and wait for the limit to reset").spawn_screen(),
            SpawnScreen::UsageLimited
        );
        assert_eq!(
            Pane::new("  Claude Code weekly limit reached").spawn_screen(),
            SpawnScreen::UsageLimited
        );
    }

    #[test]
    fn an_account_refusal_wins_over_the_ordinary_prompts() {
        // Order matters: sign-in / limit are not dismissed by answering like trust/confirm.
        // Enter won't clear them, so give up before pressing it
        let mixed = format!("{LOGIN_PANE}\n \u{276f} 1. Yes, I trust this folder");
        assert_eq!(Pane::new(&mixed).spawn_screen(), SpawnScreen::LoginRequired);
        assert_eq!(
            Pane::new("\u{2502} You've hit your session limit\nlocal development").spawn_screen(),
            SpawnScreen::UsageLimited
        );
    }

    #[test]
    fn the_words_inside_a_line_of_content_are_not_a_screen() {
        // An agent's screen showing its own source or grep output. Pressing Enter here would send
        // whatever is in the input box. The line-start anchor is the only safeguard
        assert_eq!(
            Pane::new("  if paneText.includes('I trust this folder') return 'trust'")
                .spawn_screen(),
            SpawnScreen::None_
        );
        assert_eq!(
            Pane::new("grep -n \"you've hit your session limit\" bridge/command.ts").spawn_screen(),
            SpawnScreen::None_
        );
        assert_eq!(
            Pane::new("  * the screen prints Select login method: as its own line").spawn_screen(),
            SpawnScreen::None_
        );
    }

    #[test]
    fn an_ordinary_booting_pane_is_not_a_screen() {
        // A false positive can stall the fleet. When in doubt, None_
        assert_eq!(Pane::new("").spawn_screen(), SpawnScreen::None_);
        assert_eq!(
            Pane::new("still booting\u{2026}").spawn_screen(),
            SpawnScreen::None_
        );
        assert_eq!(Pane::new("\u{276f} ").spawn_screen(), SpawnScreen::None_);
    }
}
