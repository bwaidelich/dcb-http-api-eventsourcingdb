//! How events and queries of the DCB HTTP API look in EventSourcingDB.
//!
//! EventSourcingDB has no tags, takes event types only in reverse-domain
//! notation, and rewrites the JSON it stores: members are sorted, `1.0`
//! becomes `1`. So the data of an event there is an object with what the API
//! knows about it. `payload` and `tags` are where dcb-runtime has them, too.

use std::collections::BTreeMap;

use base64::{Engine, prelude::BASE64_STANDARD};
use dcb_http_gateway::{Event, Query, QueryItem};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Stored {
    /// The data, if it is JSON, so that EventQL can look into it.
    payload: Value,
    tags: Vec<String>,
    /// The exact data, if it is text that `payload` does not give back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    /// The exact data, if it is not text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content_type: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    metadata: BTreeMap<String, String>,
}

/// The event's data in EventSourcingDB.
pub fn to_stored(event: Event) -> Value {
    let Event { event_type: _, tags, data, id, content_type, metadata } = event;
    let mut stored = Stored { tags, id, content_type, metadata, ..Stored::default() };
    match String::from_utf8(data) {
        Ok(text) => {
            let payload = serde_json::from_str(&text).ok();
            let exact = payload.as_ref().is_some_and(|payload| survives(payload) && format!("{payload}") == text);
            stored.payload = payload.unwrap_or_default();
            stored.text = (!exact).then_some(text);
        }
        Err(error) => stored.base64 = Some(BASE64_STANDARD.encode(error.as_bytes())),
    }
    serde_json::to_value(stored).expect("an event can be written as JSON")
}

/// Whether EventSourcingDB returns the value as it is. It writes some numbers
/// differently, all of which are floats here.
fn survives(value: &Value) -> bool {
    match value {
        Value::Number(number) => !number.is_f64(),
        Value::Array(values) => values.iter().all(survives),
        Value::Object(members) => members.values().all(survives),
        _ => true,
    }
}

/// The event from its type and data in EventSourcingDB. An event that was
/// written by something else has no tags, and its data is all there is.
pub fn from_stored(event_type: String, data: &Value) -> Result<Event, String> {
    let ours = data.get("payload").is_some() && data.get("tags").is_some_and(Value::is_array);
    let stored = match ours {
        true => Stored::deserialize(data).map_err(|error| error.to_string())?,
        false => Stored { payload: data.clone(), ..Stored::default() },
    };
    let data = match (stored.base64, stored.text) {
        (Some(base64), _) => BASE64_STANDARD.decode(base64).map_err(|error| error.to_string())?,
        (None, Some(text)) => text.into_bytes(),
        (None, None) => stored.payload.to_string().into_bytes(),
    };
    Ok(Event {
        event_type,
        tags: stored.tags,
        data,
        id: stored.id,
        content_type: stored.content_type,
        metadata: stored.metadata,
    })
}

/// The type as part of one in reverse-domain notation. Characters that cannot
/// be in there become `_x0020_`, as in XML names of .NET. So does the
/// underscore of a type that contains such a sequence itself.
pub fn escape_type(event_type: &str) -> String {
    let mut escaped = String::with_capacity(event_type.len());
    let mut previous = '.';
    for (index, character) in event_type.char_indices() {
        let rest = &event_type[index..];
        let keep = match character {
            '_' => !looks_escaped(rest),
            '.' => previous != '.' && rest.len() > 1,
            _ => character.is_ascii_alphanumeric() || character == '-',
        };
        match keep {
            true => escaped.push(character),
            false => escaped += &format!("_x{:04X}_", u32::from(character)),
        }
        previous = character;
    }
    escaped
}

pub fn unescape_type(escaped: &str) -> String {
    let mut event_type = String::with_capacity(escaped.len());
    let mut rest = escaped;
    while let Some(next) = rest.chars().next() {
        let (character, length) = escaped_character(rest).unwrap_or((next, next.len_utf8()));
        event_type.push(character);
        rest = &rest[length..];
    }
    event_type
}

/// Whether an escaped form may start here. Its end is left out, because the
/// character after it may become an underscore.
fn looks_escaped(text: &str) -> bool {
    let digits = text.strip_prefix("_x").and_then(|text| text.as_bytes().get(..4));
    digits.is_some_and(|digits| digits.iter().all(is_hex))
}

