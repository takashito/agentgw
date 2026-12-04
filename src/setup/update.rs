//! `update`: fetch a release of agentgw and put it where the running binary is.
//!
//! **The gateway and every machine use the same steps**, so one path is tested and one path runs:
//! download next to the running binary → compare with the release's `.sha256` → (macOS) sign →
//! ask the new file its `--version` → keep the old one as `agentgw.prev` → rename into place.
//! **Until the rename, the running binary is not touched** — any failure before it leaves the
//! machine exactly as it was.
//!
//! Replacing the file does not restart anything. The caller asks for the same graceful restart
//! `restart` uses (agents keep running), and the service manager starts the new file.

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// How long a machine may take to come back on the new version before the rollout moves on.
pub const COME_BACK_MS: u64 = 5 * 60 * 1000;

/// `0.56.0` and `v0.56.0` both name the release `v0.56.0`.
pub fn tag_of(version: &str) -> String {
    let v = version.trim();
    match v.strip_prefix('v') {
        Some(_) => v.to_string(),
        None => format!("v{v}"),
    }
}

/// `v0.56.0` → `0.56.0` (what `--version` and the link report).
pub fn version_of(tag: &str) -> &str {
    let t = tag.trim();
    t.strip_prefix('v').unwrap_or(t)
}

/// Where `releases/latest` redirects to names the latest tag: `…/releases/tag/v0.56.0`.
pub fn tag_from_redirect(location: &str) -> Option<String> {
    let (_, tag) = location.trim().rsplit_once("/releases/tag/")?;
    let tag = tag.trim_end_matches('/');
    (!tag.is_empty() && !tag.contains('/')).then(|| tag.to_string())
}

fn parse(v: &str) -> Option<(u64, u64, u64)> {
    // A build label (`0.65.0+e1a48c9`) is the version it was cut from
    let v = crate::build_label::version_of_label(version_of(v));
    let mut it = v.split('.').map(|p| p.parse::<u64>().ok());
    let v = (it.next()??, it.next()??, it.next()??);
    it.next().is_none().then_some(v)
}

/// `a` is an older version than `b`, compared as numbers (`0.9.0` < `0.10.0`). Anything that isn't
/// three numbers is never older — an unreadable version is no reason to replace a binary.
pub fn older(a: &str, b: &str) -> bool {
    matches!((parse(a), parse(b)), (Some(x), Some(y)) if x < y)
}

/// The release asset this binary was built as. Same names as `add_machine::triple_for`, read off
/// what the compiler knew instead of `uname`.
pub fn this_triple() -> Option<&'static str> {
    Some(match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "x86_64-unknown-linux-musl",
        ("linux", "aarch64") => "aarch64-unknown-linux-musl",
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("windows", "aarch64") => "aarch64-pc-windows-gnullvm",
        ("windows", "x86_64") => "x86_64-pc-windows-gnullvm",
        _ => return None,
    })
}

/// The binary and its checksum, as `release.sh` uploads them.
pub fn asset_urls(tag: &str, triple: &str) -> (String, String) {
    let bin = crate::setup::add_machine::release_url(tag, triple);
    let sum = format!("{bin}.sha256");
    (bin, sum)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// What a `.sha256` file says: the first word, if it is 64 hex digits (`sha256sum` adds a name after it).
pub fn expected_sum(text: &str) -> Option<String> {
    let word = text.split_whitespace().next()?.to_ascii_lowercase();
    (word.len() == 64 && word.bytes().all(|b| b.is_ascii_hexdigit())).then_some(word)
}

/// The file the service runs. **Not `~/.local/bin/agentgw` by assumption** — it is wherever this
/// process was started from. A cargo build is refused: replacing `target/debug/agentgw` with a
/// release would only confuse the next build.
pub fn running_binary() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot tell where agentgw runs from: {e}"))?;
    // Linux names a replaced file "… (deleted)"; the path we want is the one before it
    let exe = PathBuf::from(exe.to_string_lossy().trim_end_matches(" (deleted)").to_string());
    if exe.components().any(|c| c.as_os_str() == "target") {
        let path = exe.display();
        return Err(crate::t!(
            "this agentgw runs from a build folder ({path}); update only replaces an installed one",
            "この agentgw はビルドの置き場から動いています({path})。update が入れ替えるのは入れた物だけです"
        ));
    }
    Ok(exe)
}

