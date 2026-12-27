//! Request-owned redaction vault. No I/O, persistence, or tool dispatch.

use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write as _};
use std::sync::Arc;
use std::time::{Duration, Instant};

use miser_types::DlpRestoreConfig;
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::DlpError;

pub const TOKEN_PREFIX: &str = "MZ_VAULT_";
type TokenId = [u8; 16];

/// Each instance owns its tokens and is bound to the exchange that created it.
/// Intentionally has no `Debug`, `Clone`, or serialization implementation.
pub struct RequestVault {
    config: Arc<DlpRestoreConfig>,
    started: Instant,
    entries: HashMap<TokenId, String>,
}

impl RequestVault {
    pub fn new(config: Arc<DlpRestoreConfig>) -> Self {
        Self::new_at(config, Instant::now())
    }

    fn new_at(config: Arc<DlpRestoreConfig>, started: Instant) -> Self {
        Self {
            config,
            started,
            entries: HashMap::new(),
        }
    }

    /// Replacement hook for input redactions. The raw value is retained only
    /// in this exchange; the returned token contains no field or rule name.
    pub fn tokenize(&mut self, _field: &str, _rule: &str, value: &str) -> Result<String, DlpError> {
        self.tokenize_at(value, Instant::now())
    }

    fn tokenize_at(&mut self, value: &str, now: Instant) -> Result<String, DlpError> {
        if self.purge_expired(now)
            || self.entries.len() >= self.config.capacity
            || value.contains(TOKEN_PREFIX)
        {
            return Err(DlpError::RestoreFailed);
        }
        let id = *Uuid::new_v4().as_bytes();
        let std::collections::hash_map::Entry::Vacant(slot) = self.entries.entry(id) else {
            return Err(DlpError::RestoreFailed);
        };
        slot.insert(value.to_owned());
        Ok(encode_token(id))
    }

    fn purge_expired(&mut self, now: Instant) -> bool {
        if now.duration_since(self.started) < Duration::from_millis(self.config.ttl_ms) {
            return false;
        }
        self.entries.clear();
        true
    }

    /// Validate every occurrence before restoring anything. An untrusted
    /// recipient can receive a token-free response, but cannot restore a value.
    pub fn restore_response(&mut self, body: &mut Value, trusted: bool) -> Result<(), DlpError> {
        self.restore_response_at(body, trusted, Instant::now)
    }

    fn restore_response_at(
        &mut self,
        body: &mut Value,
        trusted: bool,
        now: impl Fn() -> Instant,
    ) -> Result<(), DlpError> {
        self.purge_expired(now());
        let plan = Planner::new(&self.entries, &self.config.fields, trusted).scan(body)?;
        if plan.direct.is_empty() && plan.encoded.is_empty() {
            return Ok(());
        }
        if self.purge_expired(now()) {
            return Err(DlpError::RestoreFailed);
        }
        plan.apply(body, &mut self.entries);
        Ok(())
    }
}

/// Detect the reserved namespace in a response, including decoded tool JSON.
/// An argument that appears to use it but cannot be decoded is also rejected.
/// Use only for policies that opt into reserving the vault token namespace.
pub fn contains_placeholder(body: &Value) -> bool {
    Planner::new(&HashMap::new(), &[], false)
        .scan(body)
        .is_err()
}

/// Selectors are exact JSON Pointers rooted at a standard tool's arguments.
/// Further segments may select a nested member of a structured argument or of
/// its decoded JSON representation. Message text and tool metadata are not
/// valid selectors, and `*` is a literal property name, not a wildcard.
pub fn valid_restore_field(field: &str) -> bool {
    let mut segments = field.split('/');
    if segments.next() != Some("")
        || segments.next() != Some("choices")
        || !segments.next().is_some_and(valid_index)
        || segments.next() != Some("message")
    {
        return false;
    }
    match segments.next() {
        Some("function_call") => {}
        Some("tool_calls")
            if segments.next().is_some_and(valid_index) && segments.next() == Some("function") => {}
        _ => return false,
    }
    segments.next() == Some("arguments") && segments.all(valid_pointer_segment)
}

fn valid_index(index: &str) -> bool {
    (index == "0" || !index.starts_with('0'))
        && index.bytes().all(|byte| byte.is_ascii_digit())
        && index.parse::<usize>().is_ok()
}

fn valid_pointer_segment(segment: &str) -> bool {
    let mut bytes = segment.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'~' && !matches!(bytes.next(), Some(b'0' | b'1')) {
            return false;
        }
    }
    true
}

