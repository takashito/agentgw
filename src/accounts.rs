//! The Claude Code accounts a machine signs in to: one Claude Code config folder per account, in
//! the state directory, named `.claude-<Owner's Slack ID>-<name>`.
//!
//! `login <name>` makes one and signs it in; `account <name>` picks the one a channel's new
//! conversations start with. What is not the sign-in is shared with the ordinary config folder
//! (`CLAUDE_CONFIG_DIR`, else `~/.claude`) through links: settings, skills, plugins, hooks, memory
//! and the conversation records. So an agent behaves the same whichever account it runs on, and a
//! conversation started on one account can be resumed on another.
//!
//! `default` is the account a channel uses when it picked none. **Until `login` has signed it in,
//! agents keep the sign-in they had before** (the inherited config folder), so installing this
//! changes nothing until the Owner acts.

use std::path::{Path, PathBuf};

/// The account a channel uses when it picked none.
pub const DEFAULT: &str = "default";

/// Written into an account's folder once `login` signed it in. On macOS the sign-in itself is in
/// the Keychain, so the folder has nothing else to show it.
const SIGNED_IN_MARK: &str = ".agentgw-signed-in";
/// In a folder `login` made and no sign-in has finished in yet. A folder without it that holds no
/// sign-in had one before: that one is signed out, not missing.
const NEVER_SIGNED_IN_MARK: &str = ".agentgw-never-signed-in";

/// Folders shared with the ordinary config folder. Made in the ordinary folder when missing, so
/// a conversation record or task list written on one account is where every other account looks.
const SHARED_DIRS: &[&str] = &["projects", "tasks", "file-history", "paste-cache", "skills", "plugins", "hooks", "agents", "commands", "todos"];
/// Folders linked only when the ordinary folder has them (made by the person, not by Claude Code
/// on first use).
const OPTIONAL_DIRS: &[&str] = &["skills", "plugins", "hooks", "agents", "commands", "todos"];
/// Files shared with the ordinary config folder, linked when it has them.
const SHARED_FILES: &[&str] = &["CLAUDE.md", "settings.json", "settings.local.json", "history.jsonl"];

/// Where the gateway (or a Bridge on its own) keeps when a conversation started on another
/// account is copied to the one signed in now without asking (`account-change`), and what the Owner
/// allowed: `{"mode": "ask-once", "allowed": {<channel>: {<account copied to>: <when>}}}`.
pub const COPY_FILE: &str = "account-copy.json";

/// When to copy a conversation started on another account to the one signed in now and continue,
/// without asking (Claude Code asks before it copies). The names are what the Owner types.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CopyMode {
    /// Ask once for each channel and account copied to; once the Owner allowed it, the channel's
    /// other conversations going to the same account are copied without asking (the default)
    #[default]
    AskOnce,
    /// Ask every time
    AskEvery,
    /// Never ask
    AskNever,
}

impl CopyMode {
    pub const ALL: [CopyMode; 3] = [Self::AskOnce, Self::AskEvery, Self::AskNever];

    /// The value as typed (`ask-once`), `None` for anything else.
    pub fn parse(v: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.as_str().eq_ignore_ascii_case(v.trim()))
    }

    /// The value written down; anything else (or nothing) is the default.
    pub fn of(v: Option<&str>) -> Self {
        v.and_then(Self::parse).unwrap_or_default()
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::AskOnce => "ask-once",
            Self::AskEvery => "ask-every",
            Self::AskNever => "ask-never",
        }
    }

    /// Whether a conversation in `channel` is copied to `target` without asking, given what the
    /// Owner allowed (channel → accounts copied to).
    pub fn copies_without_asking(
        self,
        channel: &str,
        target: Option<&str>,
        allowed: &std::collections::HashMap<String, std::collections::HashSet<String>>,
    ) -> bool {
        match self {
            Self::AskNever => true,
            Self::AskEvery => false,
            Self::AskOnce => target.is_some_and(|t| allowed.get(channel).is_some_and(|a| a.contains(t))),
        }
    }
}

/// What the Owner allowed, read from [`COPY_FILE`]'s `allowed`: channel → accounts copied to.
pub fn copy_allowed(v: &serde_json::Value) -> std::collections::HashMap<String, std::collections::HashSet<String>> {
    v.as_object()
        .map(|o| {
            o.iter()
                .map(|(c, a)| (c.clone(), a.as_object().map(|a| a.keys().cloned().collect()).unwrap_or_default()))
                .collect()
        })
        .unwrap_or_default()
}

