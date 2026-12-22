//! Policy: which tool calls may pass.
//!
//! Checks run in a fixed order: deny list, argument rules, allow list, default.
//! The first check that decides wins.

use anyhow::Context;
use regex::Regex;
use serde_json::Value;

use crate::config::{DefaultAction, PolicyConfig};

#[derive(Debug, PartialEq)]
pub enum Decision {
    Allow,
    /// Blocked. The text is the reason, written for the model that made the call.
    Deny(String),
}

pub struct Policy {
    default: DefaultAction,
    allow: Vec<String>,
    deny: Vec<String>,
    rules: Vec<Rule>,
}

/// An argument rule with its regex compiled once, at startup.
struct Rule {
    tool: String,
    path: String,
    pattern: Regex,
}

impl Policy {
    /// Fails when an argument rule holds an invalid regex.
    pub fn from_config(config: &PolicyConfig) -> anyhow::Result<Policy> {
        let mut rules = Vec::new();
        for rule in &config.argument_rules {
            let pattern = Regex::new(&rule.pattern).with_context(|| {
                format!(
                    "invalid pattern in the argument rule for tool {}",
                    rule.tool
                )
            })?;
            rules.push(Rule {
                tool: rule.tool.clone(),
                path: rule.path.clone(),
                pattern,
            });
        }
        Ok(Policy {
            default: config.default,
            allow: config.allow.clone(),
            deny: config.deny.clone(),
            rules,
        })
    }

    pub fn check_call(&self, tool: &str, arguments: &Value) -> Decision {
        if matches_any(&self.deny, tool) {
            return Decision::Deny(format!("tool \"{tool}\" is on the deny list"));
        }
        for rule in self
            .rules
            .iter()
            .filter(|rule| wildcard_match(&rule.tool, tool))
        {
            if rule.blocks(arguments) {
                return Decision::Deny(format!(
                    "argument \"{}\" of tool \"{tool}\" matches a blocked pattern",
                    rule.path
                ));
            }
        }
        if matches_any(&self.allow, tool) || self.default == DefaultAction::Allow {
            return Decision::Allow;
        }
        Decision::Deny(format!("tool \"{tool}\" is not allowed by default"))
    }

    /// Whether the client may see this tool in a `tools/list` result.
    ///
    /// Only the name counts here. An argument rule blocks some calls of a tool,
    /// so the tool itself stays visible.
    pub fn tool_visible(&self, tool: &str) -> bool {
        if matches_any(&self.deny, tool) {
            return false;
        }
        matches_any(&self.allow, tool) || self.default == DefaultAction::Allow
    }
}

impl Rule {
    fn blocks(&self, arguments: &Value) -> bool {
        match lookup_path(arguments, &self.path) {
            // A string is matched as it is. `to_string` would add JSON quotes.
            Some(Value::String(text)) => self.pattern.is_match(text),
            Some(other) => self.pattern.is_match(&other.to_string()),
            None => false,
        }
    }
}

fn matches_any(patterns: &[String], tool: &str) -> bool {
    patterns.iter().any(|pattern| wildcard_match(pattern, tool))
}