fn encode_token(id: TokenId) -> String {
    // Short alphabetic groups avoid matching built-in credential and PII
    // detectors. The only entropy is from the UUID, not the original value.
    let mut token = String::with_capacity(TOKEN_PREFIX.len() + 35);
    token.push_str(TOKEN_PREFIX);
    for (index, byte) in id.into_iter().enumerate() {
        if index != 0 && index % 4 == 0 {
            token.push('.');
        }
        token.push(char::from(b'a' + (byte >> 4)));
        token.push(char::from(b'a' + (byte & 15)));
    }
    token
}

fn decode_token(text: &str) -> Option<TokenId> {
    let mut bytes = text.strip_prefix(TOKEN_PREFIX)?.bytes();
    let mut id = [0; 16];
    let nibble = |byte: u8| match byte {
        b'a'..=b'p' => Some(byte - b'a'),
        _ => None,
    };
    for (index, byte) in id.iter_mut().enumerate() {
        if index != 0 && index % 4 == 0 && bytes.next() != Some(b'.') {
            return None;
        }
        *byte = (nibble(bytes.next()?)? << 4) | nibble(bytes.next()?)?;
    }
    bytes.next().is_none().then_some(id)
}

#[derive(Clone, Copy)]
enum Location {
    Root,
    Choices,
    Choice,
    Message,
    ToolCalls,
    ToolCall,
    Function,
    Arguments,
    ArgumentValue,
    Other,
}

impl Location {
    fn property(self, key: &str) -> Self {
        match (self, key) {
            (Self::Root, "choices") => Self::Choices,
            (Self::Choice, "message") => Self::Message,
            (Self::Message, "tool_calls") => Self::ToolCalls,
            (Self::Message, "function_call") | (Self::ToolCall, "function") => Self::Function,
            (Self::Function, "arguments") => Self::Arguments,
            (Self::Arguments | Self::ArgumentValue, _) => Self::ArgumentValue,
            _ => Self::Other,
        }
    }

    fn element(self) -> Self {
        match self {
            Self::Choices => Self::Choice,
            Self::ToolCalls => Self::ToolCall,
            Self::Arguments | Self::ArgumentValue => Self::ArgumentValue,
            _ => Self::Other,
        }
    }
}

struct Edit {
    path: String,
    id: TokenId,
}

impl Edit {
    fn apply(self, target: &mut Value, root_len: usize, entries: &mut HashMap<TokenId, String>) {
        let slot = target
            .pointer_mut(&self.path[root_len..])
            .expect("validated response field remains present");
        let raw = entries
            .remove(&self.id)
            .expect("validated token exists and is unique");
        *slot = Value::String(raw);
    }
}

struct EncodedEdits {
    path: String,
    decoded: Value,
    edits: Vec<Edit>,
}

#[derive(Default)]
struct RestorePlan {
    direct: Vec<Edit>,
    encoded: Vec<EncodedEdits>,
}

impl RestorePlan {
    fn apply(self, body: &mut Value, entries: &mut HashMap<TokenId, String>) {
        for edit in self.direct {
            edit.apply(body, 0, entries);
        }
        for group in self.encoded {
            let EncodedEdits {
                path,
                mut decoded,
                edits,
            } = group;
            for edit in edits {
                edit.apply(&mut decoded, path.len(), entries);
            }
            *body
                .pointer_mut(&path)
                .expect("validated tool arguments remain present") = Value::String(
                serde_json::to_string(&decoded).expect("serializing a JSON value is infallible"),
            );
        }
    }
}

struct Planner<'a> {
    entries: &'a HashMap<TokenId, String>,
    fields: &'a [String],
    trusted: bool,
    seen: HashSet<TokenId>,
    encoded: Vec<EncodedEdits>,
}

impl<'a> Planner<'a> {
    fn new(entries: &'a HashMap<TokenId, String>, fields: &'a [String], trusted: bool) -> Self {
        Self {
            entries,
            fields,
            trusted,
            seen: HashSet::new(),
            encoded: Vec::new(),
        }
    }

    fn scan(mut self, body: &Value) -> Result<RestorePlan, DlpError> {
        let mut direct = Vec::new();
        self.visit(body, Location::Root, &mut String::new(), &mut direct)?;
        Ok(RestorePlan {
            direct,
            encoded: self.encoded,
        })
    }

