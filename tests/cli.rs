//! Start the real binary and check only that each subcommand **is still wired up**.
//!
//! Library tests can't see the branches in `main.rs` (a bin crate doesn't get the lib's
//! `cfg(test)` isolation, so we don't write tests in main.rs). Running it as a separate
//! process avoids that trap. On 2026-09-18, removing `invite` also removed the `add-child`
//! branch right after it, and nobody noticed until it was typed on a real machine.

use std::process::Command;

fn agentgw(args: &[&str]) -> (i32, String) {
    // Don't touch the production state directory (the startup guard reads it)
    let dir = std::env::temp_dir().join(format!("agentgw-cli-test-{}", std::process::id()));
    let out = Command::new(env!("CARGO_BIN_EXE_agentgw"))
        .args(args)
        .env("AGENTGW_STATE_DIR", &dir)
        .output()
        .expect("agentgw を起こせない");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.code().unwrap_or(-1), text)
}

#[test]
fn add_machine_answers_with_its_own_usage() {
    // With no arguments, add-child prints its own usage. **Falling to the overall usage means the branch is gone**
    let (code, text) = agentgw(&["add-machine"]);
    assert_eq!(code, 2, "{text}");
    assert!(text.contains("usage: agentgw add-machine"), "{text}");
}

/// `install.sh` has to run in whatever `sh` is (dash on Debian and Ubuntu, bash 3.2 on macOS), as a
/// file and piped in. A bad argument goes through its start and stops before it touches anything.
#[cfg(unix)]
#[test]
fn the_installer_runs_in_plain_sh() {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/install.sh");
    for run in ["sh \"$S\" --bogus", "cat \"$S\" | sh -s -- --bogus", "sh -c \"$(cat \"$S\")\" sh --bogus", "bash \"$S\" --bogus"] {
        let out = Command::new("sh")
            .args(["-c", run])
            .env("S", script)
            .env("AGENTGW_LANG", "en")
            .env("AGENTGW_STATE_DIR", std::env::temp_dir().join("agentgw-no-such-state"))
            .output()
            .expect("sh");
        let text = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{run}: {text}");
        assert!(text.contains("usage: install.sh"), "{run}: {text}");
    }
}

#[test]
fn link_answers_with_its_own_usage() {
    let (_, text) = agentgw(&["link", "not-a-connection-string"]);
    assert!(text.contains("link:"), "link の口が通じていない: {text}");
}

#[test]
fn version_names_the_binary() {
    let (code, text) = agentgw(&["--version"]);
    assert_eq!(code, 0);
    assert!(text.starts_with("agentgw "), "{text}");
}

#[test]
fn version_stays_the_bare_version() {
    // Every machine running today checks a download's --version for exactly this
    let (_, text) = agentgw(&["--version"]);
    assert_eq!(text.trim(), format!("agentgw {}", env!("CARGO_PKG_VERSION")));
}

#[test]
fn build_names_the_version_and_the_commit() {
    let (code, text) = agentgw(&["--build"]);
    assert_eq!(code, 0, "{text}");
    let label = text.trim().strip_prefix("agentgw ").expect(&text).to_string();
    assert!(label.starts_with(&format!("{}+", env!("CARGO_PKG_VERSION"))), "{label}");
    // The label is readable out of the file itself — how the gateway reads a build it can't run
    let read = agentgw::build_label::read_label(std::path::Path::new(env!("CARGO_BIN_EXE_agentgw")));
    assert_eq!(read.as_deref(), Some(label.as_str()));
}

#[test]
fn unknown_commands_fall_to_the_overall_usage() {
    let (code, text) = agentgw(&["invite"]);
    assert_eq!(code, 2, "invite は畳んだ: {text}");
    assert!(text.contains("add-machine user@host"), "{text}");
}

#[test]
fn install_reaches_setup() {
    // With no terminal and no .env, install stops at the role question **before writing anything**.
    // HOME and the service label point away from the real service anyway.
    let dir = std::env::temp_dir().join(format!("agentgw-cli-install-{}", std::process::id()));
    let out = Command::new(env!("CARGO_BIN_EXE_agentgw"))
        .arg("install")
        .env("AGENTGW_STATE_DIR", dir.join("state"))
        .env("HOME", &dir)
        .env("AGENTGW_SERVICE_LABEL", "agentgw-cli-test")
        .env("AGENTGW_SERVICE_UNIT", "agentgw-cli-test.service")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("agentgw failed to start");
    let text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(text.starts_with("install: "), "{text}");
}

