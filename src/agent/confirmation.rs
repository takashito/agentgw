//! What an MCP server asks a person in the middle of a tool call (MCP calls it an elicitation):
//! a message, and a form of fields to fill, or a link to open.
//!
//! Claude Code hands it over through its `Elicitation` hook before drawing its own screen, and
//! takes the answer back the same way. **It does not check the answer against the form**
//! (measured on 2.1.358: a value that was not among the choices went to the server as it was), so
//! what a person wrote is checked here ([`Confirmation::answer`]).

use serde_json::{Map, Value, json};

/// One confirmation, as the server asked it.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Confirmation {
    /// The server's name in Claude Code's settings.
    pub server: String,
    /// The server's own words.
    pub message: String,
    /// The tool call it came up in, for the reader: the tool's name and what it was given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call: Option<(String, String)>,
    /// The page it asks to open, in place of a form.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<Field>,
    /// The form asks for something this cannot show: it can only be turned down.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unreadable: bool,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Field {
    pub key: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    pub required: bool,
    pub kind: Kind,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Kind {
    /// Pick one.
    One(Vec<Choice>),
    /// Tick any number, within the bounds the server set.
    Many { choices: Vec<Choice>, min: usize, max: Option<usize> },
    Text { format: String, min: usize, max: Option<usize> },
    Number { whole: bool, min: Option<f64>, max: Option<f64> },
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Choice {
    /// What goes back to the server.
    pub value: Value,
    /// The server's name for it.
    pub title: String,
}

/// What a person put into one field, as the chat hands it over.
#[derive(Clone, Debug, PartialEq)]
pub enum Given {
    Nothing,
    Picks(Vec<usize>),
    Text(String),
}

/// A form a chat message can hold: more choices, or more fields, than this are not shown.
const CHOICES_MAX: usize = 100;
const FIELDS_MAX: usize = 12;

/// How Google's servers name the answers of their permission form, in words. The names are
/// Google's (its guide to confirmations for MCP clients); the server's own titles are English.
/// (value, the title it comes with, the words for it, what it does from then on)
fn permission_words(c: &Choice) -> Option<(String, String)> {
    let known = |value: &str, title: &str| c.value.as_str() == Some(value) || (c.value.is_null() && c.title == title);
    let none = String::new;
    Some(if known("ALLOW_ONCE", "Allow once") {
        (crate::t!("Allow once", "今回だけ許可"), none())
    } else if known("DENY_ONCE", "Don't allow") {
        (crate::t!("Don't allow", "許可しない"), none())
    } else if known("ALLOW_TOOL_ALWAYS", "Always allow this tool") {
        (
            crate::t!("Always allow this tool", "この操作は今後も許可"),
            crate::t!("it is not asked about again", "この操作を次から聞かずに行います"),
        )
    } else if known("ALLOW_AUDIENCE_ALWAYS", "Always allow for these recipients") {
        (
            crate::t!("Always allow for these recipients", "この宛先なら今後も許可"),
            crate::t!("it is not asked about again for the same recipients", "同じ宛先なら次から聞かずに行います"),
        )
    } else if known("ALLOW_RESOURCE_ALWAYS", "") {
        (
            crate::t!("Always allow for these items", "この対象なら今後も許可"),
            crate::t!("it is not asked about again for the same items", "同じファイルやメールなら次から聞かずに行います"),
        )
    } else if known("ALLOW_OWNER_ALWAYS", "") {
        (
            crate::t!("Always allow for these owners", "この持ち主の物なら今後も許可"),
            crate::t!("it is not asked about again for the same owners' items", "同じ持ち主の物なら次から聞かずに行います"),
        )
    } else {
        return None;
    })
}

impl Choice {
    /// Its name for a person, in the language in scope.
    pub fn label(&self) -> String {
        match &self.value {
            Value::Bool(true) => crate::t!("Yes", "はい"),
            Value::Bool(false) => crate::t!("No", "いいえ"),
            _ => permission_words(self).map_or_else(|| self.title.clone(), |(l, _)| l),
        }
    }

    /// It refuses a permission.
    pub fn denies(&self) -> bool {
        self.value.as_str() == Some("DENY_ONCE") || (self.value.is_null() && self.title == "Don't allow")
    }

    /// What choosing it means later on, empty when there is nothing to add.
    pub fn note(&self) -> String {
        permission_words(self).map(|(_, n)| n).unwrap_or_default()
    }
}

impl Field {
    pub fn choices(&self) -> &[Choice] {
        match &self.kind {
            Kind::One(c) | Kind::Many { choices: c, .. } => c,
            _ => &[],
        }
    }

    /// What to write, or how many to tick, in the language in scope. Empty when anything goes.
    pub fn hint(&self) -> String {
        let num = |n: &f64| n.to_string();
        match &self.kind {
            Kind::One(_) => String::new(),
            Kind::Many { min, max, .. } => match (*min, max) {
                (0 | 1, None) => crate::t!("Choose any number", "いくつでも選べます"),
                (n, None) => crate::t!("Choose {n} or more", "{n}個以上選びます"),
                (0, Some(m)) => crate::t!("Choose up to {m}", "{m}個まで選べます"),
                (n, Some(m)) => crate::t!("Choose {n} to {m}", "{n}〜{m}個選びます"),
            },
            Kind::Number { whole, min, max } => {
                let kind = if *whole { crate::t!("A whole number", "整数") } else { crate::t!("A number", "数字") };
                match (min.as_ref().map(num), max.as_ref().map(num)) {
                    (Some(a), Some(b)) => crate::t!("{kind}, {a} to {b}", "{kind}({a}〜{b})"),
                    (Some(a), None) => crate::t!("{kind}, {a} or more", "{kind}({a}以上)"),
                    (None, Some(b)) => crate::t!("{kind}, up to {b}", "{kind}({b}以下)"),
                    (None, None) => kind,
                }
            }
            Kind::Text { format, min, max } => {
                let what = match format.as_str() {
                    "email" => crate::t!("An email address", "メールアドレス"),
                    "uri" => crate::t!("A web address (https://\u{2026})", "Web のアドレス(https://\u{2026})"),
                    "date" => crate::t!("A date, like 2026-01-31", "日付(例: 2026-01-31)"),
                    "date-time" => crate::t!("A date and time, like 2026-01-31T09:00:00+09:00", "日時(例: 2026-01-31T09:00:00+09:00)"),
                    _ => String::new(),
                };
                let size = match (*min, max) {
                    (0 | 1, None) => String::new(),
                    (n, None) => crate::t!("{n} characters or more", "{n}文字以上"),
                    (0 | 1, Some(m)) => crate::t!("Up to {m} characters", "{m}文字まで"),
                    (n, Some(m)) => crate::t!("{n} to {m} characters", "{n}〜{m}文字"),
                };
                [what, size].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" \u{b7} ")
            }
        }
    }

    /// What is wrong with something written that does not fit.
    fn misfit(&self) -> String {
        let hint = self.hint();
        crate::t!("what goes here is: {hint}", "ここに入れられるのは「{hint}」です")
    }

    /// The value for the server, `None` for a field left out, or what is wrong with it in words.
    fn value(&self, given: &Given) -> Result<Option<Value>, String> {
        let picks = |given: &Given| match given {
            Given::Picks(p) => p.iter().filter_map(|i| self.choices().get(*i)).map(|c| c.value.clone()).collect(),
            _ => Vec::new(),
        };
        let written = match given {
            Given::Text(t) => t.trim(),
            _ => "",
        };
        let missing = |choose: bool| {
            if !self.required {
                return Ok(None);
            }
            Err(if choose { crate::t!("nothing is chosen yet", "まだ選んでいません") } else { crate::t!("nothing is written yet", "まだ書いていません") })
        };
        match &self.kind {
            Kind::One(_) => match picks(given).into_iter().next() {
                Some(v) => Ok(Some(v)),
                None => missing(true),
            },
            Kind::Many { min, max, .. } => {
                let p = picks(given);
                if p.is_empty() && (*min > 0 || !self.required) {
                    return missing(true);
                }
                if p.len() < *min || max.is_some_and(|m| p.len() > m) {
                    return Err(self.hint());
                }
                Ok(Some(Value::Array(p)))
            }
            Kind::Text { .. } | Kind::Number { .. } if written.is_empty() => missing(false),
            Kind::Number { whole, min, max } => {
                let n: f64 = written.parse().map_err(|_| self.misfit())?;
                if !n.is_finite() || (*whole && n.fract() != 0.0) || min.is_some_and(|m| n < m) || max.is_some_and(|m| n > m) {
                    return Err(self.misfit());
                }
                Ok(Some(if *whole { json!(n as i64) } else { json!(n) }))
            }
            Kind::Text { format, min, max } => {
                let size = written.chars().count();
                let fits = match format.as_str() {
                    "email" => written.split_once('@').is_some_and(|(a, b)| !a.is_empty() && b.contains('.')) && !written.contains(char::is_whitespace),
                    "uri" => written.split_once("://").is_some_and(|(a, b)| !a.is_empty() && !b.is_empty()) && !written.contains(char::is_whitespace),
                    "date" => chrono::NaiveDate::parse_from_str(written, "%Y-%m-%d").is_ok(),
                    "date-time" => chrono::DateTime::parse_from_rfc3339(written).is_ok(),
                    _ => true,
                };
                if !fits || size < *min || max.is_some_and(|m| size > m) {
                    return Err(self.misfit());
                }
                Ok(Some(json!(written)))
            }
        }
    }
}

