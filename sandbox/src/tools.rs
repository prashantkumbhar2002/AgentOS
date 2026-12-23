//! The tools of the server below, and what a script gets from a tool result.

use std::collections::HashSet;

use mcp_gateway::message::{Id, Kind, Message, PARSE_ERROR};
use serde_json::{Value, json};

use crate::engine::{FailureKind, ToolFailure};

/// One tool, as the server lists it.
#[derive(Debug, Clone, PartialEq)]
pub struct Tool {
    pub name: String,
    pub description: Option<String>,
    pub input_schema: Value,
    pub output_schema: Option<Value>,
}

impl Tool {
    /// Reads one entry of a `tools/list` result. An entry without a name gives `None`.
    pub fn from_listing(entry: &Value) -> Option<Tool> {
        let name = entry.get("name")?.as_str()?;
        Some(Tool {
            name: name.to_string(),
            description: entry
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_string),
            input_schema: entry
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(|| Value::Object(Default::default())),
            output_schema: entry.get("outputSchema").filter(|v| !v.is_null()).cloned(),
        })
    }
}

/// The tools a script can call: ordered as the server lists them, unique by name.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolList {
    tools: Vec<Tool>,
    names: HashSet<String>,
}

impl ToolList {
    /// Of two tools with the same name, the first stays.
    pub fn new(tools: Vec<Tool>) -> ToolList {
        let mut list = ToolList::default();
        for tool in tools {
            if list.names.insert(tool.name.clone()) {
                list.tools.push(tool);
            }
        }
        list
    }

    pub fn contains(&self, name: &str) -> bool {
        self.names.contains(name)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Tool> {
        self.tools.iter()
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }
}

/// What a script gets from a tool result: `structuredContent`, or the text
/// items joined by "\n". Items that are not text do not reach the script.
///
/// A result with `isError: true` is a `ToolError` with that text as its message.
pub fn script_value(result: &Value) -> Result<Value, ToolFailure> {
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        let text = joined_text(result);
        return Err(ToolFailure {
            kind: FailureKind::ToolError,
            message: if text.is_empty() {
                "the tool reported an error with no text".to_string()
            } else {
                text
            },
        });
    }
    match result.get("structuredContent") {
        Some(structured) if !structured.is_null() => Ok(structured.clone()),
        _ => Ok(Value::String(joined_text(result))),
    }
}

/// Ids of the requests that the sandbox itself sends to the server.
pub(crate) const OWN_IDS: &str = "mcp-sandbox:";

pub(crate) fn is_own(id: &Id) -> bool {
    matches!(id, Id::Str(text) if text.starts_with(OWN_IDS))
}

/// Parses a line from the server.
///
/// The JSON parser refuses text nested deeper than 128 levels. When such a line
/// answers a request of the sandbox, it becomes an error answer, so that the
/// request ends and the line does not pass to the client.
pub(crate) fn server_message(line: String) -> Message {
    /// Unknown members are skipped without a depth limit.
    #[derive(serde::Deserialize)]
    struct Envelope {
        id: String,
    }

    let mut message = Message::parse(line);
    if message.kind == Kind::Other
        && let Ok(Envelope { id }) = serde_json::from_str(&message.raw)
        && id.starts_with(OWN_IDS)
    {
        message.value = json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": PARSE_ERROR, "message": "the server's answer is nested too deep"},
        });
        message.kind = Kind::Response { id: Id::Str(id) };
    }
    message
}

/// What a script gets from the server's answer to a `tools/call` request.
pub(crate) fn answer_value(answer: &Value) -> Result<Value, ToolFailure> {
    if let Some(result) = answer.get("result") {
        return script_value(result);
    }
    let message = answer.pointer("/error/message").and_then(Value::as_str);
    Err(ToolFailure {
        kind: FailureKind::RpcError,
        message: message
            .unwrap_or("the server gave an error with no message")
            .to_string(),
    })
}

/// Why a script cannot call this name.
pub(crate) fn unknown_tool(name: &str) -> ToolFailure {
    ToolFailure {
        kind: FailureKind::UnknownTool,
        message: format!("no tool named \"{name}\""),
    }
}

/// A server that never ends its list must not fill the memory.
const MAX_PAGES: usize = 1000;

/// Collects a `tools/list` that comes in pages.
#[derive(Default)]
pub(crate) struct Pages {
    pub(crate) tools: Vec<Tool>,
    cursors: HashSet<String>,
}

/// What to do after one page.
pub(crate) enum Step {
    /// Ask for the page with this cursor.
    Next(String),
    Done,
    /// The list does not end. The tools so far are kept.
    Endless,
    /// The answer is an error, or it has no list.
    Unusable,
}