/// Check `new` and put it at `target`. **Everything before the rename can fail without touching
/// `target`.** `want` is the version (`0.56.0`) the new file must say it is.
/// What a new binary has to say it is: a release's version (`--version`), or a build's label
/// (`--build`). **`--version` stays the bare version** — older machines compare it word for word.
pub enum Want<'a> {
    Version(&'a str),
    Build(&'a str),
}

pub fn put_in_place(new: &Path, sum_text: &str, target: &Path, want: Want) -> Result<(), String> {
    let result = check_and_rename(new, sum_text, target, want);
    if result.is_err() {
        let _ = std::fs::remove_file(new);
    }
    result
}

fn check_and_rename(new: &Path, sum_text: &str, target: &Path, want: Want) -> Result<(), String> {
    let expected = expected_sum(sum_text)
        .ok_or_else(|| "the release's .sha256 does not hold a checksum".to_string())?;
    let bytes = std::fs::read(new).map_err(|e| format!("cannot read the download: {e}"))?;
    let got = sha256_hex(&bytes);
    if got != expected {
        return Err(format!("checksum mismatch (expected {expected}, got {got})"));
    }
    // Windows runs any .exe: there is no bit to set
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(new, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("cannot make the download executable: {e}"))?;
    }
    sign(new);
    // Windows decides what runs by the name: a download without `.exe` is **copied** next to the
    // target as one. Not renamed: a file just written is often held by the virus scanner for a
    // moment, and renaming it is refused ("Access is denied", seen on a real machine 2026-11-14);
    // reading it is allowed. The copy lands beside `target`, so the last rename stays on one disk
    let named;
    let new = if cfg!(windows) && new.extension().is_none_or(|e| !e.eq_ignore_ascii_case("exe")) {
        named = target.with_file_name("agentgw.new.exe");
        retry_while_held(|| std::fs::copy(new, &named).map(|_| ()))
            .map_err(|e| format!("cannot copy the download to {}: {e}", named.display()))?;
        let _ = std::fs::remove_file(new);
        named.as_path()
    } else {
        new
    };
    let (flag, want) = match want {
        Want::Version(v) => ("--version", v),
        Want::Build(b) => ("--build", b),
    };
    let out = std::process::Command::new(new)
        .arg(flag)
        .output()
        .map_err(|e| format!("the download does not run: {e}"))?;
    let said = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if said != format!("agentgw {want}") {
        return Err(format!("the download says {said:?}, not agentgw {want}"));
    }
    if cfg!(windows) {
        return replace_running_exe(new, target);
    }
    // Keep the old one. A hard link, so `target` never stops existing: the service manager may
    // start it at any moment
    let prev = target.with_file_name("agentgw.prev");
    let _ = std::fs::remove_file(&prev);
    if target.exists() {
        std::fs::hard_link(target, &prev)
            .or_else(|_| std::fs::copy(target, &prev).map(|_| ()))
            .map_err(|e| format!("cannot keep the old binary as {}: {e}", prev.display()))?;
    }
    std::fs::rename(new, target).map_err(|e| format!("cannot put the new binary in place: {e}"))
}

/// Runs a file operation again for a few seconds while Windows says "Access is denied" — the
/// answer while a virus scanner still has a just-written file open. Anything else fails at once.
fn retry_while_held(mut op: impl FnMut() -> std::io::Result<()>) -> std::io::Result<()> {
    let mut tries = 0;
    loop {
        match op() {
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && tries < 10 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            other => return other,
        }
    }
}

/// Windows will not write over a running .exe, nor delete one — but it will rename one. So the
/// running file is renamed to `agentgw.prev.exe` and the new one takes its name; `supervise`
/// starts the next `serve` from that name. An older `agentgw.prev.exe` may still be running too
/// (the `supervise` loop started before the last update keeps its file open), so when it cannot
/// be removed it is moved aside to `agentgw.old-<n>.exe`, and those are cleared whenever they can be.
fn replace_running_exe(new: &Path, target: &Path) -> Result<(), String> {
    let dir = target.parent().ok_or("the binary has no folder")?;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().starts_with("agentgw.old-") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let prev = dir.join("agentgw.prev.exe");
    if prev.exists() && std::fs::remove_file(&prev).is_err() {
        let aside = dir.join(format!("agentgw.old-{}.exe", std::process::id()));
        std::fs::rename(&prev, &aside).map_err(|e| format!("cannot move {} aside: {e}", prev.display()))?;
    }
    if target.exists() {
        retry_while_held(|| std::fs::rename(target, &prev))
            .map_err(|e| format!("cannot keep the old binary as {}: {e}", prev.display()))?;
    }
    retry_while_held(|| std::fs::rename(new, target)).map_err(|e| {
        // Put the old one back so there is still a binary to start
        let _ = std::fs::rename(&prev, target);
        format!("cannot put the new binary in place: {e}")
    })
}