/// Whether `name` can name an account: lowercase ASCII letters, digits and `-`, 1 to 32 long, not
/// starting or ending with `-` (it becomes part of a folder name).
pub fn valid_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-')
}

/// Whether this machine keeps accounts apart without checking first. On macOS Claude Code keeps
/// the sign-in in the Keychain, so `login <name>` first checks that a separate config folder gets a
/// Keychain item of its own (an empty folder reads as signed out), and the bare `login` stays the
/// ordinary folder's sign-in (the one the Owner's own `claude` uses).
pub fn separate_sign_ins() -> bool {
    !cfg!(target_os = "macos") || std::env::var("AGENTGW_MAC_ACCOUNTS").is_ok_and(|v| v == "on")
}

/// The folder of account `name`.
pub fn folder(state: &Path, owner: &str, name: &str) -> PathBuf {
    state.join(format!(".claude-{owner}-{name}"))
}

/// The config folder agents used before accounts: `CLAUDE_CONFIG_DIR`, else `~/.claude`.
pub fn inherited() -> PathBuf {
    match std::env::var("CLAUDE_CONFIG_DIR").ok().filter(|d| !d.is_empty()) {
        Some(d) => PathBuf::from(d),
        None => PathBuf::from(crate::state_dir::home_env().unwrap_or_default()).join(".claude"),
    }
}

/// Where Claude Code keeps the rest of its settings for config folder `dir`: `<dir>/.claude.json`
/// for a folder given in `CLAUDE_CONFIG_DIR`, and `~/.claude.json` for the plain `~/.claude`.
pub fn settings_file(dir: Option<&Path>) -> PathBuf {
    match dir {
        Some(d) => d.join(".claude.json"),
        None => match std::env::var("CLAUDE_CONFIG_DIR").ok().filter(|d| !d.is_empty()) {
            Some(d) => PathBuf::from(d).join(".claude.json"),
            None => PathBuf::from(crate::state_dir::home_env().unwrap_or_default()).join(".claude.json"),
        },
    }
}

/// The accounts made on this machine, `default` first, then by name.
pub fn names(state: &Path, owner: &str) -> Vec<String> {
    if owner.is_empty() {
        return Vec::new();
    }
    let prefix = format!(".claude-{owner}-");
    let mut out: Vec<String> = std::fs::read_dir(state)
        .map(|d| {
            d.flatten()
                .filter(|e| e.path().is_dir())
                .filter_map(|e| e.file_name().to_str()?.strip_prefix(&prefix).map(str::to_string))
                .filter(|n| valid_name(n))
                .collect()
        })
        .unwrap_or_default();
    out.sort_by(|a, b| (a != DEFAULT, a).cmp(&(b != DEFAULT, b)));
    out
}

/// Whether the folder holds a sign-in: Claude Code's credentials file (Linux, Windows) or the mark
/// `login` leaves (macOS, where the credentials are in the Keychain).
pub fn holds_sign_in(dir: &Path) -> bool {
    dir.join(".credentials.json").is_file() || dir.join(SIGNED_IN_MARK).is_file()
}

/// Leaves the mark that `login` signed this folder in.
pub fn mark_signed_in(dir: &Path) {
    let _ = std::fs::write(dir.join(SIGNED_IN_MARK), crate::clock::iso8601(crate::clock::now_ms()));
    was_signed_in(dir);
}

/// Remembers that this folder held a sign-in once, so that losing it later reads as signed out.
pub fn was_signed_in(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(NEVER_SIGNED_IN_MARK));
}

/// Takes the mark away again (`logout <name>`).
pub fn unmark_signed_in(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(SIGNED_IN_MARK));
}

/// Marks the folders an older agentgw left behind when a first `login` failed before Claude Code ever
/// ran in them. Claude Code writes `.claude.json` when it starts, so a sign-in leaves it, and signing
/// out does not take it away: without it, no sign-in can have been there. A folder that has it may
/// have been signed in once, so it goes on counting as signed out. Returns the accounts marked.
pub fn mark_never_signed_in(state: &Path, owner: &str) -> Vec<String> {
    let untouched = |n: &String| {
        let dir = folder(state, owner, n);
        !holds_sign_in(&dir)
            && !dir.join(".claude.json").exists()
            && !dir.join(NEVER_SIGNED_IN_MARK).exists()
            && std::fs::write(dir.join(NEVER_SIGNED_IN_MARK), "").is_ok()
    };
    names(state, owner).into_iter().filter(untouched).collect()
}

