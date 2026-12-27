//! The one place a quiet run's output stops: [`Quiet`] wraps the real chat and drops every call for a
//! quiet run's channel ([`super::is_quiet`]) — a scheduled task's run with no Slack thread. Posts get a
//! made-up timestamp so the callers carry on as if they had posted; reads find nothing. Calls for any
//! other channel go through unchanged.

use super::{Chat, ChatRef, FetchedMsg, MessageAt, Presence, UserBrief, is_quiet};
use async_trait::async_trait;
use std::path::Path;

pub struct Quiet {
    inner: ChatRef,
}

impl Quiet {
    pub fn wrap(inner: ChatRef) -> ChatRef {
        std::sync::Arc::new(Quiet { inner })
    }

    fn ts(&self) -> String {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        super::made_up_ts(now)
    }
}

#[async_trait]
impl Chat for Quiet {
    async fn post_message(&self, channel: &str, text: &str, thread_ts: Option<&str>) -> Result<String, String> {
        if is_quiet(channel) {
            return Ok(self.ts());
        }
        self.inner.post_message(channel, text, thread_ts).await
    }
    async fn post_message_no_unfurl(&self, channel: &str, text: &str, thread_ts: Option<&str>) -> Result<String, String> {
        if is_quiet(channel) {
            return Ok(self.ts());
        }
        self.inner.post_message_no_unfurl(channel, text, thread_ts).await
    }
    async fn post_markdown(&self, channel: &str, text: &str, thread_ts: Option<&str>) -> Result<String, String> {
        if is_quiet(channel) {
            return Ok(self.ts());
        }
        self.inner.post_markdown(channel, text, thread_ts).await
    }
    async fn post_blocks(&self, channel: &str, text: &str, blocks: serde_json::Value, thread_ts: Option<&str>) -> Result<String, String> {
        if is_quiet(channel) {
            return Ok(self.ts());
        }
        self.inner.post_blocks(channel, text, blocks, thread_ts).await
    }
    async fn update_message(&self, channel: &str, ts: &str, text: &str) -> Result<(), String> {
        if is_quiet(channel) {
            return Ok(());
        }
        self.inner.update_message(channel, ts, text).await
    }
    async fn update_markdown(&self, channel: &str, ts: &str, text: &str) -> Result<(), String> {
        if is_quiet(channel) {
            return Ok(());
        }
        self.inner.update_markdown(channel, ts, text).await
    }
    async fn update_blocks(&self, channel: &str, ts: &str, text: &str, blocks: serde_json::Value) -> Result<(), String> {
        if is_quiet(channel) {
            return Ok(());
        }
        self.inner.update_blocks(channel, ts, text, blocks).await
    }
    async fn delete_message(&self, channel: &str, ts: &str) -> Result<(), String> {
        if is_quiet(channel) {
            return Ok(());
        }
        self.inner.delete_message(channel, ts).await
    }
    async fn add_reaction(&self, channel: &str, ts: &str, emoji: &str) -> Result<(), String> {
        if is_quiet(channel) {
            return Ok(());
        }
        self.inner.add_reaction(channel, ts, emoji).await
    }
    async fn remove_reaction(&self, channel: &str, ts: &str, emoji: &str) -> Result<(), String> {
        if is_quiet(channel) {
            return Ok(());
        }
        self.inner.remove_reaction(channel, ts, emoji).await
    }
    async fn flip_to_received(&self, channel: &str, message_ts: &str, ack: &str) {
        if !is_quiet(channel) {
            self.inner.flip_to_received(channel, message_ts, ack).await
        }
    }
    async fn post_perm_prompt(&self, channel: &str, thread_ts: &str, req_id: &str, tool_name: &str, tool_input: &serde_json::Value) -> Result<String, String> {
        if is_quiet(channel) {
            return Ok(self.ts());
        }
        self.inner.post_perm_prompt(channel, thread_ts, req_id, tool_name, tool_input).await
    }
    async fn post_questions(&self, channel: &str, thread_ts: &str, req_id: &str, questions: &[crate::agent::Question]) -> Result<String, String> {
        if is_quiet(channel) {
            return Ok(self.ts());
        }
        self.inner.post_questions(channel, thread_ts, req_id, questions).await
    }
    async fn post_confirmation(&self, channel: &str, thread_ts: &str, req_id: &str, c: &crate::agent::confirmation::Confirmation) -> Result<String, String> {
        if is_quiet(channel) {
            return Ok(self.ts());
        }
        self.inner.post_confirmation(channel, thread_ts, req_id, c).await
    }
    async fn post_dialog_prompt(&self, channel: &str, thread_ts: &str, req_id: &str, dialog: &crate::agent::Dialog) -> Result<String, String> {
        if is_quiet(channel) {
            return Ok(self.ts());
        }
        self.inner.post_dialog_prompt(channel, thread_ts, req_id, dialog).await
    }
    async fn open_dm(&self, user_id: &str) -> Result<String, String> {
        self.inner.open_dm(user_id).await
    }
    async fn history(&self, channel: &str, limit: u16) -> Result<Vec<FetchedMsg>, String> {
        if is_quiet(channel) {
            return Ok(Vec::new());
        }
        self.inner.history(channel, limit).await
    }
    async fn replies(&self, channel: &str, thread_ts: &str, limit: u16) -> Result<Vec<FetchedMsg>, String> {
        if is_quiet(channel) {
            return Ok(Vec::new());
        }
        self.inner.replies(channel, thread_ts, limit).await
    }
    async fn newer_in_thread(&self, channel: &str, thread_ts: &str, after_ts: &str, limit: u16) -> Result<usize, String> {
        if is_quiet(channel) {
            return Ok(0);
        }
        self.inner.newer_in_thread(channel, thread_ts, after_ts, limit).await
    }
    async fn thread_posts(&self, channel: &str, thread_ts: &str) -> Result<Vec<FetchedMsg>, String> {
        if is_quiet(channel) {
            return Ok(Vec::new());
        }
        self.inner.thread_posts(channel, thread_ts).await
    }
    async fn parent_thread_of(&self, channel: &str, ts: &str) -> Option<String> {
        if is_quiet(channel) {
            return None;
        }
        self.inner.parent_thread_of(channel, ts).await
    }
    async fn message_at(&self, channel: &str, ts: &str) -> Option<MessageAt> {
        if is_quiet(channel) {
            return None;
        }
        self.inner.message_at(channel, ts).await
    }
    async fn thread_root_gone(&self, channel: &str, thread_ts: &str) -> bool {
        if is_quiet(channel) {
            return false;
        }
        self.inner.thread_root_gone(channel, thread_ts).await
    }
    async fn publish_home(&self, user: &str, view: serde_json::Value) -> Result<(), String> {
        self.inner.publish_home(user, view).await
    }
    async fn has_message(&self, channel: &str, ts: &str) -> Option<bool> {
        if is_quiet(channel) {
            return Some(false);
        }
        self.inner.has_message(channel, ts).await
    }
    async fn get_permalink(&self, channel: &str, ts: &str) -> Result<String, String> {
        if is_quiet(channel) {
            return Err("a scheduled run with no Slack thread has no links".into());
        }
        self.inner.get_permalink(channel, ts).await
    }
    async fn channel_display_name(&self, channel: &str) -> Option<String> {
        if is_quiet(channel) {
            return None;
        }
        self.inner.channel_display_name(channel).await
    }
    async fn channel_info(&self, channel: &str) -> Result<(String, String, String), String> {
        if is_quiet(channel) {
            return Err("a scheduled run with no Slack thread has no channel".into());
        }
        self.inner.channel_info(channel).await
    }
    async fn channel_state(&self, channel: &str) -> super::ChannelState {
        self.inner.channel_state(channel).await
    }
    async fn channel_has_member(&self, channel: &str, user: &str) -> Option<bool> {
        self.inner.channel_has_member(channel, user).await
    }
    async fn set_channel_topic(&self, channel: &str, topic: &str) -> Result<(), String> {
        self.inner.set_channel_topic(channel, topic).await
    }
    async fn set_channel_purpose(&self, channel: &str, purpose: &str) -> Result<(), String> {
        self.inner.set_channel_purpose(channel, purpose).await
    }
    async fn delete_change_notices(&self, channel: &str) -> Result<usize, String> {
        self.inner.delete_change_notices(channel).await
    }
    async fn create_channel(&self, name: &str) -> Result<String, String> {
        self.inner.create_channel(name).await
    }
    async fn join_channel(&self, channel: &str) -> Result<(), String> {
        self.inner.join_channel(channel).await
    }
    async fn invite_to_channel(&self, channel: &str, user: &str) -> Result<(), String> {
        self.inner.invite_to_channel(channel, user).await
    }
    async fn user_brief(&self, user: &str) -> Result<UserBrief, String> {
        self.inner.user_brief(user).await
    }
    async fn find_users(&self, name: &str) -> Result<Vec<UserBrief>, String> {
        self.inner.find_users(name).await
    }
    async fn bot_channels(&self) -> Result<Vec<(String, String)>, String> {
        self.inner.bot_channels().await
    }
    async fn is_member(&self, channel: &str) -> Result<bool, String> {
        if is_quiet(channel) {
            return Ok(true);
        }
        self.inner.is_member(channel).await
    }
    async fn channel_gone(&self, channel: &str) -> bool {
        if is_quiet(channel) {
            return false;
        }
        self.inner.channel_gone(channel).await
    }
    async fn user_display_name(&self, user: &str) -> Option<String> {
        self.inner.user_display_name(user).await
    }
    async fn auth_test(&self) -> Result<(String, Option<String>), String> {
        self.inner.auth_test().await
    }
    async fn resolve_bot_id(&self, user_id: &str) -> Result<Option<String>, String> {
        self.inner.resolve_bot_id(user_id).await
    }
    async fn file_info(&self, file_id: &str) -> Result<(String, String, u64), String> {
        self.inner.file_info(file_id).await
    }
    async fn download_to(&self, url: &str, dest: &Path) -> Result<(), String> {
        self.inner.download_to(url, dest).await
    }
    async fn download_attachment(&self, file_id: &str, state_dir: &Path) -> Result<String, String> {
        self.inner.download_attachment(file_id, state_dir).await
    }
    async fn upload_file(&self, channel: &str, thread_ts: Option<&str>, path: &Path) -> Result<String, String> {
        if is_quiet(channel) {
            return Ok(String::new());
        }
        self.inner.upload_file(channel, thread_ts, path).await
    }
    async fn set_presence(&self, channel: &str, thread_ts: &str, presence: Presence) -> Result<(), String> {
        if is_quiet(channel) {
            return Ok(());
        }
        self.inner.set_presence(channel, thread_ts, presence).await
    }
    async fn rename_session(&self, channel: &str, thread_ts: &str, title: &str) -> Result<(), String> {
        if is_quiet(channel) {
            return Ok(());
        }
        self.inner.rename_session(channel, thread_ts, title).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::fake::FakeChat;

    #[tokio::test]
    async fn nothing_for_a_quiet_run_reaches_the_chat() {
        let fake = std::sync::Arc::new(FakeChat::default());
        let chat = Quiet::wrap(fake.clone());
        let q = crate::chat::quiet_channel("S12-R5");
        assert!(chat.post_markdown(&q, "result", Some("1.0")).await.is_ok());
        assert!(chat.add_reaction(&q, "1.0", "eyes").await.is_ok());
        assert!(chat.set_presence(&q, "1.0", Presence::Working).await.is_ok());
        assert!(chat.replies(&q, "1.0", 10).await.unwrap().is_empty());
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
        chat.post_markdown("C1", "hello", None).await.unwrap();
        assert_eq!(fake.calls().len(), 1, "other channels go through");
    }

    #[test]
    fn quiet_channels_cannot_be_slack_ids() {
        assert!(crate::chat::is_quiet("QS12-R5"));
        assert!(!crate::chat::is_quiet("C0BLVR6TJHW"));
        assert!(!crate::chat::is_quiet("Q0BLVR6TJHW"), "no dash, so not a quiet run");
    }
}
