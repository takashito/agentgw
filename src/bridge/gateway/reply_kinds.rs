//! Reply kinds: **a progress report from an asked thread does not wake the agent that asked**.
//!
//! An asked agent says what each reply is with `reply`'s `kind`: `progress` (work under way, nothing
//! for the asker to do), `question` (the asker has to answer) or `done` (the result). Saying nothing
//! is `done` — every reply woke the asker before there were kinds, and a reply wrongly held back costs
//! more than one wrongly passed on.
//!
//! With the setting on, a progress reply is still posted in the asking thread (the line linking to it,
//! as for any reply), but **not delivered** to the agent there, and the request stays owed: the
//! exchange is not answered by it, so a stop after it is a stop (the stall notices count the request
//! as owed). A question, a result and anything marked `needs_human` are delivered as before.
//!
//! Switched by `AGENTGW_REPLY_KINDS` in the gateway's `.env`: `off` (the default — every reply is
//! delivered, as before), `observe` (as before, but each progress reply that would have been held is
//! written to the log), `on`. Read for each reply, so changing it needs no restart.

use super::*;
use crate::bridge::gateway::perms::LeadMode as KindsMode;

const MODE_KEY: [&str; 1] = ["AGENTGW_REPLY_KINDS"];

/// Whether a reply of `kind` is a progress report that the setting `mode` keeps from the asker:
/// only a posted reply (`outcome` reply) marked `progress` and not `needs_human`, and only when on.
pub fn held(mode: KindsMode, outcome: &str, kind: &str, needs_human: bool) -> bool {
    mode == KindsMode::On && is_progress(outcome, kind, needs_human)
}

fn is_progress(outcome: &str, kind: &str, needs_human: bool) -> bool {
    outcome == "reply" && kind == "progress" && !needs_human
}

impl Fleet {
    pub(super) fn reply_kinds_mode(&self) -> KindsMode {
        KindsMode::of(self.setting(&MODE_KEY).as_deref())
    }

    /// Whether the reply from `channel`/`thread` is a progress report kept from the agent that asked
    /// (see the module). In `observe`, one that would have been is logged and passed on as before.
    pub(super) fn hold_progress(&self, channel: &str, thread: &str, outcome: &str, kind: &str, needs_human: bool) -> bool {
        if !is_progress(outcome, kind, needs_human) {
            return false;
        }
        let mode = self.reply_kinds_mode();
        match mode {
            KindsMode::On => rlog("info", &format!("reply kinds: a progress reply from {channel}:{thread} is posted, not delivered")),
            KindsMode::Observe => {
                rlog("info", &format!("reply kinds (observe): a progress reply from {channel}:{thread} would not have been delivered"))
            }
            KindsMode::Off => {}
        }
        held(mode, outcome, kind, needs_human)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_progress_reply_is_held_and_only_when_on() {
        assert!(held(KindsMode::On, "reply", "progress", false));
        assert!(!held(KindsMode::Observe, "reply", "progress", false));
        assert!(!held(KindsMode::Off, "reply", "progress", false));
        // needs_human always wakes
        assert!(!held(KindsMode::On, "reply", "progress", true));
        for kind in ["question", "done", ""] {
            assert!(!held(KindsMode::On, "reply", kind, false), "{kind}");
        }
        // Dead ends are not replies
        assert!(!held(KindsMode::On, "no_reply", "progress", false));
    }
}
