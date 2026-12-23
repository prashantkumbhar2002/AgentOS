//! The tools of the server below, and what a script gets from a tool result.

use std::collections::HashSet;

use serde_json::Value;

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
    use serde_json::json;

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
