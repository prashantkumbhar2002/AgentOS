//! The typed API of the tools: TypeScript text for the model to read.
//!
//! Tool names, descriptions, and schemas come from the server below. They are
//! data. Nothing in them can end a comment or start a new declaration here.

use serde_json::Value;

use crate::tools::{Tool, ToolList};

/// A schema nested deeper than this is `unknown`.
const MAX_DEPTH: usize = 8;

/// The generated declaration.
#[derive(Debug, Clone, PartialEq)]
pub struct Api {
    pub text: String,
    /// True when the full text was over the size limit and each tool has its short form.
    pub shortened: bool,
}

/// Writes `declare const tools: { ... };` for these tools.
///
/// When the full text is over `max_bytes`, every tool gets its short form.
pub fn typescript_api(tools: &ToolList, max_bytes: usize) -> Api {
    let full = declaration(tools, full_member);
    if full.len() <= max_bytes {
        return Api {
            text: full,
            shortened: false,
        };
    }
    Api {
        text: declaration(tools, short_member),
        shortened: true,
    }
}

const OPEN: &str = "declare const tools: {\n";
const CLOSE: &str = "};\n";
/// The indent of a member of `tools`.
const MEMBER: usize = 2;

fn declaration(tools: &ToolList, member: fn(&Tool, &mut String)) -> String {
    let mut text = String::from(OPEN);
    for tool in tools.iter() {
        member(tool, &mut text);
    }
    text.push_str(CLOSE);
    text
}

/// A doc comment, then `name(args: <type>): Promise<<type>>;`.
fn full_member(tool: &Tool, text: &mut String) {
    let pad = " ".repeat(MEMBER);
    if let Some(description) = &tool.description {
        comment(description, MEMBER, text);
    }
    let args = match render(&tool.input_schema, 0, MEMBER) {
        // The schema says more than this generator reads: do not claim "no arguments".
        Rendered { text, .. } if text == "unknown" && has_hidden_arguments(&tool.input_schema) => {
            "object".to_string()
        }
        // No properties to name: the tool takes an empty object.
        Rendered { text, .. } if text == "unknown" => "{}".to_string(),
        Rendered { text, .. } => text,
    };
    let returns = match &tool.output_schema {
        Some(schema) => render(schema, 0, MEMBER).text,
        None => "unknown".to_string(),
    };
    text.push_str(&format!(
        "{pad}{}(args: {args}): Promise<{returns}>;\n",
        name(&tool.name)
    ));
}

/// `true` when a schema without a readable type can still ask for arguments.
fn has_hidden_arguments(schema: &Value) -> bool {
    let parts = ["$ref", "allOf", "anyOf", "oneOf", "patternProperties"];
    let open = schema.get("additionalProperties");
    parts.iter().any(|part| schema.get(part).is_some())
        || open.is_some_and(|open| *open != Value::Bool(false))
}

/// `/** <first line of the description> */ name(args: object): Promise<unknown>;`
fn short_member(tool: &Tool, text: &mut String) {
    text.push_str(&" ".repeat(MEMBER));
    let description = tool.description.as_deref().map(comment_lines);
    if let Some(first) = description.iter().flatten().find(|line| !line.is_empty()) {
        text.push_str(&format!("/** {first} */ "));
    }
    text.push_str(&format!(
        "{}(args: object): Promise<unknown>;\n",
        name(&tool.name)
    ));
}

/// A type, and whether it is a union that needs brackets inside `[]`.
struct Rendered {
    text: String,
    union: bool,
}

impl Rendered {
    fn plain(text: impl Into<String>) -> Rendered {
        Rendered {
            text: text.into(),
            union: false,
        }
    }

    fn unknown() -> Rendered {
        Rendered::plain("unknown")
    }

    /// Joins the members with ` | `. Equal members appear once.
    fn union_of(members: impl IntoIterator<Item = Rendered>) -> Rendered {
        let mut texts: Vec<String> = Vec::new();
        for member in members {
            if !texts.contains(&member.text) {
                texts.push(member.text);
            }
        }
        match texts.len() {
            0 => Rendered::unknown(),
            1 => Rendered::plain(texts.remove(0)),
            _ => Rendered {
                text: texts.join(" | "),
                union: true,
            },
        }
    }
}

