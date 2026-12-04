//! How scheduled tasks look in Slack: the list (`schedules`) and every notice a run posts, laid out
//! as Block Kit. `rich_text` is used for the words because it is taken as it is — no markup to
//! escape, bold that holds next to Japanese, links with readable words instead of bare URLs — and a
//! `context` block carries the IDs people only need when they look into a run.

use serde_json::{Value, json};

/// One piece of a line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Seg {
    Text(String),
    Bold(String),
    /// A folder or other literal, set in code style.
    Code(String),
    Link { url: String, text: String },
    Channel(String),
}

pub fn text(s: impl Into<String>) -> Seg {
    Seg::Text(s.into())
}

pub fn bold(s: impl Into<String>) -> Seg {
    Seg::Bold(s.into())
}

pub fn link(url: impl Into<String>, s: impl Into<String>) -> Seg {
    Seg::Link { url: url.into(), text: s.into() }
}

pub fn channel(id: impl Into<String>) -> Seg {
    Seg::Channel(id.into())
}

impl Seg {
    fn element(&self) -> Value {
        match self {
            Seg::Text(t) => json!({"type": "text", "text": t}),
            Seg::Bold(t) => json!({"type": "text", "text": t, "style": {"bold": true}}),
            Seg::Code(t) => json!({"type": "text", "text": t, "style": {"code": true}}),
            Seg::Link { url, text } => json!({"type": "link", "url": url, "text": text}),
            Seg::Channel(id) => json!({"type": "channel", "channel_id": id}),
        }
    }

    /// The words as a notification shows them.
    fn plain(&self) -> String {
        match self {
            Seg::Text(t) | Seg::Bold(t) | Seg::Code(t) => t.clone(),
            Seg::Link { text, .. } => text.clone(),
            Seg::Channel(id) => format!("<#{id}>"),
        }
    }
}

impl Item {
    /// The task on one line, for an agent (links keep their URL).
    pub fn line(&self) -> String {
        let seg = |s: &Seg| match s {
            Seg::Link { url, text } => format!("{text} ({url})"),
            other => other.plain(),
        };
        let fields: Vec<String> =
            self.fields.iter().map(|(l, v)| format!("{l}: {}", v.iter().map(seg).collect::<String>())).collect();
        let state = if self.state.is_empty() { String::new() } else { format!(" {}", self.state) };
        format!("{}{state} — {} — {}", self.name, fields.join("; "), self.foot)
    }
}

fn plain(line: &[Seg]) -> String {
    line.iter().map(Seg::plain).collect()
}

/// A line as a `rich_text_section`. Slack refuses an empty text element, so those are left out.
fn section(line: &[Seg]) -> Value {
    let kept = line.iter().filter(|s| !matches!(s, Seg::Text(t) | Seg::Bold(t) | Seg::Code(t) if t.is_empty()));
    json!({"type": "rich_text_section", "elements": kept.map(Seg::element).collect::<Vec<_>>()})
}

fn foot(s: &str) -> Value {
    json!({"type": "context", "elements": [{"type": "plain_text", "text": s, "emoji": true}]})
}

/// Text with Slack's `<#C…>` and `<url|words>` in it, as pieces: the fixed reasons carry them.
pub fn segs_of(s: &str) -> Vec<Seg> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(start) = rest.find('<') {
        let Some(len) = rest[start..].find('>') else { break };
        let inner = &rest[start + 1..start + len];
        let seg = if let Some(id) = inner.strip_prefix('#') {
            Some(channel(id.split('|').next().unwrap_or(id)))
        } else if inner.starts_with("http") {
            let (url, words) = inner.split_once('|').unwrap_or((inner, inner));
            Some(link(url, words))
        } else {
            None
        };
        match seg {
            Some(seg) => {
                if start > 0 {
                    out.push(text(&rest[..start]));
                }
                out.push(seg);
            }
            None => out.push(text(&rest[..start + len + 1])),
        }
        rest = &rest[start + len + 1..];
    }
    if !rest.is_empty() {
        out.push(text(rest));
    }
    out
}

/// A one-off post about a run: a first line (the task's name in bold), more lines, maybe the
/// instruction quoted, and the IDs small at the bottom.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Notice {
    pub lines: Vec<Vec<Seg>>,
    /// The instruction's first line, quoted.
    pub quote: Option<String>,
    /// A body in standard Markdown (a result), between the words and the IDs.
    pub markdown: Option<String>,
    pub foot: String,
}

impl Notice {
    /// The notification text.
    pub fn text(&self) -> String {
        let mut out: Vec<String> = self.lines.iter().map(|l| plain(l)).collect();
        if let Some(m) = &self.markdown {
            out.push(unmarked(m));
        }
        out.join("\n")
    }

    pub fn blocks(&self) -> Value {
        // One section with line breaks: separate sections could add a blank line between them
        let mut all = Vec::new();
        for (i, l) in self.lines.iter().enumerate() {
            if i > 0 {
                all.push(text("\n"));
            }
            all.extend(l.iter().cloned());
        }
        let mut rich = vec![section(&all)];
        if let Some(q) = &self.quote {
            rich.push(json!({"type": "rich_text_quote", "elements": [{"type": "text", "text": q}]}));
        }
        let mut blocks = vec![json!({"type": "rich_text", "elements": rich})];
        if let Some(m) = &self.markdown {
            blocks.push(json!({"type": "markdown", "text": m}));
        }
        if !self.foot.is_empty() {
            blocks.push(foot(&self.foot));
        }
        Value::Array(blocks)
    }
}