fn is_hex(byte: &u8) -> bool {
    matches!(byte, b'0'..=b'9' | b'A'..=b'F')
}

/// The character that the text starts with in its escaped form, and how long
/// that form is.
fn escaped_character(text: &str) -> Option<(char, usize)> {
    let (digits, _) = text.strip_prefix("_x")?.split_once('_')?;
    let valid = (4..=6).contains(&digits.len()) && digits.as_bytes().iter().all(is_hex);
    let character = valid.then(|| u32::from_str_radix(digits, 16).ok().and_then(char::from_u32))??;
    Some((character, digits.len() + 3))
}

/// A string in EventQL. It knows fewer escapes than JSON, and takes all other
/// characters as they are.
pub fn literal(text: &str) -> String {
    let mut literal = String::from('"');
    for character in text.chars() {
        match character {
            '"' => literal += "\\\"",
            '\\' => literal += "\\\\",
            '\n' => literal += "\\n",
            '\r' => literal += "\\r",
            '\t' => literal += "\\t",
            other => literal.push(other),
        }
    }
    literal.push('"');
    literal
}

/// The query as conditions on the event `e`, all of which have to hold.
/// EventSourcingDB can use its indexes only for conditions at this level.
pub fn conditions(query: &Query, prefix: &str) -> Vec<String> {
    match query {
        Query::All => Vec::new(),
        Query::Items(items) => match items.as_slice() {
            [item] => item_conditions(item, prefix),
            items => {
                let items: Vec<String> =
                    items.iter().map(|item| format!("({})", item_conditions(item, prefix).join(" AND "))).collect();
                vec![format!("({})", items.join(" OR "))]
            }
        },
    }
}

fn item_conditions(QueryItem { types, tags }: &QueryItem, prefix: &str) -> Vec<String> {
    let mut conditions = Vec::new();
    let types: Vec<String> = types.iter().map(|name| literal(&format!("{prefix}{}", escape_type(name)))).collect();
    match types.as_slice() {
        [] => {}
        [name] => conditions.push(format!("e.type == {name}")),
        names => conditions.push(format!("[{}] CONTAINS e.type", names.join(", "))),
    }
    if !tags.is_empty() {
        // An event of something else may have no tags, and that would fail the whole query.
        conditions.push("e.data.tags != NULL".into());
        conditions.extend(tags.iter().map(|tag| format!("e.data.tags CONTAINS {}", literal(tag))));
    }
    conditions
}

/// The same for an event that was already read.
pub fn matches(query: &Query, event: &Event) -> bool {
    match query {
        Query::All => true,
        Query::Items(items) => items.iter().any(|QueryItem { types, tags }| {
            (types.is_empty() || types.contains(&event.event_type)) && tags.iter().all(|tag| event.tags.contains(tag))
        }),
    }
}

/// Reads the option for the subject. EventSourcingDB drops a slash at the end.
pub fn subject(value: &str) -> Result<String, String> {
    let segment = |segment: &str| {
        !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte))
    };
    match value.strip_prefix('/') {
        Some("") => Ok(value.into()),
        Some(path) if path.split('/').all(segment) => Ok(value.into()),
        _ => Err("expected a subject such as / or /courses".into()),
    }
}