/// Matches a tool name against a pattern. `*` stands for any run of characters,
/// also an empty one. Every other character matches only itself.
pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    // "a*b*c" splits into the pieces "a", "b", "c". The text must start with
    // the first piece, end with the last, and hold the others in between, in order.
    let mut pieces = pattern.split('*');
    let first = pieces.next().unwrap_or_default();
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let mut middle: Vec<&str> = pieces.collect();
    let Some(last) = middle.pop() else {
        // The pattern has no `*`, so it must match the whole text.
        return rest.is_empty();
    };
    for piece in middle {
        match rest.find(piece) {
            Some(at) => rest = &rest[at + piece.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

/// Follows a dot path like `options.targets.0` into the arguments.
/// A numeric segment indexes an array.
pub fn lookup_path<'a>(arguments: &'a Value, dot_path: &str) -> Option<&'a Value> {
    let mut current = arguments;
    for segment in dot_path.split('.') {
        current = match current {
            Value::Object(fields) => fields.get(segment)?,
            Value::Array(items) => items.get(segment.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use serde_json::json;

    fn policy(policy_toml: &str) -> Policy {
        let config = Config::from_toml(policy_toml).unwrap();
        Policy::from_config(&config.policy).unwrap()
    }

    fn deny(reason: &str) -> Decision {
        Decision::Deny(reason.to_string())
    }

    const ETC_RULE: &str = r#"
        [[policy.argument_rules]]
        tool = "write_file"
        path = "path"
        pattern = "^/etc/"
    "#;

    #[test]
    fn wildcard_matches() {
        assert!(wildcard_match("delete_*", "delete_file"));
        assert!(wildcard_match("*", "x"));
        assert!(wildcard_match("*", ""));
        assert!(wildcard_match("a*c", "abc"));
        assert!(wildcard_match("a*c", "ac"));
        assert!(wildcard_match("a*b*c", "a1b2c"));
        assert!(wildcard_match("*_file", "read_file"));
        assert!(wildcard_match("read", "read"));
    }

    #[test]
    fn wildcard_rejects() {
        assert!(!wildcard_match("read", "read_file"));
        assert!(!wildcard_match("delete_*", "undelete_file"));
        assert!(!wildcard_match("*_file", "file_reader"));
        assert!(!wildcard_match("ab*b", "ab"));
        // Only `*` is special. A dot is a plain dot.
        assert!(!wildcard_match("a.c", "abc"));
        assert!(wildcard_match("a.c", "a.c"));
    }

    #[test]
    fn lookup_reaches_nested_fields_and_arrays() {
        let arguments = json!({"a": {"b": [10, 20]}, "top": "x"});
        assert_eq!(lookup_path(&arguments, "top"), Some(&json!("x")));
        assert_eq!(lookup_path(&arguments, "a.b.1"), Some(&json!(20)));
        assert_eq!(lookup_path(&arguments, "a.x"), None);
        assert_eq!(lookup_path(&arguments, "a.b.7"), None);
        assert_eq!(lookup_path(&arguments, "top.deeper"), None);
    }

    #[test]
    fn empty_policy_allows_everything() {
        let policy = policy("");
        assert_eq!(policy.check_call("anything", &json!({})), Decision::Allow);
        assert!(policy.tool_visible("anything"));
    }

    #[test]
    fn deny_list_blocks() {
        let policy = policy("[policy]\ndeny = [\"delete_*\"]");
        assert_eq!(
            policy.check_call("delete_file", &json!({})),
            deny("tool \"delete_file\" is on the deny list")
        );
        assert_eq!(policy.check_call("read_file", &json!({})), Decision::Allow);
    }

    #[test]
    fn deny_wins_over_allow() {
        let policy = policy("[policy]\nallow = [\"delete_file\"]\ndeny = [\"delete_*\"]");
        assert_eq!(
            policy.check_call("delete_file", &json!({})),
            deny("tool \"delete_file\" is on the deny list")
        );
    }

    #[test]
    fn allow_list_passes_when_default_is_deny() {
        let policy = policy("[policy]\ndefault = \"deny\"\nallow = [\"read_*\"]");
        assert_eq!(policy.check_call("read_file", &json!({})), Decision::Allow);
        assert_eq!(
            policy.check_call("write_file", &json!({})),
            deny("tool \"write_file\" is not allowed by default")
        );
    }

    #[test]
    fn argument_rule_blocks_on_match() {
        let policy = policy(ETC_RULE);
        assert_eq!(
            policy.check_call("write_file", &json!({"path": "/etc/passwd"})),
            deny("argument \"path\" of tool \"write_file\" matches a blocked pattern")
        );
        assert_eq!(
            policy.check_call("write_file", &json!({"path": "/tmp/a"})),
            Decision::Allow
        );
    }

    #[test]
    fn argument_rule_applies_only_to_its_tool() {
        let policy = policy(ETC_RULE);
        assert_eq!(
            policy.check_call("read_file", &json!({"path": "/etc/passwd"})),
            Decision::Allow
        );
    }

    #[test]
    fn argument_rule_ignores_a_missing_argument() {
        let policy = policy(ETC_RULE);
        assert_eq!(policy.check_call("write_file", &json!({})), Decision::Allow);
    }

    #[test]
    fn argument_rule_beats_allow_list() {
        let policy = policy(&format!(
            "[policy]\ndefault = \"deny\"\nallow = [\"write_file\"]\n{ETC_RULE}"
        ));
        assert_eq!(
            policy.check_call("write_file", &json!({"path": "/etc/passwd"})),
            deny("argument \"path\" of tool \"write_file\" matches a blocked pattern")
        );
        assert_eq!(
            policy.check_call("write_file", &json!({"path": "/tmp/a"})),
            Decision::Allow
        );
    }

    #[test]
    fn argument_rule_matches_non_string_on_json_text() {
        let policy =
            policy("[[policy.argument_rules]]\ntool = \"*\"\npath = \"count\"\npattern = \"^5$\"");
        assert!(matches!(
            policy.check_call("any", &json!({"count": 5})),
            Decision::Deny(_)
        ));
        assert_eq!(
            policy.check_call("any", &json!({"count": 50})),
            Decision::Allow
        );
        // A string is matched as it is, without JSON quotes.
        assert!(matches!(
            policy.check_call("any", &json!({"count": "5"})),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn argument_rule_reaches_nested_arguments() {
        let policy = policy(
            "[[policy.argument_rules]]\ntool = \"run\"\npath = \"options.target\"\npattern = \"prod\"",
        );
        let arguments = json!({"options": {"target": "prod-db"}});
        assert!(matches!(
            policy.check_call("run", &arguments),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn invalid_regex_is_an_error() {
        let config = Config::from_toml(
            "[[policy.argument_rules]]\ntool = \"x\"\npath = \"p\"\npattern = \"(\"",
        )
        .unwrap();
        let error = Policy::from_config(&config.policy)
            .err()
            .expect("must fail");
        assert!(format!("{error:#}").contains("pattern"), "error: {error:#}");
    }

    #[test]
    fn tool_visible_follows_the_lists_and_the_default() {
        let open = policy("[policy]\ndeny = [\"delete_*\"]");
        assert!(open.tool_visible("read_file"));
        assert!(!open.tool_visible("delete_file"));

        let closed = policy("[policy]\ndefault = \"deny\"\nallow = [\"read_*\"]");
        assert!(closed.tool_visible("read_file"));
        assert!(!closed.tool_visible("write_file"));
    }

    #[test]
    fn tool_visible_ignores_argument_rules() {
        // The rule blocks some calls of the tool, not the tool itself.
        assert!(policy(ETC_RULE).tool_visible("write_file"));
    }
}