/// What a new conversation of a channel set to `name` starts with on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    /// That account's folder, signed in.
    Folder(PathBuf),
    /// `default` before `login` ever signed it in: the config folder agents always had (no
    /// `CLAUDE_CONFIG_DIR` is set for it).
    Inherited,
    /// The channel picked an account this machine does not have (a Lead's choice reaching a repo
    /// channel on another machine), or one whose first `login` was never finished. It runs on
    /// `default`, and the thread is told once.
    Missing,
    /// The account is here but signed out. **It does not run** — accounts are kept apart on
    /// purpose (one per company), so running it on another account silently is the wrong answer.
    SignedOut,
}

/// Decides [`Choice`] for a channel set to `name`. `signed_out` is what the sign-in watch last saw
/// for the accounts it checks (a credentials file can still be there after its sign-in expired).
pub fn choose(state: &Path, owner: &str, name: &str, signed_out: &dyn Fn(&str) -> bool) -> Choice {
    if owner.is_empty() {
        return Choice::Inherited;
    }
    let dir = folder(state, owner, name);
    // `default` falls back to the old sign-in **only until `login` signed it in once**. Expired after
    // that, it stops like any other account: falling back would run it silently as whoever the old
    // folder is signed in as (on one machine a different Claude account altogether)
    if name == DEFAULT && !holds_sign_in(&dir) {
        return Choice::Inherited;
    }
    if !dir.is_dir() || (!holds_sign_in(&dir) && dir.join(NEVER_SIGNED_IN_MARK).is_file()) {
        return Choice::Missing;
    }
    if !holds_sign_in(&dir) || signed_out(name) {
        return Choice::SignedOut;
    }
    Choice::Folder(dir)
}

/// The config folder a conversation on `name` runs with, falling back the way [`Choice`] says: a
/// missing account runs on `default`. `None` = the inherited one. `Err` names the account that is
/// signed out (`default` itself, when a missing account fell back to a signed-out `default`).
pub fn config_dir(state: &Path, owner: &str, name: &str, signed_out: &dyn Fn(&str) -> bool) -> Result<Option<PathBuf>, String> {
    match choose(state, owner, name, signed_out) {
        Choice::Folder(d) => Ok(Some(d)),
        Choice::Inherited => Ok(None),
        Choice::Missing => match choose(state, owner, DEFAULT, signed_out) {
            Choice::Folder(d) => Ok(Some(d)),
            Choice::SignedOut => Err(DEFAULT.to_string()),
            _ => Ok(None),
        },
        Choice::SignedOut => Err(name.to_string()),
    }
}

