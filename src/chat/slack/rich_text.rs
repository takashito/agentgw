//! A post's words read from its **blocks**, for the posts whose `text` does not carry them.
//!
//! Slack fills `text` from what the person wrote, so it is all agentgw ever read. But some posts
//! reach Slack with blocks only — rich text pasted from a web page or an AI chat (bold lines,
//! lists, links), sent from a client that leaves `text` empty. Slack then stores the placeholder
//! [`PLACEHOLDER`] as `text`, both in the event and in `conversations.history` / `.replies`, and
//! the words, the mention included, are only in the `rich_text` block. Read as `text`, such a post
//! had no mention (so it was dropped) or arrived as that one English line.
//!
//! The text made here has the shape Slack gives `text`: `&`, `<` and `>` escaped, `<@U…>` for a
//! mention, `<url|label>` for a link, `*bold*`. So everything that reads `text` (the mention gate,
//! the gateway's routing, the envelope's escaping) reads it the same way.

use serde_json::Value;

/// What Slack stores as `text` when a post has blocks and no text of its own.
pub const PLACEHOLDER: &str = "This message contains interactive elements.";

/// Whether `text` says nothing of the post's own words, so its blocks should be read instead.
pub fn text_is_missing(text: Option<&str>) -> bool {
    text.is_none_or(|t| t.trim().is_empty() || t.trim() == PLACEHOLDER)
}

/// The words of a post's blocks, or `None` when they hold none (no blocks, or only kinds that
/// carry no text, such as images or buttons).
pub fn text_of_blocks(blocks: &Value) -> Option<String> {
    let mut out = String::new();
    for block in blocks.as_array().into_iter().flatten() {
        let start = out.len();
        match block["type"].as_str() {
            Some("rich_text") => elements(&block["elements"], &mut out),
            Some("section") | Some("header") => {
                push_text_object(&block["text"], &mut out);
                for f in block["fields"].as_array().into_iter().flatten() {
                    ensure_newline(&mut out);
                    push_text_object(f, &mut out);
                }
            }
            Some("context") => {
                for e in block["elements"].as_array().into_iter().flatten() {
                    if out.len() > start {
                        out.push(' ');
                    }
                    push_text_object(e, &mut out);
                }
            }
            Some("markdown") => out.push_str(&escape(block["text"].as_str().unwrap_or_default())),
            _ => {}
        }
        if out.len() > start {
            ensure_newline(&mut out);
        }
    }
    let text = out.trim_end().to_string();
    (!text.trim().is_empty()).then_some(text)
}

/// What the agent is handed for a post Slack stored as [`PLACEHOLDER`] whose blocks hold no words
/// either (buttons, a form, an image block). Not dropped: the agent learns there was a post it could
/// not read, and can ask for it again. For the agent, so English.
pub const NO_WORDS: &str = "[agentgw: this post reached Slack as interactive elements only \
(Slack shows its text as \"This message contains interactive elements.\"), and agentgw could not \
read any words from it. Ask the person to post it again as plain text.]";

/// The `text` to use for a post, or `None` to keep its own. Its own is kept when it has words. When
/// it is missing, the blocks' words; when they hold none either and Slack stored its placeholder,
/// [`NO_WORDS`]. An empty text with no words in the blocks (an image-only post) keeps its empty text.
pub fn post_text(text: Option<&str>, blocks: &Value) -> Option<String> {
    if !text_is_missing(text) {
        return None;
    }
    text_of_blocks(blocks).or_else(|| (text.map(str::trim) == Some(PLACEHOLDER)).then(|| NO_WORDS.to_string()))
}

/// The elements of a `rich_text` block: sections, lists, code blocks and quotes, one after another.
fn elements(list: &Value, out: &mut String) {
    for el in list.as_array().into_iter().flatten() {
        match el["type"].as_str() {
            // A header is what Slack makes of a quoted `##` heading
            Some("rich_text_section") | Some("rich_text_header") => {
                ensure_line_start(out);
                inline(&el["elements"], out);
            }
            Some("rich_text_list") => {
                ensure_newline(out);
                let ordered = el["style"].as_str() == Some("ordered");
                let indent = el["indent"].as_u64().unwrap_or(0) as usize;
                let offset = el["offset"].as_u64().unwrap_or(0);
                for (i, item) in el["elements"].as_array().into_iter().flatten().enumerate() {
                    ensure_newline(out);
                    out.push_str(&"    ".repeat(indent));
                    if ordered {
                        out.push_str(&format!("{}. ", offset + i as u64 + 1));
                    } else {
                        out.push_str("• ");
                    }
                    inline(&item["elements"], out);
                    ensure_newline(out);
                }
            }
            Some("rich_text_preformatted") => {
                ensure_newline(out);
                out.push_str("```\n");
                inline(&el["elements"], out);
                ensure_newline(out);
                out.push_str("```\n");
            }
            Some("rich_text_quote") => {
                ensure_newline(out);
                let mut quoted = String::new();
                inline(&el["elements"], &mut quoted);
                for line in quoted.trim_end_matches('\n').split('\n') {
                    out.push_str("> ");
                    out.push_str(line);
                    out.push('\n');
                }
            }
            _ => {}
        }
    }
}