    fn visit(
        &mut self,
        value: &Value,
        location: Location,
        path: &mut String,
        edits: &mut Vec<Edit>,
    ) -> Result<(), DlpError> {
        let root_len = path.len();
        match value {
            Value::String(text) if matches!(location, Location::Arguments) => {
                // Canonical chat completions encode arguments as JSON inside a
                // string. Unicode escapes must be decoded before checking it.
                if text.contains(TOKEN_PREFIX) || text.contains("\\u") {
                    let StrictJson(decoded) =
                        serde_json::from_str(text).map_err(|_| DlpError::RestoreFailed)?;
                    let mut edits = Vec::new();
                    self.visit(&decoded, Location::ArgumentValue, path, &mut edits)?;
                    if !edits.is_empty() {
                        self.encoded.push(EncodedEdits {
                            path: path.clone(),
                            decoded,
                            edits,
                        });
                    }
                }
            }
            Value::String(text) if text.contains(TOKEN_PREFIX) => {
                if !self.trusted
                    || !matches!(location, Location::ArgumentValue)
                    || !self
                        .fields
                        .iter()
                        .any(|field| field.as_str() == path.as_str())
                {
                    return Err(DlpError::RestoreFailed);
                }
                let id = decode_token(text).ok_or(DlpError::RestoreFailed)?;
                if !self.entries.contains_key(&id) || !self.seen.insert(id) {
                    return Err(DlpError::RestoreFailed);
                }
                edits.push(Edit {
                    path: path.clone(),
                    id,
                });
            }
            Value::Array(items) => {
                let child = location.element();
                for (index, item) in items.iter().enumerate() {
                    if self.trusted && !matches!(child, Location::Other) {
                        write!(path, "/{index}").expect("writing to a String is infallible");
                    }
                    self.visit(item, child, path, edits)?;
                    path.truncate(root_len);
                }
            }
            Value::Object(map) => {
                for (key, item) in map {
                    if key.contains(TOKEN_PREFIX) {
                        return Err(DlpError::RestoreFailed);
                    }
                    let child = location.property(key);
                    if self.trusted && !matches!(child, Location::Other) {
                        path.push('/');
                        for ch in key.chars() {
                            match ch {
                                '~' => path.push_str("~0"),
                                '/' => path.push_str("~1"),
                                _ => path.push(ch),
                            }
                        }
                    }
                    self.visit(item, child, path, edits)?;
                    path.truncate(root_len);
                }
            }
            _ => {}
        }
        Ok(())
    }
}

// serde_json::Value's ordinary deserializer keeps only the last value for a
// duplicate key. In an encoded arguments string the discarded bytes would
// still be delivered if no replacement was planned, so reject those objects.
struct StrictJson(Value);