/// Standard Markdown with its marks taken out, for a notification: `**`, `__`, `#` headings,
/// and `- ` bullets as "・".
pub fn unmarked(md: &str) -> String {
    md.lines()
        .map(|l| {
            let l = l.replace("**", "").replace("__", "");
            let t = l.trim_start();
            let t = t.trim_start_matches('#').trim_start();
            match t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
                Some(rest) => format!("・{rest}"),
                None => t.to_string(),
            }
        })
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// One task in the list, with every place already turned into words and links.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Item {
    pub name: String,
    /// How it stands, after the name: "✅ 前回は終わりました", "⏸ 止めています".
    pub state: String,
    /// The instruction's first line.
    pub what: String,
    /// The fields, each a label and its value: when, where it runs, where it posts, the last run.
    pub fields: Vec<(String, Vec<Seg>)>,
    pub foot: String,
}

/// The longest a list post gets: Slack takes 50 blocks a message, a task takes 3.
const TASKS_PER_POST: usize = 15;

/// The list as posts: (notification text, blocks) for each, the heading on the first.
/// `sub` is a small line under the heading (what the list was narrowed to).
pub fn list_posts(heading: &str, sub: Option<&str>, items: &[Item]) -> Vec<(String, Value)> {
    let mut posts = Vec::new();
    for (n, chunk) in items.chunks(TASKS_PER_POST).enumerate() {
        let mut blocks = Vec::new();
        if n == 0 {
            blocks.push(json!({"type": "header", "text": {"type": "plain_text", "text": heading, "emoji": true}}));
            if let Some(sub) = sub {
                blocks.push(foot(sub));
            }
        }
        for (i, it) in chunk.iter().enumerate() {
            if i > 0 || n > 0 {
                blocks.push(json!({"type": "divider"}));
            }
            let mut head = vec![bold(&it.name)];
            if !it.state.is_empty() {
                head.push(text(format!("   {}", it.state)));
            }
            let mut rich = vec![section(&head)];
            if !it.what.is_empty() {
                rich.push(json!({"type": "rich_text_quote", "elements": [{"type": "text", "text": it.what}]}));
            }
            let rows: Vec<Value> = it
                .fields
                .iter()
                .map(|(label, value)| {
                    let mut l = vec![bold(format!("{label}: "))];
                    l.extend(value.iter().cloned());
                    section(&l)
                })
                .collect();
            rich.push(json!({"type": "rich_text_list", "style": "bullet", "indent": 0, "elements": rows}));
            blocks.push(json!({"type": "rich_text", "elements": rich}));
            if !it.foot.is_empty() {
                blocks.push(foot(&it.foot));
            }
        }
        let names: Vec<&str> = chunk.iter().map(|i| i.name.as_str()).collect();
        let names = names.join(&crate::t!(", ", "、"));
        let text = if n == 0 { format!("{heading}: {names}") } else { names };
        posts.push((text, Value::Array(blocks)));
    }
    if posts.is_empty() {
        posts.push((heading.to_string(), json!([{"type": "header", "text": {"type": "plain_text", "text": heading, "emoji": true}}])));
    }
    posts
}

/// The instruction's first line that says something, cut (with "…") to fit one line.
pub fn what_of(prompt: &str) -> String {
    let line = prompt.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
    let line = line.trim_start_matches(['#', '-', '*', '>', ' ']);
    crate::text::truncate_chars(line, 120)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slack_markup_in_a_reason_becomes_pieces() {
        assert_eq!(
            segs_of("<#C1> に投稿できませんでした"),
            vec![channel("C1"), text(" に投稿できませんでした")]
        );
        assert_eq!(
            segs_of("結果を出す <https://x/p1|スレッド> が消えていました"),
            vec![text("結果を出す "), link("https://x/p1", "スレッド"), text(" が消えていました")]
        );
        assert_eq!(segs_of("a < b"), vec![text("a < b")]);
        assert_eq!(segs_of("plain"), vec![text("plain")]);
    }

    #[test]
    fn the_blocks_are_what_slack_takes() {
        let n = Notice {
            lines: vec![vec![text("⚠️ "), bold("x"), text(" が失敗しました")], vec![text("理由: "), channel("C1")]],
            quote: Some("do it".into()),
            markdown: Some("**r**".into()),
            foot: "実行 ID S1-R1".into(),
        };
        let blocks: Vec<slack_morphism::prelude::SlackBlock> = serde_json::from_value(n.blocks()).unwrap();
        assert_eq!(blocks.len(), 3);
        let empty = Notice { lines: vec![vec![text(""), bold("x"), text("")]], ..Default::default() };
        assert!(!empty.blocks().to_string().contains(r#""text":"""#), "Slack refuses empty text: {}", empty.blocks());
        assert_eq!(n.text(), "⚠️ x が失敗しました\n理由: <#C1>\nr");
        assert_eq!(unmarked("## 天気\n- **晴れ**\n\n出どころ"), "天気\n・晴れ\n出どころ");
        let item = Item {
            name: "n".into(),
            state: String::new(),
            what: "w".into(),
            fields: vec![("いつ".into(), vec![text("毎日 09:00 JST")])],
            foot: "S1".into(),
        };
        let posts = list_posts("定期タスク(16件)", None, &vec![item; 16]);
        assert_eq!(posts.len(), 2);
        for (_, b) in &posts {
            let blocks: Vec<slack_morphism::prelude::SlackBlock> = serde_json::from_value(b.clone()).unwrap();
            assert!(blocks.len() <= 50);
        }
    }

    #[test]
    fn what_a_task_does_is_its_first_line() {
        assert_eq!(what_of("\n## 後日確認の見回り\n詳しく"), "後日確認の見回り");
        assert_eq!(what_of(&"あ".repeat(130)), format!("{}…", "あ".repeat(120)));
    }
}