/// The TypeScript type of a JSON Schema.
///
/// `depth` is the nesting level of this schema. `indent` is the indent of the
/// line that the type starts on, for an object that needs more than one line.
fn render(schema: &Value, depth: usize, indent: usize) -> Rendered {
    if depth > MAX_DEPTH {
        return Rendered::unknown();
    }
    let Some(object) = schema.as_object() else {
        return Rendered::unknown();
    };
    if let Some(value) = object.get("const") {
        return Rendered::plain(literal(value));
    }
    if let Some(values) = object.get("enum").and_then(Value::as_array) {
        return Rendered::union_of(values.iter().map(|value| Rendered::plain(literal(value))));
    }
    // A union beside named properties mostly says which of them go together.
    let named = object
        .get("properties")
        .and_then(Value::as_object)
        .is_some_and(|properties| !properties.is_empty());
    for key in ["anyOf", "oneOf"].into_iter().filter(|_| !named) {
        if let Some(options) = object.get(key).and_then(Value::as_array) {
            return Rendered::union_of(
                options
                    .iter()
                    .map(|option| render(option, depth + 1, indent)),
            );
        }
    }
    match object.get("type") {
        Some(Value::String(name)) => render_type(name, schema, depth, indent),
        Some(Value::Array(names)) => Rendered::union_of(names.iter().map(|name| match name {
            Value::String(name) => render_type(name, schema, depth, indent),
            _ => Rendered::unknown(),
        })),
        Some(_) => Rendered::unknown(),
        // Many schemas leave `type` out and give only the properties.
        None if object.contains_key("properties") => render_type("object", schema, depth, indent),
        None => Rendered::unknown(),
    }
}

fn render_type(name: &str, schema: &Value, depth: usize, indent: usize) -> Rendered {
    match name {
        "string" => Rendered::plain("string"),
        "number" | "integer" => Rendered::plain("number"),
        "boolean" => Rendered::plain("boolean"),
        "null" => Rendered::plain("null"),
        "array" => {
            let item = match schema.get("items") {
                Some(items) => render(items, depth + 1, indent),
                None => Rendered::unknown(),
            };
            Rendered::plain(if item.union {
                format!("({})[]", item.text)
            } else {
                format!("{}[]", item.text)
            })
        }
        "object" => match schema.get("properties").and_then(Value::as_object) {
            Some(properties) => render_object(properties, schema, depth, indent),
            None => Rendered::unknown(),
        },
        _ => Rendered::unknown(),
    }
}

/// `{ a: T; b?: U }`. With a property description, one property per line.
///
/// Properties are in alphabetical order: `serde_json` keeps object keys sorted.
fn render_object(
    properties: &serde_json::Map<String, Value>,
    schema: &Value,
    depth: usize,
    indent: usize,
) -> Rendered {
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let inner = indent + 2;

    let mut many_lines = false;
    let mut members = Vec::new();
    for (key, property) in properties {
        let mut doc = String::new();
        if let Some(description) = property.get("description").and_then(Value::as_str) {
            comment(description, inner, &mut doc);
        }
        let ty = render(property, depth + 1, inner).text;
        many_lines |= !doc.is_empty() || ty.contains('\n');
        let mark = if required.contains(&key.as_str()) {
            ""
        } else {
            "?"
        };
        members.push((doc, format!("{}{mark}: {ty}", name(key))));
    }

    if members.is_empty() {
        return Rendered::plain("{}");
    }
    if !many_lines {
        let members: Vec<String> = members.into_iter().map(|(_, member)| member).collect();
        return Rendered::plain(format!("{{ {} }}", members.join("; ")));
    }
    let mut text = String::from("{\n");
    for (doc, member) in members {
        text.push_str(&doc);
        text.push_str(&format!("{}{member};\n", " ".repeat(inner)));
    }
    text.push_str(&" ".repeat(indent));
    text.push('}');
    Rendered::plain(text)
}

/// A tool or property name: bare when it is an identifier, else a string literal.
fn name(name: &str) -> String {
    let mut characters = name.chars();
    let start = |c: char| c.is_ascii_alphabetic() || c == '_' || c == '$';
    let bare =
        characters.next().is_some_and(start) && characters.all(|c| start(c) || c.is_ascii_digit());
    if bare {
        name.to_string()
    } else {
        literal(&Value::String(name.to_string()))
    }
}

/// A JSON literal on one line. JSON escapes the quote, the backslash, and
/// the ASCII control characters. This escapes the other line breaks too.
fn literal(value: &Value) -> String {
    let json = serde_json::to_string(value).unwrap_or_else(|_| "unknown".to_string());
    let mut text = String::with_capacity(json.len());
    for character in json.chars() {
        if is_removed_from_comments(character) {
            text.push_str(&format!("\\u{:04x}", character as u32));
        } else {
            text.push(character);
        }
    }
    text
}