impl Pages {
    pub(crate) fn add(&mut self, answer: &Value) -> Step {
        let page = answer.pointer("/result/tools").and_then(Value::as_array);
        let Some(page) = page else {
            return Step::Unusable;
        };
        self.tools
            .extend(page.iter().filter_map(Tool::from_listing));
        let next = answer.pointer("/result/nextCursor");
        let Some(next) = next.and_then(Value::as_str) else {
            return Step::Done;
        };
        let new = self.cursors.insert(next.to_string());
        if new && self.cursors.len() < MAX_PAGES {
            Step::Next(next.to_string())
        } else {
            Step::Endless
        }
    }
}

/// The text of the text items of a result, joined by line breaks.
fn joined_text(result: &Value) -> String {
    let items = result.get("content").and_then(Value::as_array);
    items
        .into_iter()
        .flatten()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|item| item.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_value_prefers_structured_content() {
        let result = json!({
            "content": [{"type": "text", "text": "{\"sum\":3}"}],
            "structuredContent": {"sum": 3}
        });
        assert_eq!(script_value(&result), Ok(json!({"sum": 3})));
    }

    #[test]
    fn script_value_joins_text_items() {
        let result = json!({"content": [
            {"type": "text", "text": "one"},
            {"type": "text", "text": "two"}
        ]});
        assert_eq!(script_value(&result), Ok(json!("one\ntwo")));
    }

    #[test]
    fn script_value_drops_items_that_are_not_text() {
        let result = json!({"content": [
            {"type": "image", "data": "AAAA", "mimeType": "image/png"},
            {"type": "text", "text": "caption"},
            {"type": "resource", "resource": {"uri": "file:///x", "text": "inner"}},
            {"type": "text"},
            "loose"
        ]});
        assert_eq!(script_value(&result), Ok(json!("caption")));
    }

    #[test]
    fn script_value_of_a_result_with_no_content_is_empty_text() {
        assert_eq!(script_value(&json!({})), Ok(json!("")));
        assert_eq!(script_value(&json!({"content": []})), Ok(json!("")));
        assert_eq!(script_value(&json!("odd")), Ok(json!("")));
    }

    #[test]
    fn script_value_of_an_error_result_is_a_tool_error() {
        let result = json!({
            "isError": true,
            "content": [{"type": "text", "text": "bad"}, {"type": "text", "text": "input"}],
            "structuredContent": {"ignored": true}
        });
        assert_eq!(
            script_value(&result),
            Err(ToolFailure {
                kind: FailureKind::ToolError,
                message: "bad\ninput".to_string()
            })
        );
        // `isError: false` is a normal result.
        let result = json!({"isError": false, "content": [{"type": "text", "text": "fine"}]});
        assert_eq!(script_value(&result), Ok(json!("fine")));
    }

    #[test]
    fn reads_a_listing_entry() {
        let tool = Tool::from_listing(&json!({
            "name": "add",
            "description": "Adds.",
            "inputSchema": {"type": "object", "properties": {"a": {"type": "number"}}},
            "outputSchema": {"type": "object"}
        }))
        .unwrap();
        assert_eq!(tool.name, "add");
        assert_eq!(tool.description.as_deref(), Some("Adds."));
        assert_eq!(tool.input_schema["properties"]["a"]["type"], "number");
        assert_eq!(tool.output_schema, Some(json!({"type": "object"})));

        let bare = Tool::from_listing(&json!({"name": "x"})).unwrap();
        assert_eq!(bare.description, None);
        assert_eq!(bare.input_schema, json!({}));
        assert_eq!(bare.output_schema, None);
    }

    #[test]
    fn a_listing_entry_without_a_name_is_skipped() {
        assert_eq!(Tool::from_listing(&json!({"description": "no name"})), None);
        assert_eq!(Tool::from_listing(&json!({"name": 5})), None);
        assert_eq!(Tool::from_listing(&json!("text")), None);
    }

    #[test]
    fn a_tool_list_keeps_the_first_of_two_equal_names() {
        let entry = |name: &str, description: &str| {
            Tool::from_listing(&json!({"name": name, "description": description})).unwrap()
        };
        let list = ToolList::new(vec![
            entry("a", "first"),
            entry("b", "other"),
            entry("a", "second"),
        ]);
        let seen: Vec<_> = list
            .iter()
            .map(|tool| (tool.name.as_str(), tool.description.as_deref().unwrap()))
            .collect();
        assert_eq!(seen, [("a", "first"), ("b", "other")]);
        assert!(list.contains("a"));
        assert!(!list.contains("c"));
        assert_eq!(list.len(), 2);
    }
}