/// Makes account `name`'s folder (if needed) and links the shared parts of `base` into it. Safe to
/// call again: what is in place is left alone. Returns the folder.
pub fn prepare(state: &Path, owner: &str, name: &str, base: &Path) -> Result<PathBuf, String> {
    if owner.is_empty() {
        return Err("no Owner yet".into());
    }
    if !valid_name(name) {
        return Err(format!("not an account name: {name}"));
    }
    let dir = folder(state, owner, name);
    let new = !dir.is_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if new {
        let _ = std::fs::write(dir.join(NEVER_SIGNED_IN_MARK), "");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    link_shared(&dir, base)?;
    Ok(dir)
}

/// Links (or, where a file link cannot be made, copies) the shared parts of `base` into `dir`.
pub fn link_shared(dir: &Path, base: &Path) -> Result<(), String> {
    for name in SHARED_DIRS {
        let (from, to) = (base.join(name), dir.join(name));
        if !from.is_dir() {
            if OPTIONAL_DIRS.contains(name) {
                continue;
            }
            std::fs::create_dir_all(&from).map_err(|e| format!("{}: {e}", from.display()))?;
        }
        if to.symlink_metadata().is_ok() {
            continue;
        }
        link_dir(&from, &to).map_err(|e| format!("{} -> {}: {e}", to.display(), from.display()))?;
    }
    for name in SHARED_FILES {
        let (from, to) = (base.join(name), dir.join(name));
        if !from.is_file() {
            continue;
        }
        match to.symlink_metadata() {
            // A link (ours) is in place
            Ok(m) if m.file_type().is_symlink() => continue,
            // A copy (where links cannot be made): bring it up to date
            Ok(_) => {
                let _ = std::fs::copy(&from, &to);
            }
            Err(_) => {
                if link_file(&from, &to).is_err() {
                    std::fs::copy(&from, &to).map_err(|e| format!("{}: {e}", to.display()))?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn link_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(from, to)
}

#[cfg(unix)]
fn link_file(from: &Path, to: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(from, to)
}

/// A junction: unlike a symbolic link it needs no administrator (measured on a Windows machine
/// 2026-12-06: with the administrator rights taken away, a file symbolic link was refused and a
/// junction was made).
#[cfg(windows)]
fn link_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    let out = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(to)
        .arg(from)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()?;
    if out.status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(String::from_utf8_lossy(&out.stderr).trim().to_string()))
    }
}

#[cfg(windows)]
fn link_file(from: &Path, to: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_file(from, to)
}

/// Brings the account's `.claude.json` the user's own MCP servers from the inherited one. Claude
/// Code reads `mcpServers` from the `.claude.json` of the config folder it runs with, so an
/// account folder would otherwise start with none of them. Only that key is copied: the sign-in
/// and the account's own state stay the account's. Returns whether it wrote.
pub fn sync_mcp_servers(dir: &Path) -> Result<bool, String> {
    let from = settings_file(None);
    let to = dir.join(".claude.json");
    if from == to {
        return Ok(false);
    }
    let read = |p: &Path| -> serde_json::Value {
        std::fs::read_to_string(p).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(serde_json::json!({}))
    };
    let servers = read(&from)["mcpServers"].clone();
    let mut config = read(&to);
    if config["mcpServers"] == servers || (servers.is_null() && config.get("mcpServers").is_none()) {
        return Ok(false);
    }
    let Some(root) = config.as_object_mut() else { return Ok(false) };
    if servers.is_null() {
        root.remove("mcpServers");
    } else {
        root.insert("mcpServers".into(), servers);
    }
    write_private(&to, &config)?;
    Ok(true)
}

/// Writes `value` to `path` through a sibling and a rename, private to the user.
pub fn write_private(path: &Path, value: &serde_json::Value) -> Result<(), String> {
    let tmp = path.with_extension("json.agentgw-tmp");
    let body = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, body).map_err(|e| format!("{}: {e}", tmp.display()))?;
    match std::fs::metadata(path) {
        Ok(meta) => {
            let _ = std::fs::set_permissions(&tmp, meta.permissions());
        }
        Err(_) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
            }
        }
    }
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Gets account `name`'s folder ready for an agent to start in: the shared parts linked (copies
/// brought up to date) and the MCP servers copied over. Failing here does not stop the start.
pub fn refresh(dir: &Path) -> Vec<String> {
    let mut problems = Vec::new();
    if let Err(e) = link_shared(dir, &inherited()) {
        problems.push(e);
    }
    if let Err(e) = sync_mcp_servers(dir) {
        problems.push(e);
    }
    problems
}

#[cfg(test)]
mod tests {