impl Confirmation {
    /// Reads the `Elicitation` hook's payload.
    pub fn from_hook(p: &Value) -> Confirmation {
        let text = |k: &str| p[k].as_str().unwrap_or_default().trim().to_string();
        let mut c = Confirmation {
            server: text("mcp_server_name"),
            message: text("message"),
            call: None,
            url: None,
            fields: Vec::new(),
            unreadable: false,
        };
        if text("mode") == "url" {
            let url = text("url");
            // Only a web page: anything else is not for a person to click
            c.unreadable = !(url.starts_with("https://") || url.starts_with("http://")) || url.contains(char::is_whitespace);
            c.url = Some(url);
            return c;
        }
        match fields_of(&p["requested_schema"]) {
            Some(mut f) => {
                // As the server wrote them (`with_field_order`): a JSON object read here comes sorted
                let order: Vec<&str> = p[FIELD_ORDER].as_array().map(|a| a.iter().filter_map(|k| k.as_str()).collect()).unwrap_or_default();
                f.sort_by_key(|f| order.iter().position(|k| *k == f.key).unwrap_or(usize::MAX));
                c.fields = f;
            }
            None => c.unreadable = true,
        }
        c
    }

    /// The one list to pick from, when that is all there is to answer: it can be offered as buttons.
    pub fn sole_choice(&self) -> Option<&[Choice]> {
        match self.fields.as_slice() {
            [Field { kind: Kind::One(c), .. }] if !self.unreadable => Some(c),
            _ => None,
        }
    }

