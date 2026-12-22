//! JSON-RPC message classification, and builders for the messages the gateway sends itself.
//!
//! The gateway forwards most lines untouched, so a [`Message`] always keeps the
//! original line next to its parsed form.

use serde::Serialize;
use serde_json::{Value, json};

/// JSON-RPC error code for a line that is not JSON.
pub const PARSE_ERROR: i64 = -32700;
/// JSON-RPC error code for a message the gateway refuses to process.
pub const INVALID_REQUEST: i64 = -32600;
/// JSON-RPC error code for a request whose parameters are unusable.
pub const INVALID_PARAMS: i64 = -32602;
/// JSON-RPC error code the gateway uses when the server process is gone.
pub const SERVER_EXITED: i64 = -32000;

/// A JSON-RPC request id. The protocol allows a number or a string.
///
/// `untagged` makes serde write the bare number or string, with no wrapper.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(untagged)]
pub enum Id {
    Num(serde_json::Number),
    Str(String),
}

impl Id {
    /// Reads an id from a JSON value. Returns `None` for null, booleans, and containers.
    pub fn from_value(value: &Value) -> Option<Id> {
        match value {
            Value::Number(number) => Some(Id::Num(number.clone())),
            Value::String(text) => Some(Id::Str(text.clone())),
            _ => None,
        }
    }
}

/// What a line is, as far as the gateway needs to know.
#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    Request {
        id: Id,
        method: String,
    },
    Notification {
        method: String,
    },
    Response {
        id: Id,
    },
    /// A JSON array. Only old MCP versions allow it.
    Batch,
    /// Anything else, including text that is not JSON.
    Other,
}

/// One line from the client or the server.
#[derive(Debug, Clone)]
pub struct Message {
    /// The line exactly as it arrived.
    pub raw: String,
    /// The parsed JSON, or `Null` when the line is not JSON.
    pub value: Value,
    pub kind: Kind,
}

impl Message {
    pub fn parse(line: String) -> Message {
        let value = serde_json::from_str(&line).unwrap_or(Value::Null);
        let kind = classify(&value);
        Message {
            raw: line,
            value,
            kind,
        }
    }

    /// `true` when a member name is a letter-case variant of a name the
    /// gateway acts on, like `Method` for `method`.
    ///
    /// Some JSON libraries match member names without regard to case. A server
    /// built on one would act on a member that the gateway passed over.
    pub fn has_disguised_member(&self) -> bool {
        let disguised = |object: Option<&Value>, names: &[&str]| {
            object.and_then(Value::as_object).is_some_and(|members| {
                members.keys().any(|key| {
                    // Upper case first: it also maps the long s (U+017F) to `s`
                    // and the Kelvin sign (U+212A) to `k`, as those libraries do.
                    let folded = key.to_uppercase().to_lowercase();
                    !names.contains(&key.as_str()) && names.contains(&folded.as_str())
                })
            })
        };
        disguised(
            Some(&self.value),
            &["jsonrpc", "id", "method", "params", "result", "error"],
        ) || disguised(self.value.get("params"), &["name", "arguments"])
    }

    /// The tool name and arguments of a `tools/call` message.
    ///
    /// Returns `None` for any other method, and when `params.name` is not a string.
    /// A missing `arguments` member gives an empty object.
    pub fn tool_call(&self) -> Option<(String, Value)> {
        if self.value.get("method")?.as_str()? != "tools/call" {
            return None;
        }
        let params = self.value.get("params")?;
        let name = params.get("name")?.as_str()?.to_string();
        let arguments = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        Some((name, arguments))
    }
}

fn classify(value: &Value) -> Kind {
    if value.is_array() {
        return Kind::Batch;
    }
    let Some(object) = value.as_object() else {
        return Kind::Other;
    };
    let method = object.get("method").and_then(Value::as_str);
    let id = object.get("id");
    match (method, id) {
        (Some(method), None) => Kind::Notification {
            method: method.to_string(),
        },
        (Some(method), Some(id)) => match Id::from_value(id) {
            Some(id) => Kind::Request {
                id,
                method: method.to_string(),
            },
            None => Kind::Other,
        },
        (None, Some(id)) if object.contains_key("result") || object.contains_key("error") => {
            match Id::from_value(id) {
                Some(id) => Kind::Response { id },
                None => Kind::Other,
            }
        }
        _ => Kind::Other,
    }
}

/// A successful response with the given result.
pub fn result_reply(id: &Id, result: &Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string()
}

/// A tool result that reports a failure to the model.
///
/// MCP reports tool failures inside a normal result with `isError: true`,
/// so the model can read the text and adapt.
pub fn tool_error_reply(id: &Id, text: &str) -> String {
    let result = json!({"content": [{"type": "text", "text": text}], "isError": true});
    result_reply(id, &result)
}

/// A JSON-RPC error response. `None` writes `"id": null`.
pub fn rpc_error_reply(id: Option<&Id>, code: i64, message: &str) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}).to_string()
}

/// The notification that tells the other side to stop work on a request.
pub fn cancelled_notification(request_id: &Id, reason: &str) -> String {
    json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": {"requestId": request_id, "reason": reason},
    })
    .to_string()
}