/// Control characters, and the two Unicode characters that end a line in JavaScript.
fn is_removed_from_comments(character: char) -> bool {
    character.is_control() || matches!(character, '\u{2028}' | '\u{2029}')
}

/// The lines of a description, safe inside a comment: no `*/`, no control characters.
fn comment_lines(description: &str) -> Vec<String> {
    let lines: Vec<String> = description
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .split('\n')
        .map(|line| {
            let kept: String = line
                .chars()
                .filter(|character| !is_removed_from_comments(*character))
                .collect();
            // Done after the removal, so that the removal cannot build a `*/`.
            kept.trim_end().replace("*/", "*\\/")
        })
        .collect();
    let first = lines.iter().position(|line| !line.is_empty());
    let last = lines.iter().rposition(|line| !line.is_empty());
    match (first, last) {
        (Some(first), Some(last)) => lines[first..=last].to_vec(),
        _ => Vec::new(),
    }
}

/// Writes a doc comment at this indent. An empty description writes nothing.
fn comment(description: &str, indent: usize, text: &mut String) {
    let pad = " ".repeat(indent);
    let lines = comment_lines(description);
    match lines.as_slice() {
        [] => {}
        [line] => text.push_str(&format!("{pad}/** {line} */\n")),
        lines => {
            text.push_str(&format!("{pad}/**\n"));
            for line in lines {
                let gap = if line.is_empty() { "" } else { " " };
                text.push_str(&format!("{pad} *{gap}{line}\n"));
            }
            text.push_str(&format!("{pad} */\n"));
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn tool(name: &str, description: &str, input_schema: Value) -> Tool {
        Tool {
            name: name.to_string(),
            description: (!description.is_empty()).then(|| description.to_string()),
            input_schema,
            output_schema: None,
        }
    }

    fn api_for(tool: Tool) -> Api {
        typescript_api(&ToolList::new(vec![tool]), usize::MAX)
    }

    /// The API of one tool `t` with no description and these properties, all required.
    fn args_type(properties: Value) -> String {
        let required: Vec<&String> = properties.as_object().unwrap().keys().collect();
        let schema = json!({"type": "object", "properties": properties, "required": required});
        let text = api_for(tool("t", "", schema)).text;
        let text = text
            .strip_prefix("declare const tools: {\n  t(args: ")
            .unwrap_or_else(|| panic!("{text}"));
        text.strip_suffix("): Promise<unknown>;\n};\n")
            .unwrap_or_else(|| panic!("{text}"))
            .to_string()
    }

    #[test]
    fn basic_types() {
        let api = api_for(tool(
            "add",
            "Adds two numbers.",
            json!({
                "type": "object",
                "properties": {
                    "a": {"type": "number"},
                    "b": {"type": "integer"},
                    "s": {"type": "string"},
                    "ok": {"type": "boolean"},
                    "none": {"type": "null"}
                },
                "required": ["a", "b", "s", "ok", "none"]
            }),
        ));
        assert_eq!(
            api.text,
            "declare const tools: {\n  /** Adds two numbers. */\n  add(args: { a: number; b: number; none: null; ok: boolean; s: string }): Promise<unknown>;\n};\n"
        );
        assert!(!api.shortened);
    }

    #[test]
    fn required_and_optional_properties() {
        let api = api_for(tool(
            "t",
            "",
            json!({
                "type": "object",
                "properties": {"must": {"type": "string"}, "may": {"type": "string"}},
                "required": ["must"]
            }),
        ));
        assert_eq!(
            api.text,
            "declare const tools: {\n  t(args: { may?: string; must: string }): Promise<unknown>;\n};\n"
        );
    }

    #[test]
    fn arrays_and_unions() {
        assert_eq!(
            args_type(json!({
                "list": {"type": "array", "items": {"type": "string"}},
                "mixed": {"type": "array", "items": {"type": ["string", "number"]}},
                "loose": {"type": "array"},
                "any": {"anyOf": [{"type": "string"}, {"type": "null"}]},
                "one": {"oneOf": [{"type": "number"}, {"type": "array", "items": {"type": "number"}}]},
                "same": {"type": ["integer", "number"]}
            })),
            "{ any: string | null; list: string[]; loose: unknown[]; mixed: (string | number)[]; one: number | number[]; same: number }"
        );
    }

    #[test]
    fn enum_and_const() {
        assert_eq!(
            args_type(json!({
                "unit": {"type": "string", "enum": ["c", "f"]},
                "level": {"enum": [1, "two", null, true]},
                "fixed": {"const": "only"},
                "units": {"type": "array", "items": {"enum": ["a", "b"]}}
            })),
            r#"{ fixed: "only"; level: 1 | "two" | null | true; unit: "c" | "f"; units: ("a" | "b")[] }"#
        );
    }

    #[test]
    fn nested_objects() {
        assert_eq!(
            args_type(json!({
                "where": {
                    "type": "object",
                    "properties": {
                        "city": {"type": "string"},
                        "at": {"type": "object", "properties": {"lat": {"type": "number"}}}
                    },
                    "required": ["city"]
                },
                "rows": {"type": "array", "items": {"type": "object", "properties": {"id": {"type": "integer"}}}}
            })),
            "{ rows: { id?: number }[]; where: { at?: { lat?: number }; city: string } }"
        );
    }

    #[test]
    fn unknown_schema_parts() {
        assert_eq!(
            args_type(json!({
                "ref": {"$ref": "#/definitions/x"},
                "bare": {},
                "odd": {"type": "date"},
                "open": {"type": "object"},
                "flag": true,
                "not": {"not": {"type": "string"}}
            })),
            "{ bare: unknown; flag: unknown; not: unknown; odd: unknown; open: unknown; ref: unknown }"
        );
    }

    #[test]
    fn a_schema_nested_too_deep() {
        // The property is level 1. Ten arrays, one inside the other.
        let mut schema = json!({"type": "string"});
        for _ in 0..10 {
            schema = json!({"type": "array", "items": schema});
        }
        assert_eq!(
            args_type(json!({"p": schema})),
            format!("{{ p: unknown{} }}", "[]".repeat(MAX_DEPTH))
        );
    }

    #[test]
    fn return_type_from_the_output_schema() {
        let mut with_output = tool("t", "", json!({"type": "object"}));
        with_output.output_schema = Some(json!({
            "type": "object",
            "properties": {"sum": {"type": "number"}},
            "required": ["sum"]
        }));
        assert_eq!(
            api_for(with_output).text,
            "declare const tools: {\n  t(args: {}): Promise<{ sum: number }>;\n};\n"
        );
    }

    #[test]
    fn a_tool_with_no_properties() {
        for schema in [
            json!({"type": "object"}),
            json!({}),
            json!({"type": "object", "properties": {}}),
            json!(null),
        ] {
            assert_eq!(
                api_for(tool("ping", "", schema.clone())).text,
                "declare const tools: {\n  ping(args: {}): Promise<unknown>;\n};\n",
                "{schema}"
            );
        }
    }

    #[test]
    fn descriptions_become_comments() {
        let api = api_for(tool(
            "t",
            "First line.\r\nSecond line.\n\nLast\u{7} line.",
            json!({
                "type": "object",
                "properties": {
                    "city": {"type": "string", "description": "The city name."},
                    "days": {"type": "integer"},
                    "where": {
                        "type": "object",
                        "properties": {"lat": {"type": "number", "description": "Degrees\nnorth."}}
                    }
                },
                "required": ["city"]
            }),
        ));
        assert_eq!(
            api.text,
            "declare const tools: {
  /**
   * First line.
   * Second line.
   *
   * Last line.
   */
  t(args: {
    /** The city name. */
    city: string;
    days?: number;
    where?: {
      /**
       * Degrees
       * north.
       */
      lat?: number;
    };
  }): Promise<unknown>;
};
"
        );
    }

    #[test]
    fn several_tools_keep_their_order() {
        let list = ToolList::new(vec![
            tool("b", "Second in the alphabet.", json!({})),
            tool("a", "", json!({})),
        ]);
        assert_eq!(
            typescript_api(&list, usize::MAX).text,
            "declare const tools: {\n  /** Second in the alphabet. */\n  b(args: {}): Promise<unknown>;\n  a(args: {}): Promise<unknown>;\n};\n"
        );
        assert_eq!(
            typescript_api(&ToolList::default(), usize::MAX).text,
            "declare const tools: {\n};\n"
        );
    }

    #[test]
    fn the_short_form_past_the_size_limit() {
        let schema = json!({"type": "object", "properties": {"a": {"type": "string"}}});
        let list = ToolList::new(vec![
            tool("first", "Line one.\nLine two.", schema.clone()),
            tool("get-item", "", schema),
        ]);
        let full = typescript_api(&list, usize::MAX);
        assert!(!full.shortened);

        // Exactly at the limit, the full text stays.
        assert_eq!(typescript_api(&list, full.text.len()), full);

        let short = typescript_api(&list, full.text.len() - 1);
        assert!(short.shortened);
        assert_eq!(
            short.text,
            "declare const tools: {\n  /** Line one. */ first(args: object): Promise<unknown>;\n  \"get-item\"(args: object): Promise<unknown>;\n};\n"
        );
    }

    #[test]
    fn a_description_cannot_end_its_comment() {
        let api = api_for(tool(
            "t",
            "ok */ evil(): void; /* x",
            json!({"type": "object"}),
        ));
        assert!(!api.text.contains("*/ evil"));
        assert_eq!(api.text.matches("*/").count(), 1); // only the real end of the comment

        // The same holds for the short form.
        let list = ToolList::new(vec![tool("t", "ok */ evil(): void; /* x", json!({}))]);
        let short = typescript_api(&list, 1);
        assert!(short.shortened);
        assert_eq!(short.text.matches("*/").count(), 1);
    }

    #[test]
    fn a_property_description_cannot_end_its_comment() {
        let api = api_for(tool(
            "t",
            "",
            json!({"type": "object", "properties": {
                "p": {"type": "string", "description": "x */ }): Promise<void>; evil(args: {"}
            }}),
        ));
        assert_eq!(api.text.matches("*/").count(), 1);
        assert_eq!(api.text.matches("Promise<").count(), 2); // one real, one inside the comment
        assert!(api.text.contains("x *\\/ })"));
    }

    #[test]
    fn a_name_with_quotes_backslashes_or_line_breaks_stays_one_member() {
        for name in [
            "a\"b",
            "a\\b",
            "a\nb(): void; evil",
            "a-b",
            "1abc",
            "класс",
            "",
            "a b",
        ] {
            let api = api_for(tool(
                name,
                "d",
                json!({"type":"object","properties":{name:{"type":"string"}}}),
            ));
            assert_eq!(
                api.text.lines().filter(|l| l.contains("Promise<")).count(),
                1,
                "{name:?}"
            );
            assert!(
                api.text.contains(&serde_json::to_string(name).unwrap()),
                "{name:?}"
            );
            assert_eq!(api.text.lines().count(), 4, "{name:?}: {}", api.text);
        }
    }

    #[test]
    fn identifier_names_are_written_bare() {
        let api = api_for(tool(
            "$get_Item2",
            "",
            json!({"type": "object", "properties": {"_id$": {"type": "string"}}}),
        ));
        assert_eq!(
            api.text,
            "declare const tools: {\n  $get_Item2(args: { _id$?: string }): Promise<unknown>;\n};\n"
        );
    }

    #[test]
    fn enum_text_cannot_leave_its_literal() {
        let ty = args_type(json!({"e": {"enum": ["a\" | evil", "line\nbreak", "*/"]}}));
        assert_eq!(ty, r#"{ e: "a\" | evil" | "line\nbreak" | "*/" }"#);
    }

    #[test]
    fn arguments_that_cannot_be_read_are_an_open_object() {
        for schema in [
            json!({"$ref": "#/$defs/x"}),
            json!({"allOf": [{"$ref": "#/$defs/x"}]}),
            json!({"type": "object", "anyOf": [{"$ref": "#/$defs/x"}, {"$ref": "#/$defs/y"}]}),
            json!({"type": "object", "additionalProperties": true}),
            json!({"type": "object", "additionalProperties": {"type": "string"}}),
        ] {
            let text = api_for(tool("t", "", schema.clone())).text;
            assert!(
                text.contains("  t(args: object): Promise"),
                "{schema}: {text}"
            );
        }
        let closed = json!({"type": "object", "additionalProperties": false});
        assert!(api_for(tool("t", "", closed)).text.contains("t(args: {})"));
    }

    #[test]
    fn properties_win_over_a_union_beside_them() {
        let schema = json!({
            "type": "object",
            "properties": {"a": {"type": "string"}, "b": {"type": "string"}},
            "anyOf": [{"required": ["a"]}, {"required": ["b"]}]
        });
        let text = api_for(tool("t", "", schema)).text;
        assert!(
            text.contains("t(args: { a?: string; b?: string })"),
            "{text}"
        );
    }
}
