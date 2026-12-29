//! The Home's third screen: files kept elsewhere (a cloud folder, say), folder by folder, each a link.
//!
//! agentgw does not know the place. A program of the Owner's own ([`SETTING`]) reads it and prints
//! `{"folders": [{"name": "reports", "files": [{"name": "a.html", "url": "https://…", "modified": "2026-12-29T06:00:00Z"}]}]}`.
//! Without the setting there is no such screen, nor its button. What was read last is kept ([`FILE`]) and
//! stays on the page when the program fails; [`SIGN_IN`] as its exit code says that only a sign-in helps.
//!
//! The names and links are the Owner's: they go to the Owner's Home and to that file, and not to the log.

use super::*;

/// The program that lists the files, by its whole path.
pub const SETTING: &str = "AGENTGW_HOME_FILES";
const FILE: &str = "home-files.json";
/// The program's exit code when it cannot read until somebody signs in again.
const SIGN_IN: i32 = 11;
/// How often the program is run by itself, and once it said [`SIGN_IN`].
const ROUND: u64 = 10 * 60_000;
const ROUND_SIGNED_OUT: u64 = 60 * 60_000;
/// How long a reading stays good for a press.
const FRESH: u64 = 60_000;
/// A program that reads several folders may wait for others at each.
const LONGEST_SECONDS: u64 = 600;
/// Files of each folder on the first page. The rest are on the folder's own.
const FEW: usize = 10;
/// The most the program may print.
const PRINTED_MAX: usize = 4 * 1024 * 1024;
/// The longest folder name kept: it goes on a button and into `private_metadata`, which Slack limits.
const NAME_MAX: usize = 100;

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Files {
    pub(super) folders: Vec<Folder>,
    /// When they were read (ms). 0 = never.
    #[serde(default)]
    pub(super) at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) trouble: Option<Trouble>,
}

/// Why the last reading failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Trouble {
    Failed,
    SignIn,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Folder {
    pub(super) name: String,
    #[serde(default)]
    pub(super) files: Vec<File>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct File {
    pub(super) name: String,
    pub(super) url: String,
    /// As the program says it, in RFC 3339.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) modified: Option<String>,
}

impl File {
    fn at(&self) -> Option<u64> {
        WallClock::parse_iso8601_ms(self.modified.as_deref()?)
    }

    /// Slack refuses the whole page over a link it cannot take.
    fn link(&self) -> Option<&str> {
        let web = self.url.starts_with("https://") || self.url.starts_with("http://");
        (web && self.url.len() <= 3_000 && !self.url.contains(char::is_whitespace)).then_some(&self.url)
    }
}

/// What the program printed, each folder's newest file first.
pub(super) fn folders_of(stdout: &str) -> Option<Vec<Folder>> {
    #[derive(serde::Deserialize)]
    struct Said {
        folders: Vec<Folder>,
    }
    let mut folders = serde_json::from_str::<Said>(stdout).ok()?.folders;
    for f in &mut folders {
        f.files.retain(|f| !f.name.trim().is_empty());
        f.files.sort_by(|a, b| b.at().cmp(&a.at()).then_with(|| b.name.cmp(&a.name)));
    }
    for f in &mut folders {
        f.name = crate::text::truncate_chars(f.name.trim(), NAME_MAX);
    }
    folders.retain(|f| !f.name.is_empty());
    Some(folders)
}

impl Scene<'_> {
    /// The folders with the files the filter leaves, those without any left out while there is one.
    fn folders(&self, s: &Shown) -> Vec<(&str, Vec<&File>)> {
        let find = s.find.as_deref().map(folded);
        let named = |f: &&File| find.as_ref().is_none_or(|w| folded(&f.name).contains(w));
        let all = self.files.iter().flat_map(|f| &f.folders);
        all.map(|f| (f.name.as_str(), f.files.iter().filter(named).collect::<Vec<_>>())).filter(|(_, f)| find.is_none() || !f.is_empty()).collect()
    }

    pub(super) fn files_found(&self, s: &Shown) -> usize {
        self.folders(s).iter().map(|(_, f)| f.len()).sum()
    }

    fn file(&self, f: &File) -> Value {
        let name = crate::text::truncate_chars(f.name.trim(), 200);
        let mut line = vec![match f.link() {
            Some(url) => json!({"type": "link", "url": url, "text": link_words(&name)}),
            None => words(name),
        }];
        if let Some(at) = f.at() {
            line.push(words(format!("\u{2002}{}", time_words(at, self.now))));
        }
        json!({"type": "rich_text_section", "elements": line})
    }

    pub(super) fn draw_files(&self, s: &Shown, out: &mut Vec<Value>) {
        let Some(files) = self.files else { return };
        if let Some(why) = files.trouble {
            let mut says = match why {
                Trouble::SignIn => crate::t!("⚠️ The files cannot be read because the sign-in has ended. Ask Claude to sign in again.", "⚠️ サインインが切れていて、新しい一覧を読めません。Claude にサインインのやり直しを頼んでください。"),
                Trouble::Failed => crate::t!("⚠️ The files could not be read. This is tried again every 10 minutes.", "⚠️ 新しい一覧を読めませんでした。10分ごとに読み直します。"),
            };
            if files.at != 0 {
                let when = time_words(files.at, self.now);
                says += &crate::t!(" These are from {when}.", "下は {when} の一覧です。");
            }
            out.push(context(says));
        }
        if files.at == 0 {
            if files.trouble.is_none() {
                out.push(context(crate::t!("Loading…", "読み込み中です。")));
            }
            return;
        }
        let folders = self.folders(s);
        let title = |name: &str, n: usize| header(crate::t!("📁 {name}: {n}", "📁 {name} {n}件"));
        let list = |files: &[&File]| json!({"type": "rich_text", "elements": [{"type": "rich_text_list", "style": "bullet", "indent": 0, "elements": files.iter().map(|f| self.file(f)).collect::<Vec<_>>()}]});
        let none = || context(crate::t!("None", "ありません"));
        // One folder's own page
        if let Some(name) = &s.group {
            out.push(actions(vec![button(crate::t!("← Back to Reports", "← Reports に戻る"), "files", "", false)]));
            let here = folders.iter().find(|(n, _)| n == name).map(|(_, f)| f.as_slice()).unwrap_or_default();
            out.push(title(name, here.len()));
            if here.is_empty() {
                out.push(none());
                return;
            }
            let from = if s.from < here.len() { s.from } else { 0 };
            let held = self.fitting(&here[from..], MANY, &mut BYTES_MAX.clone());
            out.push(list(&here[from..from + held]));
            out.extend(rest(here.len(), from, held));
            return;
        }
        if folders.is_empty() {
            out.push(none());
        }
        let mut bytes = BYTES_MAX;
        for (i, (name, files)) in folders.iter().enumerate() {
            // Three blocks for a folder, one for those left out and one for the machines that are away
            if out.len() + 5 > MAX_BLOCKS {
                let left = folders.len() - i;
                out.push(context(crate::t!("{left} more folders are not shown. Filter by a file's name to find it.", "ほかに {left} 個のフォルダがあります。中のファイルは、名前で絞り込むと出ます。")));
                break;
            }
            out.push(title(name, files.len()));
            if files.is_empty() {
                out.push(none());
                continue;
            }
            let held = self.fitting(files, FEW, &mut bytes);
            out.push(list(&files[..held]));
            if held < files.len() {
                let left = files.len() - held;
                out.push(actions(vec![button(crate::t!("{left} more →", "残り {left} 件 →"), "folder", *name, false)]));
            }
        }
    }

    /// How many of `files` go on the page: at most `limit`, as many as fit in `bytes`, always one.
    fn fitting(&self, files: &[&File], limit: usize, bytes: &mut usize) -> usize {
        let mut held = 0;
        for f in files.iter().take(limit) {
            let size = self.file(f).to_string().len();
            if held > 0 && size > *bytes {
                break;
            }
            *bytes = bytes.saturating_sub(size);
            held += 1;
        }
        held
    }
}