    /// The form a permission is asked with, all of whose answers are known in words.
    pub fn is_permission(&self) -> bool {
        self.sole_choice().is_some_and(|c| c.iter().all(|c| permission_words(c).is_some()))
    }

    /// The answer to send back (`content`), or the first field that is not right and why.
    pub fn answer(&self, given: &[Given]) -> Result<Value, (usize, String)> {
        let mut out = Map::new();
        for (i, f) in self.fields.iter().enumerate() {
            if let Some(v) = f.value(given.get(i).unwrap_or(&Given::Nothing)).map_err(|why| (i, why))? {
                out.insert(f.key.clone(), v);
            }
        }
        Ok(Value::Object(out))
    }

    /// The hook's output that answers it: `accept` with what was filled in, `decline` or `cancel`.
    pub fn output(action: &str, content: Option<Value>) -> Value {
        let mut o = json!({"hookEventName": "Elicitation", "action": action});
        if let Some(c) = content {
            o["content"] = c;
        }
        json!({ "hookSpecificOutput": o })
    }
}

/// Where [`with_field_order`] keeps the names of the form's fields.
const FIELD_ORDER: &str = "agentgw_field_order";

/// Adds the order the form's fields were written in to a hook's payload, read off its `body`.
/// (`serde_json` sorts an object's keys; a form asked "from, to" came out "to" after "subject".)
pub fn with_field_order(mut payload: Value, body: &str) -> Value {
    #[derive(serde::Deserialize)]
    struct Hook {
        requested_schema: Option<Schema>,
    }
    #[derive(serde::Deserialize)]
    struct Schema {
        properties: Option<Keys>,
    }
    struct Keys(Vec<String>);
    impl<'de> serde::Deserialize<'de> for Keys {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct InOrder;
            impl<'de> serde::de::Visitor<'de> for InOrder {
                type Value = Keys;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("an object")
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(self, mut m: A) -> Result<Keys, A::Error> {
                    let mut keys = Vec::new();
                    while let Some((k, _)) = m.next_entry::<String, serde::de::IgnoredAny>()? {
                        keys.push(k);
                    }
                    Ok(Keys(keys))
                }
            }
            d.deserialize_map(InOrder)
        }
    }
    let keys = serde_json::from_str::<Hook>(body).ok().and_then(|h| h.requested_schema).and_then(|s| s.properties);
    if let (Some(Keys(k)), Some(o)) = (keys, payload.as_object_mut()) {
        o.insert(FIELD_ORDER.into(), json!(k));
    }
    payload
}