/// macOS only, and the same rule as `install.sh`: the `agentgw dev` certificate if there is one
/// (macOS permissions survive a new build), ad-hoc otherwise. A failure leaves it unsigned, which
/// `--version` then reports.
fn sign(path: &Path) {
    if !cfg!(target_os = "macos") {
        return;
    }
    let id = std::env::var("SIGN_IDENTITY").unwrap_or_else(|_| "agentgw dev".into());
    let has_id = std::process::Command::new("security")
        .args(["find-identity", "-v", "-p", "codesigning"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains(&id))
        .unwrap_or(false);
    let sign_as = if has_id { id.as_str() } else { "-" };
    let _ = std::process::Command::new("codesign")
        .args(["--force", "--sign", sign_as, "--identifier", "agentgw"])
        .arg(path)
        .output();
}

async fn curl(args: &[&str]) -> Result<Vec<u8>, String> {
    let out = tokio::process::Command::new("curl")
        .args(args)
        .output()
        .await
        .map_err(|e| format!("cannot run curl: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(format!("download failed: {err}"));
    }
    Ok(out.stdout)
}

/// The build label in a `FileReady`'s meta, if the build is for this kind of machine.
pub fn build_for_this_machine(meta: &serde_json::Value) -> Result<String, String> {
    let triple = meta["triple"].as_str().unwrap_or("");
    let me = this_triple().unwrap_or("");
    if triple != me {
        return Err(format!("this build is for {triple}, and this machine is {me}"));
    }
    meta["build"]
        .as_str()
        .filter(|b| !b.is_empty())
        .map(str::to_string)
        .ok_or_else(|| "the build does not say which build it is".to_string())
}

/// Put a build fetched from the gateway in place of the running binary. The same checks as a
/// release (`put_in_place`); does **not** restart.
pub fn replace_with(downloaded: &Path, sha256: &str, build: &str) -> Result<(), String> {
    let target = running_binary()?;
    put_in_place(downloaded, sha256, &target, Want::Build(build))
}

/// The build label a release was cut from, as `release.sh` uploads it beside the binaries
/// (`agentgw.build`). Empty for a release made before there were labels.
pub async fn release_build(tag: &str) -> String {
    let url = format!(
        "https://github.com/{}/releases/download/{tag}/agentgw.build",
        crate::setup::add_machine::REPO
    );
    match curl(&["-fsSL", "--max-time", "20", &url]).await {
        Ok(out) => {
            let s = String::from_utf8_lossy(&out).trim().to_string();
            if s.contains('+') { s } else { String::new() }
        }
        Err(_) => String::new(),
    }
}

/// The latest release's tag. **Public repository: no gh, no sign-in.**
pub async fn latest_tag() -> Result<String, String> {
    let url = format!("https://github.com/{}/releases/latest", crate::setup::add_machine::REPO);
    let out = curl(&["-sI", "--max-time", "20", "-o", "/dev/null", "-w", "%{redirect_url}", &url]).await?;
    tag_from_redirect(&String::from_utf8_lossy(&out))
        .ok_or_else(|| "cannot find the latest release".to_string())
}

/// **A gateway with no machines updates only itself**: fetch the release, put it in place, and
/// return what it is now (`Ok(None)` = already on it). The caller restarts. `named` is a version
/// asked for on purpose (the only way to go down); otherwise the latest release, never an older one.
pub async fn update_alone(named: Option<&str>) -> Result<Option<String>, String> {
    let tag = match named {
        Some(v) => tag_of(v),
        None => latest_tag().await?,
    };
    let me = env!("CARGO_PKG_VERSION");
    if named.is_none() && older(version_of(&tag), me) {
        return Ok(None);
    }
    // There already: by the label when the release says one (a local build of the same version
    // is not there), by the version otherwise
    let build = release_build(&tag).await;
    let here = if build.is_empty() {
        version_of(&tag) == me
    } else {
        build == crate::build_label::LABEL
    };
    if here {
        return Ok(None);
    }
    self_replace(&tag, &build).await?;
    Ok(Some(tag))
}

/// Fetch `tag` and put it in place of the running binary. Does **not** restart. `build` is the
/// release's label when known (checked with `--build`); empty checks the version (`--version`).
pub async fn self_replace(tag: &str, build: &str) -> Result<(), String> {
    let target = running_binary()?;
    let triple = this_triple().ok_or("no release is built for this kind of machine")?;
    let (bin_url, sum_url) = asset_urls(tag, triple);
    let sum = curl(&["-fsSL", "--max-time", "60", &sum_url]).await?;
    // Next to the target, so the rename stays on one filesystem
    let new = target.with_file_name(if cfg!(windows) { "agentgw.new.exe" } else { "agentgw.new" });
    let new_s = new.to_string_lossy().to_string();
    curl(&["-fsSL", "--max-time", "600", "-o", &new_s, &bin_url]).await?;
    let version = version_of(tag).to_string();
    let build = build.to_string();
    let sum = String::from_utf8_lossy(&sum).to_string();
    tokio::task::spawn_blocking(move || {
        let want = if build.is_empty() { Want::Version(&version) } else { Want::Build(&build) };
        put_in_place(&new, &sum, &target, want)
    })
        .await
        .map_err(|e| format!("the update stopped: {e}"))?
}

/// **A new build that will not start goes back to the old one.** The process that put the new
/// binary in place writes this note before it restarts; each start of that build counts itself in
/// it, and one that has stayed up [`TRIAL_SETTLED`] removes it. A build counted [`TRIAL_STARTS`]
/// times without settling puts `agentgw.prev` back and exits, and the service manager starts the old
/// one — a machine is never left restarting into a build that cannot run.
pub const TRIAL_FILE: &str = "update-trial.json";
pub const TRIAL_STARTS: u32 = 3;
pub const TRIAL_SETTLED: std::time::Duration = std::time::Duration::from_secs(120);

#[derive(serde::Serialize, serde::Deserialize, Default, Debug, PartialEq)]
pub struct Trial {
    /// The build that was put in place.
    pub build: String,
    /// The build it replaced.
    pub from: String,
    #[serde(default)]
    pub starts: u32,
}

/// Write the note, just before restarting into `build`.
pub fn begin_trial(dir: &crate::state_dir::StateDir, build: &str) {
    let t = Trial { build: build.to_string(), from: crate::build_label::LABEL.to_string(), starts: 0 };
    if let Ok(text) = serde_json::to_string(&t) {
        let _ = dir.write_atomic(TRIAL_FILE, &text);
    }
}

/// What a start does about the note.
#[derive(Debug, PartialEq)]
pub enum TrialStart {
    /// No note, or not about this build: carry on.
    None,
    /// This build is on trial: carry on, and call [`settle_trial`] once it has stayed up.
    OnTrial,
    /// Too many starts: the old binary is back. Exit, and the service starts it.
    WentBack(Trial),
}

/// Count this start of `me` (this build's label). **First thing in `serve`.**
pub fn start_trial(dir: &crate::state_dir::StateDir, me: &str) -> TrialStart {
    let Ok(text) = std::fs::read_to_string(dir.join(TRIAL_FILE)) else {
        return TrialStart::None;
    };
    let Ok(mut t) = serde_json::from_str::<Trial>(&text) else {
        let _ = std::fs::remove_file(dir.join(TRIAL_FILE));
        return TrialStart::None;
    };
    // The old build started (it went back, or the swap never happened): nothing on trial
    if t.build != me {
        let _ = std::fs::remove_file(dir.join(TRIAL_FILE));
        return TrialStart::None;
    }
    t.starts += 1;
    if t.starts <= TRIAL_STARTS {
        if let Ok(text) = serde_json::to_string(&t) {
            let _ = dir.write_atomic(TRIAL_FILE, &text);
        }
        return TrialStart::OnTrial;
    }
    let _ = std::fs::remove_file(dir.join(TRIAL_FILE));
    match running_binary().and_then(|target| restore_prev(&target)) {
        Ok(()) => TrialStart::WentBack(t),
        // Nothing to go back to: keep trying this one (the service keeps starting it)
        Err(_) => TrialStart::None,
    }
}

/// This build stayed up: it is not on trial any more.
pub fn settle_trial(dir: &crate::state_dir::StateDir, me: &str) {
    let path = dir.join(TRIAL_FILE);
    let ours = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str::<Trial>(&t).ok())
        .is_some_and(|t| t.build == me);
    if ours {
        let _ = std::fs::remove_file(path);
    }
}

/// Put the binary kept by the last replacement back at `target`.
pub fn restore_prev(target: &Path) -> Result<(), String> {
    let prev = target.with_file_name(if cfg!(windows) { "agentgw.prev.exe" } else { "agentgw.prev" });
    if !prev.exists() {
        return Err(format!("{} is not there", prev.display()));
    }
    if cfg!(windows) {
        // The running .exe can be renamed, not overwritten
        let aside = target.with_file_name(format!("agentgw.old-{}.exe", std::process::id()));
        retry_while_held(|| std::fs::rename(target, &aside))
            .map_err(|e| format!("cannot move the new binary aside: {e}"))?;
        return retry_while_held(|| std::fs::rename(&prev, target)).map_err(|e| {
            let _ = std::fs::rename(&aside, target);
            format!("cannot put the old binary back: {e}")
        });
    }
    std::fs::rename(&prev, target).map_err(|e| format!("cannot put the old binary back: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A build on trial counts its starts; another build's start clears the note; the old build
    /// is put back only when there is one to put back.
    #[test]
    fn a_build_on_trial_counts_its_starts() {
        let d = scratch("trial");
        let dir = crate::state_dir::StateDir::at(d.clone());
        assert_eq!(start_trial(&dir, "0.80.0+new"), TrialStart::None);
        begin_trial(&dir, "0.80.0+new");
        for _ in 0..TRIAL_STARTS {
            assert_eq!(start_trial(&dir, "0.80.0+new"), TrialStart::OnTrial);
        }
        // One start too many, and no agentgw.prev beside the test binary: nothing to go back to
        assert_eq!(start_trial(&dir, "0.80.0+new"), TrialStart::None);
        assert!(!dir.join(TRIAL_FILE).exists());
        // The old build starting means nothing is on trial
        begin_trial(&dir, "0.80.0+new");
        assert_eq!(start_trial(&dir, "0.80.0+old"), TrialStart::None);
        assert!(!dir.join(TRIAL_FILE).exists());
        // Staying up settles it
        begin_trial(&dir, "0.80.0+new");
        assert_eq!(start_trial(&dir, "0.80.0+new"), TrialStart::OnTrial);
        settle_trial(&dir, "0.80.0+new");
        assert!(!dir.join(TRIAL_FILE).exists());
    }

    /// Going back puts the kept binary where the new one was.
    #[test]
    fn going_back_puts_the_old_binary_in_place() {
        let d = scratch("restore");
        let target = d.join(if cfg!(windows) { "agentgw.exe" } else { "agentgw" });
        let prev = d.join(if cfg!(windows) { "agentgw.prev.exe" } else { "agentgw.prev" });
        assert!(restore_prev(&target).is_err(), "nothing kept");
        std::fs::write(&target, "new").unwrap();
        std::fs::write(&prev, "old").unwrap();
        restore_prev(&target).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "old");
        assert!(!prev.exists());
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("agentgw-update-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A stand-in binary that answers `--version` like agentgw does.
    fn fake_binary(dir: &Path, name: &str, version: &str) -> (PathBuf, String) {
        fake_binary_with_label(dir, name, version, &format!("{version}+fake"))
    }

    /// The same, answering `--build` with `label` too.
    fn fake_binary_with_label(dir: &Path, name: &str, version: &str, label: &str) -> (PathBuf, String) {
        let p = dir.join(name);
        let body = format!(
            "#!/bin/sh\ncase \"$1\" in --build) echo \"agentgw {label}\";; *) echo \"agentgw {version}\";; esac\n"
        );
        std::fs::write(&p, &body).unwrap();
        (p, sha256_hex(body.as_bytes()))
    }

    #[test]
    fn reads_the_tag_off_the_latest_redirect() {
        assert_eq!(
            tag_from_redirect("https://github.com/o/r/releases/tag/v0.56.0\n").as_deref(),
            Some("v0.56.0")
        );
        // No release at all: GitHub sends you to the releases page instead
        assert_eq!(tag_from_redirect("https://github.com/o/r/releases"), None);
        assert_eq!(tag_from_redirect(""), None);
    }

    #[test]
    fn compares_versions_as_numbers() {
        assert!(older("0.9.0", "0.10.0"));
        assert!(older("v0.55.0", "0.56.0"));
        assert!(!older("0.56.0", "0.56.0"));
        assert!(!older("1.0.0", "0.99.0"));
        // Unreadable is never older
        assert!(!older("", "0.56.0"));
        assert!(!older("0.56", "0.57.0"));
        // A build label is the version it was cut from
        assert!(older("0.64.9+e1a48c9", "0.65.0"));
        assert!(!older("0.65.0+e1a48c9", "0.65.0"));
        assert!(!older("0.65.0", "0.65.0+e1a48c9"));
    }

    #[test]
    fn a_version_and_its_tag_name_the_same_release() {
        assert_eq!(tag_of("0.56.0"), "v0.56.0");
        assert_eq!(tag_of("v0.56.0"), "v0.56.0");
        assert_eq!(version_of("v0.56.0"), "0.56.0");
    }

    #[test]
    fn names_the_binary_and_its_checksum() {
        let (bin, sum) = asset_urls("v0.56.0", "x86_64-unknown-linux-musl");
        assert!(bin.ends_with("/releases/download/v0.56.0/agentgw-x86_64-unknown-linux-musl"), "{bin}");
        assert_eq!(sum, format!("{bin}.sha256"));
    }

    #[test]
    fn a_checksum_file_may_carry_a_name_after_the_sum() {
        let h = "a".repeat(64);
        assert_eq!(expected_sum(&format!("{h}  agentgw-x\n")), Some(h.clone()));
        assert_eq!(expected_sum(&h.to_uppercase()), Some(h));
        assert_eq!(expected_sum("not a sum"), None);
    }

    #[test]
    fn a_good_download_replaces_the_binary_and_keeps_the_old_one() {
        let d = scratch("good");
        let (target, _) = fake_binary(&d, "agentgw", "0.55.0");
        let (new, sum) = fake_binary(&d, "agentgw.new", "0.56.0");
        put_in_place(&new, &sum, &target, Want::Version("0.56.0")).unwrap();
        assert!(std::fs::read_to_string(&target).unwrap().contains("0.56.0"));
        assert!(std::fs::read_to_string(d.join("agentgw.prev")).unwrap().contains("0.55.0"));
        assert!(!new.exists());
    }

    #[test]
    fn a_checksum_mismatch_leaves_the_binary_alone() {
        let d = scratch("sum");
        let (target, _) = fake_binary(&d, "agentgw", "0.55.0");
        let (new, _) = fake_binary(&d, "agentgw.new", "0.56.0");
        let err = put_in_place(&new, &"0".repeat(64), &target, Want::Version("0.56.0")).unwrap_err();
        assert!(err.contains("checksum"), "{err}");
        assert!(std::fs::read_to_string(&target).unwrap().contains("0.55.0"));
        assert!(!d.join("agentgw.prev").exists());
        assert!(!new.exists(), "the bad download is not left lying around");
    }

    #[test]
    fn a_wrong_version_leaves_the_binary_alone() {
        let d = scratch("ver");
        let (target, _) = fake_binary(&d, "agentgw", "0.55.0");
        let (new, sum) = fake_binary(&d, "agentgw.new", "0.55.9");
        let err = put_in_place(&new, &sum, &target, Want::Version("0.56.0")).unwrap_err();
        assert!(err.contains("0.55.9"), "{err}");
        assert!(std::fs::read_to_string(&target).unwrap().contains("0.55.0"));
    }

    #[test]
    fn a_build_is_checked_by_its_label() {
        let d = scratch("label");
        let (target, _) = fake_binary(&d, "agentgw", "0.64.9");
        let (new, sum) = fake_binary_with_label(&d, "agentgw.new", "0.65.0", "0.65.0+aaa");
        let err = put_in_place(&new, &sum, &target, Want::Build("0.65.0+bbb")).unwrap_err();
        assert!(err.contains("0.65.0+aaa"), "{err}");
        assert!(std::fs::read_to_string(&target).unwrap().contains("0.64.9"));
        let (new, sum) = fake_binary_with_label(&d, "agentgw.new", "0.65.0", "0.65.0+aaa");
        put_in_place(&new, &sum, &target, Want::Build("0.65.0+aaa")).unwrap();
        assert!(std::fs::read_to_string(&target).unwrap().contains("0.65.0+aaa"));
    }

    #[test]
    fn a_build_for_another_kind_of_machine_is_refused() {
        let other = serde_json::json!({"triple": "riscv64gc-unknown-linux-musl", "build": "0.65.0+aaa"});
        let err = build_for_this_machine(&other).unwrap_err();
        assert!(err.contains("riscv64gc"), "{err}");
        let ok = serde_json::json!({"triple": this_triple().unwrap(), "build": "0.65.0+aaa"});
        assert_eq!(build_for_this_machine(&ok).unwrap(), "0.65.0+aaa");
        let unnamed = serde_json::json!({"triple": this_triple().unwrap()});
        assert!(build_for_this_machine(&unnamed).is_err());
    }
}