impl Fleet {
    fn files_program(&self) -> Option<String> {
        let v = crate::bridge::owner_todos::setting(&self.dir, SETTING)?.trim().to_string();
        (!v.is_empty()).then_some(v)
    }

    /// The files as last read. `None` = this gateway lists none.
    pub(super) fn files(&self) -> Option<Files> {
        self.files_program()?;
        let mut b = self.home.lock().unwrap_or_else(|e| e.into_inner());
        let kept = || std::fs::read_to_string(self.dir.join(FILE)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        Some(b.files.get_or_insert_with(kept).clone())
    }

    /// `user` has the files on their page: read them again, unless that was just done.
    pub(super) async fn look_at_files(&self, user: &str) {
        if self.owner().as_deref() == Some(user) {
            self.read_files(FRESH).await;
        }
    }

    /// Run the program, unless it runs already or was run less than `every` ms ago.
    async fn read_files(&self, every: u64) {
        let (Some(program), Some(before)) = (self.files_program(), self.files()) else { return };
        {
            let mut b = self.home.lock().unwrap_or_else(|e| e.into_inner());
            if b.files_busy || (b.files_tried != 0 && now_ms().saturating_sub(b.files_tried) < every) {
                return;
            }
            (b.files_busy, b.files_tried) = (true, now_ms());
        }
        let start = std::time::Instant::now();
        let ran = crate::bridge::check_run::run_up_to("", &[program], LONGEST_SECONDS, PRINTED_MAX).await;
        let read = (ran.exit_code == Some(0) && !ran.too_long).then(|| folders_of(&ran.stdout)).flatten();
        let took = start.elapsed().as_millis();
        let after = match read {
            Some(folders) => {
                let n: usize = folders.iter().map(|f| f.files.len()).sum();
                rlog("info", &format!("home: read {n} files in {} folders in {took} ms", folders.len()));
                Files { folders, at: now_ms(), trouble: None }
            }
            None => {
                // Not what the program wrote: names may be in it
                let why = match (&ran.start_error, ran.timed_out, ran.too_long, ran.exit_code) {
                    (Some(e), ..) => e.clone(),
                    (_, true, ..) => "it took too long".into(),
                    (_, _, true, _) => "it printed too much".into(),
                    (.., Some(0)) => "what it printed is not a list of folders".into(),
                    (.., code) => format!("exit code {code:?}"),
                };
                rlog("warn", &format!("home: the files could not be read in {took} ms: {why}"));
                let trouble = if ran.exit_code == Some(SIGN_IN) { Trouble::SignIn } else { Trouble::Failed };
                Files { trouble: Some(trouble), ..before.clone() }
            }
        };
        if let Ok(text) = serde_json::to_string(&after)
            && let Err(e) = crate::state_dir::write_atomic_mode(&self.dir.join(FILE), &text, Some(0o600))
        {
            rlog("error", &format!("home: {FILE} save failed: {e}"));
        }
        let mut b = self.home.lock().unwrap_or_else(|e| e.into_inner());
        b.files_busy = false;
        b.files = Some(after);
        b.moved.notify_one();
    }

    /// Keep the files as they are now, with nobody looking.
    pub async fn drive_files(self: Arc<Self>) {
        loop {
            let signed_out = self.files().is_some_and(|f| f.trouble == Some(Trouble::SignIn));
            self.read_files(if signed_out { ROUND_SIGNED_OUT } else { ROUND }).await;
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        }
    }
}

#[cfg(test)]
mod tests;