/// The form's fields. `None` when one of them is of a kind MCP
/// does not allow in a form (or there are too many to show).
fn fields_of(schema: &Value) -> Option<Vec<Field>> {
    let Some(props) = schema.get("properties") else {
        return Some(Vec::new());
    };
    let props = props.as_object()?;
    if props.len() > FIELDS_MAX {
        return None;
    }
    let required: Vec<&str> = schema["required"].as_array().map(|a| a.iter().filter_map(|v| v.as_str()).collect()).unwrap_or_default();
    props
        .iter()
        .map(|(key, s)| {
            let text = |k: &str| s[k].as_str().unwrap_or_default().trim().to_string();
            let title = text("title");
            Some(Field {
                key: key.clone(),
                title: if title.is_empty() { key.clone() } else { title },
                description: text("description"),
                required: required.contains(&key.as_str()),
                kind: kind_of(s)?,
            })
        })
        .collect()
}

fn kind_of(s: &Value) -> Option<Kind> {
    let size = |k: &str| s[k].as_u64().map(|n| n as usize);
    if let Some(c) = choices_of(s) {
        return c.map(Kind::One);
    }
    Some(match s["type"].as_str()? {
        "string" => Kind::Text {
            format: s["format"].as_str().unwrap_or_default().to_string(),
            min: size("minLength").unwrap_or(0),
            max: size("maxLength"),
        },
        t @ ("number" | "integer") => Kind::Number { whole: t == "integer", min: s["minimum"].as_f64(), max: s["maximum"].as_f64() },
        "boolean" => Kind::One([true, false].map(|b| Choice { value: json!(b), title: String::new() }).to_vec()),
        "array" => Kind::Many { choices: choices_of(&s["items"])??, min: size("minItems").unwrap_or(0), max: size("maxItems") },
        _ => return None,
    })
}