/// The inline pieces of one section, list item, code block or quote.
fn inline(list: &Value, out: &mut String) {
    for e in list.as_array().into_iter().flatten() {
        match e["type"].as_str() {
            Some("text") => out.push_str(&styled(&escape(e["text"].as_str().unwrap_or_default()), &e["style"])),
            Some("link") => {
                let url = escape(e["url"].as_str().unwrap_or_default());
                let label = e["text"].as_str().map(escape).filter(|l| !l.is_empty());
                let link = match label {
                    Some(l) if l != url => format!("<{url}|{l}>"),
                    _ => format!("<{url}>"),
                };
                out.push_str(&styled(&link, &e["style"]));
            }
            Some("user") => out.push_str(&format!("<@{}>", e["user_id"].as_str().unwrap_or_default())),
            Some("usergroup") => out.push_str(&format!("<!subteam^{}>", e["usergroup_id"].as_str().unwrap_or_default())),
            Some("channel") => out.push_str(&format!("<#{}>", e["channel_id"].as_str().unwrap_or_default())),
            Some("broadcast") => out.push_str(&format!("<!{}>", e["range"].as_str().unwrap_or("here"))),
            Some("emoji") => match e["unicode"].as_str().and_then(unicode_of) {
                Some(c) => out.push_str(&c),
                None => out.push_str(&format!(":{}:", e["name"].as_str().unwrap_or_default())),
            },
            Some("date") => out.push_str(&escape(e["fallback"].as_str().unwrap_or_default())),
            Some("color") => out.push_str(&escape(e["value"].as_str().unwrap_or_default())),
            _ => {}
        }
    }
}

/// `*bold*`, `_italic_`, `~strike~` and `` `code` `` around a piece, as Slack writes them in `text`.
/// Whitespace at either end stays outside the marks (`*bold *` would not read as bold).
fn styled(piece: &str, style: &Value) -> String {
    let on = |k: &str| style[k].as_bool() == Some(true);
    let core = piece.trim();
    if core.is_empty() {
        return piece.to_string();
    }
    let mut marked = core.to_string();
    for (key, mark) in [("code", "`"), ("strike", "~"), ("italic", "_"), ("bold", "*")] {
        if on(key) {
            marked = format!("{mark}{marked}{mark}");
        }
    }
    let lead = &piece[..piece.len() - piece.trim_start().len()];
    let trail = &piece[piece.trim_end().len()..];
    format!("{lead}{marked}{trail}")
}

/// A section/header/context text object (`{"type": "mrkdwn" | "plain_text", "text": …}`), or an
/// image in a context block (no words).
fn push_text_object(t: &Value, out: &mut String) {
    match t["type"].as_str() {
        // mrkdwn is already in `text`'s shape; plain text is not escaped yet
        Some("mrkdwn") => out.push_str(t["text"].as_str().unwrap_or_default()),
        Some("plain_text") => out.push_str(&escape(t["text"].as_str().unwrap_or_default())),
        _ => {}
    }
}

/// Slack's own escaping of `text`: only these three.
fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// An emoji's `unicode` (`1f44d` or `1f469-200d-1f4bb`) as the character itself.
fn unicode_of(code: &str) -> Option<String> {
    code.split('-').map(|h| u32::from_str_radix(h, 16).ok().and_then(char::from_u32)).collect()
}

fn ensure_newline(out: &mut String) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