#[test]
fn update_local_stops_where_there_is_nothing_built() {
    let empty = std::env::temp_dir().join(format!("agentgw-cli-local-{}", std::process::id()));
    std::fs::create_dir_all(&empty).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_agentgw"))
        .args(["update", "local"])
        .current_dir(&empty)
        .env("AGENTGW_STATE_DIR", empty.join("state"))
        .output()
        .unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert_ne!(out.status.code(), Some(0), "{text}");
    assert!(text.contains("cargo dist"), "{text}");
    let _ = std::fs::remove_dir_all(&empty);
}

#[test]
fn route_unroute_and_remove_machine_answer_with_their_own_usage() {
    for (cmd, usage) in [
        ("route", "agentgw route <channel>"),
        ("unroute", "agentgw unroute <channel>"),
        ("remove-machine", "agentgw remove-machine <name>"),
    ] {
        let (code, text) = agentgw(&[cmd]);
        assert_eq!(code, 2, "{cmd}: {text}");
        assert!(text.contains(usage), "{cmd}: {text}");
    }
}

#[test]
fn route_is_refused_off_the_gateway() {
    // A state directory with no link key is not a gateway that can be asked
    let (code, text) = agentgw(&["unroute", "C1"]);
    assert_eq!(code, 2, "{text}");
    assert!(text.contains("gateway"), "{text}");
}

#[test]
fn help_explains_and_does_nothing() {
    // `uninstall --help` once removed the service and took the gateway down; `install --help`
    // went on to install
    for cmd in ["install", "uninstall", "restart", "shutdown", "update"] {
        for h in ["--help", "-h"] {
            let (code, text) = agentgw(&[cmd, h]);
            assert_eq!(code, 0, "{cmd} {h}: {text}");
            assert!(text.starts_with(&format!("Usage: agentgw {cmd}")), "{cmd} {h}: {text}");
        }
    }
}

#[test]
fn an_unknown_option_stops_before_doing_anything() {
    let (code, text) = agentgw(&["install", "--bogus"]);
    assert_eq!(code, 2, "{text}");
    assert!(text.contains("unknown option --bogus") && text.contains("nothing was done"), "{text}");
}

#[test]
fn top_level_help_is_an_answer_not_an_error() {
    for h in ["--help", "-h", "help"] {
        let (code, text) = agentgw(&[h]);
        assert_eq!(code, 0, "{h}: {text}");
        assert!(text.contains("--help"), "{h}: {text}");
    }
}

/// Release notes go out only with the ID of a text somebody approved. Never gets as far as uploading:
/// the approved case runs with `--check`.
#[cfg(unix)]
#[test]
fn a_release_stops_until_its_notes_are_approved() {
    let dir = std::env::temp_dir().join(format!("release-notes-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("CHANGELOG.md");
    let write = |line: &str| std::fs::write(&log, format!("## [{}] - 2026-01-01\n\n### Added\n- {line}\n", env!("CARGO_PKG_VERSION"))).unwrap();
    let run = |args: &[&str]| {
        let out = std::process::Command::new("bash")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/release.sh"))
            .args(args)
            .env("AGENTGW_CHANGELOG", &log)
            // Should the stop ever be missing, there is nothing here to upload
            .env("CARGO_TARGET_DIR", &dir)
            .output()
            .unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr))
    };
    write("A page.");
    let (ok, said) = run(&["--check"]);
    assert!(ok, "{said}");
    let id = said.lines().find_map(|l| l.strip_prefix("==> Notes ID: ")).unwrap().to_string();

    let (ok, said) = run(&[]);
    assert!(!ok && said.contains("Nobody has approved these release notes yet"), "{said}");
    assert!(run(&["--check", "--notes-ok", &id]).0);
    write("A pages.");
    let (ok, said) = run(&["--notes-ok", &id]);
    assert!(!ok && said.contains("they changed since"), "{said}");
    assert!(!run(&["--notes-ok"]).0);
}