impl<'de> Deserialize<'de> for StrictJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct JsonVisitor;

        impl<'de> Visitor<'de> for JsonVisitor {
            type Value = StrictJson;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("JSON with unique object keys")
            }

            fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
                Ok(StrictJson(Value::from(value)))
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                Ok(StrictJson(Value::from(value)))
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                Ok(StrictJson(Value::from(value)))
            }

            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
                Ok(StrictJson(Value::from(value)))
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(StrictJson(Value::from(value)))
            }

            fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(StrictJson(Value::String(value)))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(StrictJson(Value::Null))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut values = Vec::new();
                while let Some(StrictJson(value)) = seq.next_element()? {
                    values.push(value);
                }
                Ok(StrictJson(Value::Array(values)))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut values = Map::new();
                while let Some((key, StrictJson(value))) = map.next_entry()? {
                    if values.insert(key, value).is_some() {
                        return Err(de::Error::custom("duplicate tool argument key"));
                    }
                }
                Ok(StrictJson(Value::Object(values)))
            }
        }

        deserializer.deserialize_any(JsonVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ARGUMENTS: &str = "/choices/0/message/tool_calls/0/function/arguments";
    const DESTINATION: &str = "/choices/0/message/tool_calls/0/function/arguments/address";
    const FIXTURE: &str = "synthetic \"quoted\" value\nsecond line";

    fn config(fields: &[&str]) -> Arc<DlpRestoreConfig> {
        Arc::new(DlpRestoreConfig {
            capacity: 2,
            ttl_ms: 50,
            trusted_key_ids: vec!["fixture-key".into()],
            fields: fields.iter().map(|field| (*field).to_owned()).collect(),
        })
    }

    fn response(arguments: Value) -> Value {
        json!({"choices": [{"message": {"tool_calls": [{"function": {"arguments": arguments}}]}}]})
    }

    fn issue(vault: &mut RequestVault, at: Instant) -> String {
        vault.tokenize_at(FIXTURE, at).unwrap()
    }

    #[test]
    fn restores_one_owned_token_and_reencodes_tool_json() {
        let now = Instant::now();
        let config = config(&[DESTINATION]);
        let mut vault = RequestVault::new_at(config, now);
        let token = issue(&mut vault, now);
        assert!(!token.contains(FIXTURE));
        let args = format!(
            r#"{{"address":"\u004d{}","keep":[false,5,null]}}"#,
            &token[1..]
        );
        let encoded = response(json!(args));
        let mut body = encoded.clone();
        vault.restore_response_at(&mut body, true, || now).unwrap();
        let decoded: Value =
            serde_json::from_str(body.pointer(ARGUMENTS).unwrap().as_str().unwrap()).unwrap();
        assert_eq!(
            decoded,
            json!({"address": FIXTURE, "keep": [false, 5, null]})
        );
        for mut rejected in [encoded, response(json!({"address": token}))] {
            assert_eq!(
                vault.restore_response_at(&mut rejected, true, || now),
                Err(DlpError::RestoreFailed)
            );
        }
    }

    #[test]
    fn capacity_has_no_eviction_and_ttl_expires_at_boundary() {
        let now = Instant::now();
        let config = config(&[DESTINATION]);
        let mut vault = RequestVault::new_at(config, now);
        let first = issue(&mut vault, now);
        let second = issue(&mut vault, now);
        assert_eq!(
            vault.tokenize_at("third fixture", now),
            Err(DlpError::RestoreFailed)
        );
        let mut before_deadline = response(json!({"address": first}));
        vault
            .restore_response_at(&mut before_deadline, true, || {
                now + Duration::from_millis(49)
            })
            .unwrap();
        assert_eq!(before_deadline.pointer(DESTINATION).unwrap(), FIXTURE);
        let mut at_deadline = response(json!({"address": second}));
        let unchanged = at_deadline.clone();
        let clock_reads = std::cell::Cell::new(0);
        assert_eq!(
            vault.restore_response_at(&mut at_deadline, true, || {
                let read = clock_reads.get();
                clock_reads.set(read + 1);
                now + Duration::from_millis(49 + read)
            }),
            Err(DlpError::RestoreFailed)
        );
        assert_eq!(at_deadline, unchanged);
        assert!(vault.entries.is_empty());
    }

    #[test]
    fn rejects_wrong_exchange_recipient_location_and_duplicate_without_partial_restore() {
        let now = Instant::now();
        let second_destination = "/choices/0/message/tool_calls/0/function/arguments/other";
        let config = config(&[DESTINATION, second_destination]);
        let mut owner = RequestVault::new_at(Arc::clone(&config), now);
        let mut foreign = RequestVault::new_at(config, now);
        let token = issue(&mut owner, now);
        let valid = response(json!({"address": &token}));
        let mut wrong_choice_shape = valid.clone();
        wrong_choice_shape["choices"] = json!({"0": wrong_choice_shape["choices"][0].clone()});
        assert_eq!(
            foreign.restore_response_at(&mut valid.clone(), true, || now),
            Err(DlpError::RestoreFailed)
        );
        for (mut invalid, trusted) in [
            (valid.clone(), false),
            (wrong_choice_shape, true),
            (json!({"choices": [{"message": {"content": &token}}]}), true),
            (
                response(json!({"address": format!("prefix {token}")})),
                true,
            ),
            (response(json!({"address": &token, "other": &token})), true),
            (
                response(json!({"address": &token, (token.clone()): "key"})),
                true,
            ),
            (
                response(json!(format!(
                    r#"{{"address":"{token}","address":"ignored"}}"#
                ))),
                true,
            ),
            (
                response(json!({"address": &token, "other": "MZ_VAULT_unknown"})),
                true,
            ),
        ] {
            let unchanged = invalid.clone();
            assert_eq!(
                owner.restore_response_at(&mut invalid, trusted, || now),
                Err(DlpError::RestoreFailed)
            );
            assert_eq!(invalid, unchanged);
        }
        let mut valid = valid;
        owner.restore_response_at(&mut valid, true, || now).unwrap();
        assert_eq!(valid.pointer(DESTINATION).unwrap(), FIXTURE);
    }

    #[test]
    fn selectors_require_standard_tool_locations_and_json_pointer_escapes() {
        assert!(valid_restore_field(DESTINATION));
        assert!(valid_restore_field(
            "/choices/4/message/function_call/arguments/a~1b~0c"
        ));
        for field in [
            "/choices/0/message/content",
            "/choices/0/delta/tool_calls/0/function/arguments/foo",
            "/choices/0/message/tool_calls/0/function/name",
            "/choices/0/message/tool_calls/*/function/arguments",
            "/choices/00/message/function_call/arguments",
            "/choices/0/message/function_call/arguments/foo~2bar",
        ] {
            assert!(!valid_restore_field(field));
        }
    }
}