/// A new section starts on its own line, unless the last one already ended with a newline.
fn ensure_line_start(out: &mut String) {
    ensure_newline(out);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The shape of the post that went unread (cut down): a mention, an ask, pasted rich text with
    /// links in square brackets, a bold heading, then a bulleted list with bold leads.
    fn pasted_post() -> Value {
        json!([{
            "type": "rich_text",
            "block_id": "s4Fvn",
            "elements": [
                {"type": "rich_text_section", "elements": [
                    {"type": "user", "user_id": "U_BOT"},
                    {"type": "text", "text": " translate the text below and make a glossary\n"},
                    {"type": "text", "text": "\n"},
                    {"type": "text", "text": ""},
                    {"type": "text", "text": "\n"},
                    {"type": "text", "text": "PuraStat is a self-assembling peptide gel. ["},
                    {"type": "link", "url": "https://example.com/a", "text": "1", "style": {"underline": true}},
                    {"type": "text", "text": ", "},
                    {"type": "link", "url": "https://example.com/b", "text": "2", "style": {"underline": true}},
                    {"type": "text", "text": "]"},
                    {"type": "text", "text": "\n"},
                    {"type": "text", "text": "Clinical Applications", "style": {"bold": true, "italic": false}},
                    {"type": "text", "text": "\n"}
                ]},
                {"type": "rich_text_list", "style": "bullet", "indent": 0, "elements": [
                    {"type": "rich_text_section", "elements": [
                        {"type": "text", "text": "Endoscopic bleeding control:", "style": {"bold": true}},
                        {"type": "text", "text": " used for oozing <1 mm & small vessels."}
                    ]},
                    {"type": "rich_text_section", "elements": [
                        {"type": "text", "text": "Surgery", "style": {"bold": true}}
                    ]}
                ]}
            ]
        }])
    }

    #[test]
    fn a_pasted_rich_text_post_reads_as_its_words() {
        let text = text_of_blocks(&pasted_post()).unwrap();
        assert_eq!(
            text,
            "<@U_BOT> translate the text below and make a glossary\n\n\n\
             PuraStat is a self-assembling peptide gel. [<https://example.com/a|1>, <https://example.com/b|2>]\n\
             *Clinical Applications*\n\
             • *Endoscopic bleeding control:* used for oozing &lt;1 mm &amp; small vessels.\n\
             • *Surgery*"
        );
    }

    #[test]
    fn the_mention_in_the_blocks_is_one_the_gate_reads() {
        let text = text_of_blocks(&pasted_post()).unwrap();
        assert!(crate::bridge::command::Message::new(&text, Some("U_BOT")).mentions_bot(), "{text}");
    }

    #[test]
    fn only_a_missing_text_is_replaced() {
        let blocks = pasted_post();
        assert!(post_text(Some(PLACEHOLDER), &blocks).is_some());
        assert!(post_text(Some(""), &blocks).is_some());
        assert!(post_text(None, &blocks).is_some());
        assert_eq!(post_text(Some("<@U_BOT> hello"), &blocks), None, "a post's own text is kept");
        assert_eq!(post_text(Some(""), &json!([])), None, "an image-only post keeps its empty text");
        assert_eq!(post_text(Some(PLACEHOLDER), &json!([])).as_deref(), Some(NO_WORDS), "not dropped: the agent is told");
        assert_eq!(
            post_text(Some(PLACEHOLDER), &json!([{"type": "actions", "elements": [{"type": "button"}]}])).as_deref(),
            Some(NO_WORDS)
        );
    }

    #[test]
    fn ordered_lists_code_and_quotes_keep_their_shape() {
        let blocks = json!([{"type": "rich_text", "elements": [
            {"type": "rich_text_list", "style": "ordered", "indent": 0, "elements": [
                {"type": "rich_text_section", "elements": [{"type": "text", "text": "one"}]},
                {"type": "rich_text_section", "elements": [{"type": "text", "text": "two"}]}
            ]},
            {"type": "rich_text_list", "style": "bullet", "indent": 1, "elements": [
                {"type": "rich_text_section", "elements": [{"type": "text", "text": "nested"}]}
            ]},
            {"type": "rich_text_preformatted", "elements": [{"type": "text", "text": "a < b"}]},
            {"type": "rich_text_quote", "elements": [{"type": "text", "text": "said\nthis"}]},
            {"type": "rich_text_section", "elements": [
                {"type": "emoji", "name": "thumbsup", "unicode": "1f44d"},
                {"type": "text", "text": " "},
                {"type": "emoji", "name": "custom-one"},
                {"type": "text", "text": " "},
                {"type": "broadcast", "range": "here"},
                {"type": "text", "text": " "},
                {"type": "channel", "channel_id": "C1"},
                {"type": "text", "text": " "},
                {"type": "link", "url": "https://example.com"},
                {"type": "text", "text": " x ", "style": {"code": true}}
            ]}
        ]}]);
        assert_eq!(
            text_of_blocks(&blocks).unwrap(),
            "1. one\n2. two\n    • nested\n```\na &lt; b\n```\n> said\n> this\n👍 :custom-one: <!here> <#C1> <https://example.com> `x`"
        );
    }

    #[test]
    fn section_and_context_blocks_are_read_too() {
        let blocks = json!([
            {"type": "header", "text": {"type": "plain_text", "text": "Title <x>"}},
            {"type": "section", "text": {"type": "mrkdwn", "text": "*body* <https://e.com|e>"}},
            {"type": "context", "elements": [{"type": "image", "image_url": "u"}, {"type": "mrkdwn", "text": "note"}]},
            {"type": "actions", "elements": [{"type": "button", "text": {"type": "plain_text", "text": "Go"}}]}
        ]);
        assert_eq!(text_of_blocks(&blocks).unwrap(), "Title &lt;x&gt;\n*body* <https://e.com|e>\nnote");
    }
}