/// The same message with its `id` replaced.
pub fn with_id(value: &Value, id: &Id) -> String {
    let mut copy = value.clone();
    if let Some(object) = copy.as_object_mut() {
        object.insert("id".to_string(), json!(id));
    }
    copy.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(line: &str) -> Message {
        Message::parse(line.to_string())
    }

    fn as_json(line: &str) -> Value {
        serde_json::from_str(line).expect("gateway-built message is valid JSON")
    }

    #[test]
    fn classifies_request() {
        let message = parse(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#);
        assert_eq!(
            message.kind,
            Kind::Request {
                id: Id::Num(1.into()),
                method: "ping".into()
            }
        );
    }

    #[test]
    fn classifies_string_id() {
        let message = parse(r#"{"jsonrpc":"2.0","id":"a","method":"ping"}"#);
        assert_eq!(
            message.kind,
            Kind::Request {
                id: Id::Str("a".into()),
                method: "ping".into()
            }
        );
    }

    #[test]
    fn accepts_fractional_id() {
        let message = parse(r#"{"jsonrpc":"2.0","id":1.5,"method":"x"}"#);
        let expected = serde_json::Number::from_f64(1.5).unwrap();
        assert_eq!(
            message.kind,
            Kind::Request {
                id: Id::Num(expected),
                method: "x".into()
            }
        );
    }

    #[test]
    fn classifies_notification() {
        let message = parse(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
        assert_eq!(
            message.kind,
            Kind::Notification {
                method: "notifications/initialized".into()
            }
        );
    }

    #[test]
    fn classifies_response() {
        let ok = parse(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#);
        let err = parse(r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"boom"}}"#);
        assert_eq!(
            ok.kind,
            Kind::Response {
                id: Id::Num(1.into())
            }
        );
        assert_eq!(
            err.kind,
            Kind::Response {
                id: Id::Num(1.into())
            }
        );
    }

    #[test]
    fn classifies_batch() {
        let message = parse(r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#);
        assert_eq!(message.kind, Kind::Batch);
    }

    #[test]
    fn classifies_other() {
        let not_json = parse("not json");
        assert_eq!(not_json.kind, Kind::Other);
        assert_eq!(not_json.value, Value::Null);

        assert_eq!(parse("42").kind, Kind::Other);
        assert_eq!(
            parse(r#"{"jsonrpc":"2.0","id":null,"error":{}}"#).kind,
            Kind::Other
        );
        assert_eq!(
            parse(r#"{"jsonrpc":"2.0","id":true,"method":"x"}"#).kind,
            Kind::Other
        );
        assert_eq!(parse(r#"{"jsonrpc":"2.0","id":1}"#).kind, Kind::Other);
    }

    #[test]
    fn keeps_raw_line() {
        let line = r#"{ "jsonrpc" : "2.0",  "id":1, "method":"ping" }"#;
        assert_eq!(parse(line).raw, line);
    }

    #[test]
    fn tool_call_reads_name_and_arguments() {
        let message = parse(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"echo","arguments":{"text":"hi"}}}"#,
        );
        assert_eq!(
            message.tool_call(),
            Some(("echo".to_string(), json!({"text": "hi"})))
        );
    }

    #[test]
    fn tool_call_defaults_arguments_to_empty_object() {
        let message =
            parse(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"echo"}}"#);
        assert_eq!(message.tool_call(), Some(("echo".to_string(), json!({}))));
    }

    #[test]
    fn tool_call_is_none_without_string_name() {
        let no_name = parse(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{}}"#);
        let other_method =
            parse(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{"name":"echo"}}"#);
        assert_eq!(no_name.tool_call(), None);
        assert_eq!(other_method.tool_call(), None);
    }

    #[test]
    fn result_reply_carries_id_and_result() {
        let reply = as_json(&result_reply(&Id::Num(2.into()), &json!({"content": []})));
        assert_eq!(
            reply,
            json!({"jsonrpc": "2.0", "id": 2, "result": {"content": []}})
        );
    }

    #[test]
    fn tool_error_reply_has_is_error() {
        let reply = as_json(&tool_error_reply(&Id::Num(3.into()), "x"));
        assert_eq!(reply["id"], 3);
        assert_eq!(reply["result"]["isError"], true);
        assert_eq!(reply["result"]["content"][0]["type"], "text");
        assert_eq!(reply["result"]["content"][0]["text"], "x");
    }

    #[test]
    fn rpc_error_reply_with_no_id_has_null_id() {
        let reply = as_json(&rpc_error_reply(None, INVALID_REQUEST, "bad"));
        assert_eq!(
            reply,
            json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32600, "message": "bad"}})
        );
    }

    #[test]
    fn rpc_error_reply_with_id_carries_it() {
        let reply = as_json(&rpc_error_reply(
            Some(&Id::Str("a".into())),
            SERVER_EXITED,
            "gone",
        ));
        assert_eq!(reply["id"], "a");
        assert_eq!(reply["error"]["code"], -32000);
    }

    #[test]
    fn cancelled_notification_names_request() {
        let note = as_json(&cancelled_notification(
            &Id::Num(5.into()),
            "gateway timeout",
        ));
        assert_eq!(note["method"], "notifications/cancelled");
        assert_eq!(note["params"]["requestId"], 5);
        assert_eq!(note["params"]["reason"], "gateway timeout");
        assert!(note.get("id").is_none());
    }

    #[test]
    fn with_id_replaces_only_the_id() {
        let original =
            json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "echo"}});
        let rewritten = as_json(&with_id(&original, &Id::Str("gw-1-2".into())));
        assert_eq!(
            rewritten,
            json!({"jsonrpc": "2.0", "id": "gw-1-2", "method": "tools/call", "params": {"name": "echo"}})
        );
    }
}