/// Reads the option for the start of the types, and adds the dot.
pub fn type_prefix(value: &str) -> Result<String, String> {
    let segments: Vec<&str> = value.split('.').collect();
    let valid = |segment: &&str| {
        !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
    };
    match segments.len() >= 2 && segments[0].len() >= 2 && segments.iter().all(valid) {
        true => Ok(format!("{value}.")),
        false => Err("expected the start of a reverse domain name, such as com.example".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event(data: &[u8]) -> Event {
        Event {
            event_type: "T".into(),
            tags: vec!["a".into()],
            data: data.into(),
            id: None,
            content_type: None,
            metadata: BTreeMap::new(),
        }
    }

    #[test]
    fn json_is_kept_once_if_it_comes_back_unchanged() {
        for text in [r#"{"a":1,"b":[null,"ä<\n"]}"#, "[]", "-1", "18446744073709551615", "null", r#""x""#] {
            let stored = to_stored(event(text.as_bytes()));
            assert_eq!(
                stored,
                json!({"payload": serde_json::from_str::<Value>(text).unwrap(), "tags": ["a"]}),
                "{text}"
            );
        }
    }

    #[test]
    fn other_text_is_kept_as_it_is() {
        for text in [
            r#"{"b":1,"a":2}"#,
            r#"{"a": 1}"#,
            r#"{"a":1,"a":2}"#,
            r#""\u00e4""#,
            "1.0",
            "[1e5]",
            "0.1",
            "-0",
            "123456789012345678901234567890",
            "1e999",
            "",
            "{ no JSON",
        ] {
            assert_eq!(to_stored(event(text.as_bytes()))["text"], text);
        }
        assert_eq!(to_stored(event(b"{\"b\":1,\"a\":2}"))["payload"], json!({"a": 2, "b": 1}));
    }

    #[test]
    fn events_come_back_unchanged() {
        let metadata = BTreeMap::from([("k".to_string(), "v".to_string())]);
        for data in [&b"{}"[..], b"{ }", b"", b"\xff\x00", b"a\0"] {
            let plain = event(data);
            let full = Event {
                id: Some("1".into()),
                content_type: Some("text/plain".into()),
                metadata: metadata.clone(),
                ..event(data)
            };
            for event in [plain, full] {
                assert_eq!(from_stored("T".into(), &to_stored(event.clone())).unwrap(), event);
            }
        }
    }

    #[test]
    fn events_of_others_are_shown_whole() {
        for data in [json!({"title": "x"}), json!({"payload": 1}), json!({"tags": "a", "payload": 1})] {
            let event = from_stored("T".into(), &data).unwrap();
            assert_eq!((event.tags, event.data), (vec![], data.to_string().into_bytes()));
        }
    }

    #[test]
    fn types_have_one_escaped_form() {
        for (event_type, escaped) in [
            ("CourseDefined", "CourseDefined"),
            ("course.defined-v_1", "course.defined-v_1"),
            ("Course defined", "Course_x0020_defined"),
            ("ä😀", "_x00E4__x1F600_"),
            (".a..b.", "_x002E_a._x002E_b_x002E_"),
            (".", "_x002E_"),
            ("a_x0020_b", "a_x005F_x0020_b"),
            ("_x5F_", "_x5F_"),
            ("__x0020_", "__x005F_x0020_"),
            ("_x005F_x0020_", "_x005F_x005F_x005F_x0020_"),
            ("_x0020 ", "_x005F_x0020_x0020_"),
        ] {
            assert_eq!(escape_type(event_type), escaped);
            assert_eq!(unescape_type(escaped), event_type);
        }
    }

    #[test]
    fn different_types_stay_different() {
        // Every sequence of these pieces, up to five of them.
        let mut types = vec![String::new()];
        let mut start = 0;
        for _ in 0..5 {
            let end = types.len();
            for index in start..end {
                for piece in ["_", "x", "0020", ".", " ", "a"] {
                    types.push(format!("{}{piece}", types[index]));
                }
            }
            start = end;
        }
        for event_type in &types[1..] {
            let escaped = escape_type(event_type);
            assert_eq!(unescape_type(&escaped), *event_type, "{escaped}");
            assert!(escaped.split('.').all(|segment| !segment.is_empty()), "{escaped}");
        }
    }

    #[test]
    fn one_item_becomes_separate_conditions() {
        let item = |types: &[&str], tags: &[&str]| QueryItem {
            types: types.iter().map(|text| text.to_string()).collect(),
            tags: tags.iter().map(|text| text.to_string()).collect(),
        };
        let one = Query::Items(vec![item(&["A b"], &["x\"\\\n"])]);
        assert_eq!(
            conditions(&one, "p.q."),
            [r#"e.type == "p.q.A_x0020_b""#, "e.data.tags != NULL", r#"e.data.tags CONTAINS "x\"\\\n""#]
        );
        let two = Query::Items(vec![item(&["A", "B"], &[]), item(&["C"], &[])]);
        assert_eq!(conditions(&two, "p.q."), [r#"((["p.q.A", "p.q.B"] CONTAINS e.type) OR (e.type == "p.q.C"))"#]);
    }

    #[test]
    fn options() {
        assert_eq!(type_prefix("com.example").unwrap(), "com.example.");
        for wrong in ["", "com", "c.example", "com.", "com..x", "com.a b"] {
            assert!(type_prefix(wrong).is_err(), "{wrong}");
        }
        assert!(subject("/").is_ok() && subject("/a/b-1").is_ok());
        for wrong in ["", "a", "//", "/a/", "/a b"] {
            assert!(subject(wrong).is_err(), "{wrong}");
        }
    }
}
