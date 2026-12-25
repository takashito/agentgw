//! The ✅ on a thread's first post: put there when the thread is marked done, taken off when the
//! thread goes on again. It goes with the thread's `done` on record ([`crate::bridge::marks`]), which
//! the bot's Home reads, so the two say the same.
//!
//! Best-effort, and off the loop: a ✅ Slack refuses to change holds up neither the ending nor the
//! message that reopened the thread.

use crate::chat::{ChatRef, ThreadKey};
use crate::log::LogCtx;
use std::collections::HashSet;
use tokio::sync::mpsc;

const EMOJI: &str = "white_check_mark";

/// How many times one change is tried, when Slack could not be reached or asked us to slow down.
const TRIES: usize = 4;
const RETRY_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

struct Change {
    key: ThreadKey,
    on: bool,
}

/// Changes are made **one after another, in the order they were asked for**: a message written right
/// after `done` would otherwise have its removal overtake the ✅ still on its way, and leave it there.
#[derive(Default)]
pub struct DoneMarks {
    tx: Option<mpsc::UnboundedSender<Change>>,
    /// Threads whose ✅ this process has put on or taken off. For any other, one with no `done` on
    /// record can still carry a ✅: written in again before agentgw took it off, or while Slack
    /// could not be reached.
    known: HashSet<ThreadKey>,
}

impl DoneMarks {
    /// The thread was marked done.
    pub fn done(&mut self, chat: &ChatRef, key: &ThreadKey) {
        self.known.insert(key.clone());
        self.send(chat, key, true);
    }

    /// The thread goes on. `was_done`: it was marked done until now.
    pub fn reopened(&mut self, chat: &ChatRef, key: &ThreadKey, was_done: bool) {
        if self.known.insert(key.clone()) || was_done {
            self.send(chat, key, false);
        }
    }

    fn send(&mut self, chat: &ChatRef, key: &ThreadKey, on: bool) {
        let chat = chat.clone();
        let tx = self.tx.get_or_insert_with(|| {
            let (tx, mut rx) = mpsc::unbounded_channel::<Change>();
            tokio::spawn(async move {
                while let Some(c) = rx.recv().await {
                    change(&chat, c).await;
                }
            });
            tx
        });
        let _ = tx.send(Change { key: key.clone(), on });
    }
}

async fn change(chat: &ChatRef, Change { key, on }: Change) {
    let (channel, Some(root)) = key.split() else { return };
    let ctx = LogCtx { session_id: None, thread_key: Some(key.clone()) };
    let what = if on { "put on" } else { "taken off" };
    for n in 1..=TRIES {
        let r = if on { chat.add_reaction(&channel, &root, EMOJI).await } else { chat.remove_reaction(&channel, &root, EMOJI).await };
        match r {
            Ok(()) => return ctx.info("bridge", &format!("'{EMOJI}' {what} the thread")),
            // Slack's own answer (there is none to take off, it is there already, the post is gone):
            // asking again gets the same
            Err(e) if n == TRIES || e.starts_with("Slack API error") => {
                let line = format!("'{EMOJI}' not {what} the thread: {e}");
                let nothing_to_do = e.contains("no_reaction") || e.contains("already_reacted");
                return if nothing_to_do { ctx.debug("bridge", &line) } else { ctx.error("bridge", &line) };
            }
            Err(_) => tokio::time::sleep(RETRY_WAIT).await,
        }
    }
}