    #[test]
    fn the_copy_setting_reads_its_three_values_and_keeps_allowed_accounts_apart() {
        use std::collections::{HashMap, HashSet};
        assert_eq!(CopyMode::of(None), CopyMode::AskOnce);
        assert_eq!(CopyMode::of(Some("ask-never")), CopyMode::AskNever);
        assert_eq!(CopyMode::of(Some("nonsense")), CopyMode::AskOnce);
        let allowed: HashMap<String, HashSet<String>> = [("C1".to_string(), ["a@x".to_string()].into())].into();
        assert!(CopyMode::AskOnce.copies_without_asking("C1", Some("a@x"), &allowed));
        assert!(!CopyMode::AskOnce.copies_without_asking("C1", Some("b@y"), &allowed), "another account is asked again");
        assert!(!CopyMode::AskOnce.copies_without_asking("C2", Some("a@x"), &allowed), "another channel is asked again");
        assert!(!CopyMode::AskOnce.copies_without_asking("C1", None, &allowed));
        assert!(!CopyMode::AskEvery.copies_without_asking("C1", Some("a@x"), &allowed));
        assert!(CopyMode::AskNever.copies_without_asking("C9", None, &allowed));
    }

    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("agentgw-accounts-{tag}-{}-{}", std::process::id(), crate::clock::now_ms()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn names_take_lowercase_letters_digits_and_dashes() {
        for ok in ["default", "acc-jp", "a", "eu2"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in ["", "3DM", "jp_eu", "-jp", "jp-", "a/b", "..", "日本", &"a".repeat(33)] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn the_folder_carries_the_owner_and_the_name() {
        assert_eq!(folder(Path::new("/s"), "U1", "acc-jp"), PathBuf::from("/s/.claude-U1-acc-jp"));
    }

    #[test]
    fn listing_puts_default_first_and_skips_other_owners() {
        let s = temp("list");
        for d in [".claude-U1-zz", ".claude-U1-default", ".claude-U1-acc-jp", ".claude-U2-other", "logs"] {
            std::fs::create_dir_all(s.join(d)).unwrap();
        }
        assert_eq!(names(&s, "U1"), vec!["default", "acc-jp", "zz"]);
        assert!(names(&s, "").is_empty());
    }

    #[test]
    fn default_before_login_keeps_the_old_sign_in() {
        let s = temp("default");
        let none = |_: &str| false;
        assert_eq!(choose(&s, "U1", DEFAULT, &none), Choice::Inherited);
        let d = prepare(&s, "U1", DEFAULT, &temp("base-d")).unwrap();
        assert_eq!(choose(&s, "U1", DEFAULT, &none), Choice::Inherited, "made but not signed in");
        mark_signed_in(&d);
        assert_eq!(choose(&s, "U1", DEFAULT, &none), Choice::Folder(d.clone()));
        assert_eq!(
            choose(&s, "U1", DEFAULT, &|n| n == DEFAULT),
            Choice::SignedOut,
            "signed in once, then expired: stops, never back to the old sign-in"
        );
        assert_eq!(config_dir(&s, "U1", DEFAULT, &|n| n == DEFAULT), Err(DEFAULT.to_string()));
        assert_eq!(config_dir(&s, "U1", "acc-jp", &|n| n == DEFAULT), Err(DEFAULT.to_string()), "a missing account falls back to default, which is signed out");
    }

    #[test]
    fn a_missing_account_runs_on_default_and_a_signed_out_one_does_not_run() {
        let s = temp("choose");
        let none = |_: &str| false;
        assert_eq!(choose(&s, "U1", "acc-jp", &none), Choice::Missing);
        assert_eq!(config_dir(&s, "U1", "acc-jp", &none), Ok(None), "missing -> default -> inherited");
        let jp = prepare(&s, "U1", "acc-jp", &temp("base-c")).unwrap();
        assert_eq!(choose(&s, "U1", "acc-jp", &none), Choice::Missing, "its first sign-in never finished");
        assert_eq!(config_dir(&s, "U1", "acc-jp", &none), Ok(None));
        mark_signed_in(&jp);
        unmark_signed_in(&jp);
        assert_eq!(choose(&s, "U1", "acc-jp", &none), Choice::SignedOut, "it was signed in once");
        prepare(&s, "U1", "acc-jp", &temp("base-c2")).unwrap();
        assert_eq!(config_dir(&s, "U1", "acc-jp", &none), Err("acc-jp".to_string()), "a new `login` left open does not change that");
        std::fs::write(jp.join(".credentials.json"), "{}").unwrap();
        assert_eq!(config_dir(&s, "U1", "acc-jp", &none), Ok(Some(jp.clone())));
        assert_eq!(config_dir(&s, "U1", "acc-jp", &|n| n == "acc-jp"), Err("acc-jp".to_string()), "the watch saw it expire");
    }

    #[test]
    fn a_folder_claude_code_never_ran_in_was_never_signed_in() {
        let s = temp("never");
        let none = |_: &str| false;
        for (name, file) in [("failed", None), ("expired", Some(".claude.json")), ("in", Some(".credentials.json"))] {
            let d = folder(&s, "U1", name);
            std::fs::create_dir_all(&d).unwrap();
            if let Some(f) = file {
                std::fs::write(d.join(f), "{}").unwrap();
            }
        }
        assert_eq!(choose(&s, "U1", "failed", &none), Choice::SignedOut);
        assert_eq!(mark_never_signed_in(&s, "U1"), ["failed"]);
        assert_eq!(choose(&s, "U1", "failed", &none), Choice::Missing);
        assert_eq!(choose(&s, "U1", "expired", &none), Choice::SignedOut);
        assert_eq!(choose(&s, "U1", "in", &none), Choice::Folder(folder(&s, "U1", "in")));
        assert!(mark_never_signed_in(&s, "U1").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn prepare_links_the_shared_parts_and_is_safe_to_repeat() {
        let (s, base) = (temp("prep"), temp("base"));
        std::fs::write(base.join("settings.json"), "{}").unwrap();
        std::fs::create_dir_all(base.join("skills")).unwrap();
        let d = prepare(&s, "U1", "eu", &base).unwrap();
        for name in ["projects", "tasks", "skills", "settings.json"] {
            let link = std::fs::read_link(d.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(link, base.join(name));
        }
        assert!(base.join("projects").is_dir(), "made in the ordinary folder so every account shares it");
        assert!(d.join("hooks").symlink_metadata().is_err(), "not linked when the ordinary folder has none");
        assert!(!d.join("CLAUDE.md").exists());
        prepare(&s, "U1", "eu", &base).unwrap();
        assert!(prepare(&s, "U1", "Bad", &base).is_err());
        assert!(prepare(&s, "", "eu", &base).is_err());
    }
}
