//! Reading secrets at the terminal: nothing typed or pasted is shown.
//!
//! What is left of a paste after its first line would be typed into the shell once the program ends, so
//! this reads byte by byte, and goes on until the paste has stopped arriving.

#[cfg(unix)]
use std::io::Read;
use std::io::{IsTerminal, Write};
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
/// It ends at the first line break, and anything pasted after that is dropped.
pub fn hidden_line(question: &str) -> Option<String> {
    // Before the question is shown: what is pasted the moment it appears must not be echoed
    let raw = if std::io::stdin().is_terminal() { Raw::on() } else { None };
    print!("{question}");
    let _ = std::io::stdout().flush();
    let got = match &raw {
        Some(_) => read_raw(),
        // A pipe (or no stty): what is there, as it is
        None => {
            let mut text = String::new();
            let n = std::io::stdin().read_line(&mut text);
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
fn read_raw() -> Result<String, bool> {
    use std::os::fd::AsFd;
    // The descriptor itself, not `Stdin`, whose buffer would keep what is meant to be dropped here
    let mut tty = std::fs::File::from(std::io::stdin().as_fd().try_clone_to_owned().map_err(|_| false)?);
    let (mut got, mut buf) = (Vec::<u8>::new(), [0u8; 4096]);
    let mut ended = false;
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
            if ended {
                return Ok(String::from_utf8_lossy(&got).into_owned());
            }
            continue;
        }
        for &b in &buf[..n] {
            match b {
                CTRL_C => return Err(true),
                CTRL_D if got.is_empty() => return Err(false),
                _ if ended => {}
                0x7f | 0x08 => {
                    got.pop();
                }
                b'\r' | b'\n' => ended = true,
                _ => got.push(b),
            }
        }
    }
}

#[cfg(not(unix))]
fn read_raw() -> Result<String, bool> {
    Err(false)
}

/// Without the marks some terminals put around a paste, and without the space around it.
fn clean(text: &str) -> String {
    text.replace("\u{1b}[200~", "").replace("\u{1b}[201~", "").trim().to_string()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_marks_around_a_paste_are_not_part_of_it() {
        assert_eq!(clean("\u{1b}[200~xoxb-1\u{1b}[201~\r\n"), "xoxb-1");
    }
}
