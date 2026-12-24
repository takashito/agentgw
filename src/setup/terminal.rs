//! Reading secrets at the terminal: nothing typed or pasted is shown, and a paste of any length and
//! any number of lines is taken whole.
//!
//! A terminal in its normal mode cuts a line at 4096 bytes (1024 on macOS), so a long paste loses its
//! end; and what is left of a paste after its first line is typed into the shell once the program ends.
//! Both are avoided by reading byte by byte, and by going on until the paste has stopped arriving.

use std::io::{IsTerminal, Read, Write};
use std::process::{Command, Stdio};

/// The terminal's settings, put back when this goes out of scope.
struct Raw {
    saved: String,
}

/// `stty` on this process's own terminal. `None`: no terminal, or no stty.
fn stty(args: &[&str]) -> Option<String> {
    let out = Command::new("stty").args(args).stdin(Stdio::inherit()).stderr(Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

impl Raw {
    /// No echo, no line editing, and Ctrl-C read as a byte (so the settings are put back before leaving).
    /// A read comes back empty after [`TICK`] with nothing.
    fn on() -> Option<Raw> {
        // Windows: a stty from Git Bash can be there, but reading byte by byte is not
        if !cfg!(unix) {
            return None;
        }
        let saved = stty(&["-g"])?;
        stty(&["-echo", "-icanon", "-isig", "min", "0", "time", "2"])?;
        Some(Raw { saved })
    }
}

/// The `time 2` above.
#[cfg(unix)]
const TICK: std::time::Duration = std::time::Duration::from_millis(200);
/// So many empty reads in a row end a paste of many lines (over a slow ssh it arrives in pieces).
#[cfg(unix)]
const QUIET_TICKS: u32 = 6;

impl Drop for Raw {
    fn drop(&mut self) {
        stty(&[&self.saved]);
    }
}

#[cfg(unix)]
const CTRL_C: u8 = 3;
#[cfg(unix)]
const CTRL_D: u8 = 4;

/// What was typed or pasted. `None`: the terminal is gone (or Ctrl-D).
///
/// `whole` = a paste of many lines: line breaks are part of it, and it ends when nothing more arrives.
/// Otherwise it ends at the first line break, and anything pasted after that is dropped.
fn read_hidden(question: &str, whole: bool) -> Option<String> {
    // Before the question is shown: what is pasted the moment it appears must not be echoed
    let raw = if std::io::stdin().is_terminal() { Raw::on() } else { None };
    print!("{question}");
    let _ = std::io::stdout().flush();
    let got = match &raw {
        Some(_) => read_raw(whole),
        // A pipe (or no stty): what is there, as it is
        None => {
            let mut text = String::new();
            let mut input = std::io::stdin();
            let n = if whole { input.read_to_string(&mut text) } else { input.read_line(&mut text) };
            Some(text).filter(|_| n.is_ok_and(|n| n > 0)).ok_or(false)
        }
    };
    drop(raw);
    println!();
    match got {
        Ok(text) => Some(clean(&text)),
        Err(true) => {
            println!("{}", crate::t!("Stopped. To go on later, run the same command again.", "中止しました。続ける時は、同じコマンドをもう一度実行してください。"));
            std::process::exit(130)
        }
        Err(false) => None,
    }
}

/// `Err(true)`: Ctrl-C. `Err(false)`: Ctrl-D, or the terminal is gone.
#[cfg(unix)]
fn read_raw(whole: bool) -> Result<String, bool> {
    use std::os::fd::AsFd;
    // The descriptor itself, not `Stdin`, whose buffer would keep what is meant to be dropped here
    let mut tty = std::fs::File::from(std::io::stdin().as_fd().try_clone_to_owned().map_err(|_| false)?);
    let (mut got, mut buf) = (Vec::<u8>::new(), [0u8; 4096]);
    let (mut ended, mut quiet) = (false, 0);
    loop {
        let asked = std::time::Instant::now();
        let n = match tty.read(&mut buf) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(false),
        };
        if n == 0 {
            // A closed terminal answers at once, over and over
            if asked.elapsed() < TICK / 4 {
                return Err(false);
            }
            quiet += 1;
            if ended || (whole && !got.is_empty() && quiet >= QUIET_TICKS) {
                return Ok(String::from_utf8_lossy(&got).into_owned());
            }
            continue;
        }
        quiet = 0;
        for &b in &buf[..n] {
            match b {
                CTRL_C => return Err(true),
                CTRL_D if got.is_empty() => return Err(false),
                _ if ended => {}
                0x7f | 0x08 => {
                    got.pop();
                }
                b'\r' | b'\n' if !whole => ended = true,
                // An Enter left over from the last paste, or before this one
                b'\r' | b'\n' if got.is_empty() => {}
                _ => got.push(b),
            }
        }
    }
}

#[cfg(not(unix))]
fn read_raw(_whole: bool) -> Result<String, bool> {
    Err(false)
}

/// Without the marks some terminals put around a paste, and without the space around it.
fn clean(text: &str) -> String {
    text.replace("\u{1b}[200~", "").replace("\u{1b}[201~", "").trim().to_string()
}

/// One line, not shown.
pub fn hidden_line(question: &str) -> Option<String> {
    read_hidden(question, false)
}

/// A paste of any number of lines, not shown.
pub fn hidden_paste(question: &str) -> Option<String> {
    read_hidden(question, true)
}

/// Drops what was typed before now, so that it doesn't answer a question nobody has read yet.
pub fn forget_typed() {
    if !std::io::stdin().is_terminal() {
        return;
    }
    let Some(_raw) = Raw::on() else { return };
    stty(&["time", "0"]);
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        let Ok(tty) = std::io::stdin().as_fd().try_clone_to_owned() else { return };
        let (mut tty, mut buf) = (std::fs::File::from(tty), [0u8; 4096]);
        while tty.read(&mut buf).is_ok_and(|n| n > 0) {}
    }
}

/// A question with `y` / `n`. An empty answer is `default`; no terminal is `false`.
pub fn yes(question: &str, default: bool) -> bool {
    if !std::io::stdin().is_terminal() {
        return false;
    }
    let hint = if default { "[Y/n]" } else { "[y/N]" };
    // A closed terminal answers "" for ever: the default ends it
    loop {
        match yes_or_no(&super::prompt(&format!("{question} {hint} ")), default) {
            Some(answer) => return answer,
            None => println!("{}", crate::t!("Please type y or n.", "y か n で答えてください。")),
        }
    }
}

/// `None`: neither, so ask again rather than guess.
fn yes_or_no(answer: &str, default: bool) -> Option<bool> {
    match answer.to_lowercase().as_str() {
        "" => Some(default),
        "y" | "yes" | "はい" => Some(true),
        "n" | "no" | "いいえ" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_that_is_neither_is_asked_again() {
        assert_eq!([yes_or_no("", false), yes_or_no("Yes", false), yes_or_no("n", true)], [Some(false), Some(true), Some(false)]);
        assert_eq!(yes_or_no("sure", false), None);
    }

    #[test]
    fn the_marks_around_a_paste_are_not_part_of_it() {
        assert_eq!(clean("\u{1b}[200~curl 'x' \\\n -H 'y'\u{1b}[201~\r\n"), "curl 'x' \\\n -H 'y'");
    }
}