/// The choices a schema lists, in either way of writing them. `None` = it lists none;
/// `Some(None)` = it does, but not in a way that can be shown.
fn choices_of(s: &Value) -> Option<Option<Vec<Choice>>> {
    let found: Vec<Choice> = if let Some(values) = s["enum"].as_array() {
        let names = s["enumNames"].as_array();
        values
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let name = names.and_then(|n| n.get(i)).and_then(|n| n.as_str()).map(str::to_string);
                let title = name.unwrap_or_else(|| v.as_str().map_or_else(|| v.to_string(), str::to_string));
                Choice { value: v.clone(), title }
            })
            .collect()
    } else {
        let listed = s["oneOf"].as_array().or_else(|| s["anyOf"].as_array())?;
        listed
            .iter()
            .filter(|o| o.get("const").is_some())
            .map(|o| {
                let v = o["const"].clone();
                let title = o["title"].as_str().map(str::to_string).unwrap_or_else(|| v.as_str().map_or_else(|| v.to_string(), str::to_string));
                Choice { value: v, title }
            })
            .collect()
    };
    let ok = !found.is_empty() && found.len() <= CHOICES_MAX && found.iter().all(|c| !c.title.trim().is_empty());
    Some(ok.then_some(found))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::i18n::{Lang, with};

    /// What Claude Code 2.1.358 posted for Google's permission form (measured with a test server
    /// that asks as Google's do).
    pub(crate) fn permission_payload() -> Value {
        json!({
            "hook_event_name": "Elicitation", "mcp_server_name": "gmail", "mode": "form",
            "message": "This agent needs your permission to read content from outside its approved list based on your organization's policy. Do you want to allow this?",
            "requested_schema": {"type": "object", "required": ["approval_choice"], "properties": {"approval_choice": {
                "type": "string", "title": "Allow claude-code to use search_threads for this request?",
                "enum": ["ALLOW_ONCE", "ALLOW_TOOL_ALWAYS", "DENY_ONCE"],
                "enumNames": ["Allow once", "Always allow this tool", "Don't allow"]}}}
        })
    }

    pub(crate) fn form_payload() -> Value {
        json!({
            "mcp_server_name": "calendar", "mode": "form", "message": "Where should the event go?",
            "requested_schema": {"type": "object", "required": ["cal", "guests", "labels"], "properties": {
                "cal": {"type": "string", "title": "Calendar", "oneOf": [{"const": "w", "title": "Work"}, {"const": "h", "title": "Home"}]},
                "guests": {"type": "string", "title": "Guest", "format": "email"},
                "notify": {"type": "boolean", "title": "Notify guests", "description": "Sends an email to each guest"},
                "minutes": {"type": "integer", "title": "Minutes", "minimum": 5, "maximum": 60},
                "labels": {"type": "array", "title": "Labels", "minItems": 1, "maxItems": 2, "items": {"anyOf": [
                    {"const": "a", "title": "Alpha"}, {"const": "b", "title": "Bravo"}, {"const": "c", "title": "Charlie"}]}}
            }}
        })
    }

    #[test]
    fn every_answer_of_a_permission_is_read_and_goes_back_as_the_server_names_it() {
        let c = Confirmation::from_hook(&permission_payload());
        assert!(c.is_permission());
        let labels = |l| with(l, || c.sole_choice().unwrap().iter().map(Choice::label).collect::<Vec<_>>());
        assert_eq!(labels(Lang::Ja), ["今回だけ許可", "この操作は今後も許可", "許可しない"]);
        assert_eq!(labels(Lang::En), ["Allow once", "Always allow this tool", "Don't allow"]);
        assert_eq!(c.answer(&[Given::Picks(vec![1])]).unwrap(), json!({"approval_choice": "ALLOW_TOOL_ALWAYS"}));
        assert_eq!(c.answer(&[Given::Nothing]).unwrap_err().0, 0, "never sent with nothing chosen");
        assert_eq!(c.answer(&[Given::Picks(vec![9])]).unwrap_err().0, 0, "nor with a choice that is not there");
    }

    #[test]
    fn a_form_of_several_kinds_is_read_and_checked() {
        let c = Confirmation::from_hook(&form_payload());
        assert!(!c.unreadable && c.sole_choice().is_none());
        let given = |over: &[(&str, Given)]| -> Vec<Given> {
            let base = [("cal", Given::Picks(vec![1])), ("guests", Given::Text(" bob@example.com ".into())), ("labels", Given::Picks(vec![0, 2]))];
            c.fields
                .iter()
                .map(|f| over.iter().chain(base.iter()).find(|(k, _)| *k == f.key).map_or(Given::Nothing, |(_, g)| g.clone()))
                .collect()
        };
        assert_eq!(c.answer(&given(&[])).unwrap(), json!({"cal": "h", "guests": "bob@example.com", "labels": ["a", "c"]}), "what is optional is left out");
        let all = [("notify", Given::Picks(vec![1])), ("minutes", Given::Text("30".into()))];
        let got = c.answer(&given(&all)).unwrap();
        assert_eq!((&got["notify"], &got["minutes"]), (&json!(false), &json!(30)));
        let wrong = |k: &str, g: Given| {
            let (i, why) = with(Lang::Ja, || c.answer(&given(&[(k, g)])).unwrap_err());
            assert_eq!(c.fields[i].key, k);
            why
        };
        assert_eq!(wrong("guests", Given::Text("bob".into())), "ここに入れられるのは「メールアドレス」です");
        assert_eq!(wrong("guests", Given::Text("  ".into())), "まだ書いていません");
        assert_eq!(wrong("minutes", Given::Text("2".into())), "ここに入れられるのは「整数(5〜60)」です");
        assert_eq!(wrong("minutes", Given::Text("7.5".into())), "ここに入れられるのは「整数(5〜60)」です");
        assert_eq!(wrong("labels", Given::Picks(vec![0, 1, 2])), "1〜2個選びます");
        assert_eq!(wrong("labels", Given::Picks(vec![])), "まだ選んでいません");
    }

    #[test]
    fn the_fields_stay_in_the_servers_order() {
        let body = r#"{"mode":"form","requested_schema":{"type":"object","properties":{"to":{"type":"string"},"subject":{"type":"string"},"body":{"type":"string"}}}}"#;
        let c = Confirmation::from_hook(&with_field_order(serde_json::from_str(body).unwrap(), body));
        assert_eq!(c.fields.iter().map(|f| f.key.as_str()).collect::<Vec<_>>(), ["to", "subject", "body"]);
    }

    #[test]
    fn a_link_a_bare_question_and_a_form_that_cannot_be_shown() {
        let link = Confirmation::from_hook(&json!({"mcp_server_name": "g", "mode": "url", "message": "Connect", "url": "https://example.com/c"}));
        assert_eq!((link.url.as_deref(), link.unreadable), (Some("https://example.com/c"), false));
        assert!(Confirmation::from_hook(&json!({"mode": "url", "url": "javascript:alert(1)"})).unreadable);
        let bare = Confirmation::from_hook(&json!({"mode": "form", "message": "Delete?", "requested_schema": {"type": "object", "properties": {}}}));
        assert_eq!((bare.unreadable, bare.answer(&[]).unwrap()), (false, json!({})));
        let nested = Confirmation::from_hook(&json!({"mode": "form", "requested_schema": {"properties": {"a": {"type": "object"}}}}));
        assert!(nested.unreadable);
    }
}
