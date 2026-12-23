//! Redaction of JSON values: every string is scanned, nothing else changes.

use serde_json::Value;

use crate::check::is_placeholder;
use crate::scanner::KEY_NAME_RULE;
use crate::{Group, Scanner, marker};

/// One finding inside a JSON value. It never holds the matched text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonFinding {
    /// A dot path to the string, like `content.0.text`. The root is "".
    pub path: String,
    pub rule: String,
    pub group: Group,
}

/// One step from a value to a value inside it.
enum Step<'v> {
    Key(&'v str),
    Index(usize),
}

impl Scanner {
    /// Redacts every string value in place and returns the findings in walk order.
    ///
    /// Keys, numbers, booleans, and null are never read as text and never changed.
    /// `skip` holds dot paths, where `*` stands for any array index. A value
    /// at a skipped path stays untouched, with everything under it.
    pub fn redact_json(&self, value: &mut Value, skip: &[&str]) -> Vec<JsonFinding> {
        let skip: Vec<Vec<&str>> = skip.iter().map(|path| path.split('.').collect()).collect();
        let mut findings = Vec::new();
        self.walk(value, &mut Vec::new(), &skip, &mut findings);
        findings
    }

    fn walk<'v>(
        &self,
        value: &'v mut Value,
        path: &mut Vec<Step<'v>>,
        skip: &[Vec<&str>],
        findings: &mut Vec<JsonFinding>,
    ) {
        if skip.iter().any(|pattern| matches_path(pattern, path)) {
            return;
        }
        match value {
            Value::String(text) => self.redact_string(text, path, findings),
            Value::Array(items) => {
                for (index, item) in items.iter_mut().enumerate() {
                    path.push(Step::Index(index));
                    self.walk(item, path, skip, findings);
                    path.pop();
                }
            }
            Value::Object(members) => {
                for (key, member) in members.iter_mut() {
                    path.push(Step::Key(key));
                    self.walk(member, path, skip, findings);
                    path.pop();
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }

    fn redact_string(&self, text: &mut String, path: &[Step], findings: &mut Vec<JsonFinding>) {
        let redacted = self.redact(text);
        // The key-name rule looks at the key directly above the string. A string
        // inside an array has an index above it, so the rule does not apply.
        let named_secret = matches!(path.last(), Some(Step::Key(key)) if self.key_names_a_secret(key))
            && !is_placeholder(text)
            && !self.is_allowed(text);

        let replacement = if named_secret {
            // The whole value goes. A text rule that found something inside it names
            // the marker, because it says more than "the key looked secret".
            let (rule, group) = redacted
                .findings
                .iter()
                .min_by_key(|finding| (finding.group, finding.start))
                .map_or((KEY_NAME_RULE, Group::Generic), |finding| {
                    (finding.rule.as_str(), finding.group)
                });
            findings.push(JsonFinding {
                path: dot_path(path),
                rule: rule.to_string(),
                group,
            });
            marker(rule)
        } else if redacted.findings.is_empty() {
            return;
        } else {
            findings.extend(redacted.findings.iter().map(|finding| JsonFinding {
                path: dot_path(path),
                rule: finding.rule.clone(),
                group: finding.group,
            }));
            redacted.text.into_owned()
        };
        *text = replacement;
    }
}

/// Whether a skip pattern names exactly this path.
fn matches_path(pattern: &[&str], path: &[Step]) -> bool {
    pattern.len() == path.len()
        && pattern.iter().zip(path).all(|(wanted, step)| match step {
            // `*` is for indexes only, so a key spelled `*` cannot hide a value.
            Step::Key(key) => *wanted != "*" && wanted == key,
            Step::Index(index) => *wanted == "*" || *wanted == index.to_string(),
        })
}

fn dot_path(path: &[Step]) -> String {
    let steps: Vec<String> = path
        .iter()
        .map(|step| match step {
            Step::Key(key) => key.to_string(),
            Step::Index(index) => index.to_string(),
        })
        .collect();
    steps.join(".")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CustomRule, ScanConfig};
    use serde_json::json;

    fn config() -> ScanConfig {
        ScanConfig {
            rules: vec![CustomRule {
                id: "emp".into(),
                group: Group::Pii,
                pattern: r"EMP-\d{6}".into(),
            }],
            ..ScanConfig::default()
        }
    }

    fn all() -> Scanner {
        Scanner::new(&config(), &Group::ALL).unwrap()
    }

    fn secrets() -> Scanner {
        Scanner::new(&config(), &[Group::Secret]).unwrap()
    }

    /// Token-shaped, and put together at run time.
    fn token() -> String {
        format!("ghp_{}", "A".repeat(36))
    }

    fn paths(findings: &[JsonFinding]) -> Vec<&str> {
        let mut paths: Vec<&str> = findings.iter().map(|found| found.path.as_str()).collect();
        paths.sort_unstable();
        paths
    }

    #[test]
    fn redacts_strings_at_any_depth() {
        let mut value = json!({"user": "bob", "note": "id EMP-123456",
            "list": ["EMP-000001", 7, null], "n": 123456});
        let found = all().redact_json(&mut value, &[]);
        assert_eq!(
            value,
            json!({"user": "bob", "note": "id [REDACTED:emp]",
                "list": ["[REDACTED:emp]", 7, null], "n": 123456})
        );
        assert_eq!(paths(&found), ["list.0", "note"]);
        assert!(
            found
                .iter()
                .all(|f| f.rule == "emp" && f.group == Group::Pii)
        );
    }

    #[test]
    fn root_string_has_an_empty_path() {
        let mut value = json!("EMP-123456");
        let found = all().redact_json(&mut value, &[]);
        assert_eq!(value, json!("[REDACTED:emp]"));
        assert_eq!(paths(&found), [""]);
    }

    #[test]
    fn keys_are_never_changed() {
        let mut value = json!({"EMP-123456": "x"});
        let found = all().redact_json(&mut value, &[]);
        assert_eq!(value, json!({"EMP-123456": "x"}));
        assert!(found.is_empty());
    }

    #[test]
    fn one_string_can_hold_several_findings() {
        let mut value = json!({"a": "EMP-000001 EMP-000002"});
        let found = all().redact_json(&mut value, &[]);
        assert_eq!(value, json!({"a": "[REDACTED:emp] [REDACTED:emp]"}));
        assert_eq!(paths(&found), ["a", "a"]);
    }

    #[test]
    fn key_name_rule_redacts_the_whole_value() {
        let mut value = json!({"db": {"password": "hunter2", "port": 5432}, "token": "",
            "api_key": "${KEY}", "max_tokens": "4096", "Authorization": "abc",
            "passwords": ["hunter2"]});
        let found = all().redact_json(&mut value, &[]);
        assert_eq!(
            value,
            json!({"db": {"password": "[REDACTED:generic_key_name]", "port": 5432}, "token": "",
                "api_key": "${KEY}", "max_tokens": "4096",
                "Authorization": "[REDACTED:generic_key_name]", "passwords": ["hunter2"]})
        );
        assert_eq!(paths(&found), ["Authorization", "db.password"]);
        assert!(
            found
                .iter()
                .all(|f| f.rule == "generic_key_name" && f.group == Group::Generic)
        );
    }

    #[test]
    fn key_name_rule_reads_the_end_of_the_key() {
        let mut value = json!({"clientSecret": "abc", "GITHUB_TOKEN": "abc", "secret_id": "abc"});
        all().redact_json(&mut value, &[]);
        assert_eq!(
            value,
            json!({"clientSecret": "[REDACTED:generic_key_name]",
                "GITHUB_TOKEN": "[REDACTED:generic_key_name]", "secret_id": "abc"})
        );
    }

    #[test]
    fn key_name_marker_takes_an_inner_secret_rule() {
        let mut value = json!({"token": format!("Bearer {}", token())});
        let found = all().redact_json(&mut value, &[]);
        assert_eq!(value, json!({"token": "[REDACTED:github_token]"}));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].rule, "github_token");
        assert_eq!(found[0].group, Group::Secret);
    }

    #[test]
    fn key_name_rule_needs_the_generic_group() {
        let mut value = json!({"password": "hunter2"});
        let found = secrets().redact_json(&mut value, &[]);
        assert_eq!(value, json!({"password": "hunter2"}));
        assert!(found.is_empty());
    }

    #[test]
    fn key_name_rule_can_be_disabled() {
        let mut config = config();
        config.disable = vec!["generic_key_name".into()];
        let scanner = Scanner::new(&config, &Group::ALL).unwrap();
        let mut value = json!({"password": "hunter2"});
        assert!(scanner.redact_json(&mut value, &[]).is_empty());
        assert_eq!(value, json!({"password": "hunter2"}));
    }

    #[test]
    fn key_name_rule_respects_the_allow_list() {
        let mut config = config();
        config.allow = vec!["hunter2".into()];
        let scanner = Scanner::new(&config, &Group::ALL).unwrap();
        let mut value = json!({"password": "hunter2"});
        assert!(scanner.redact_json(&mut value, &[]).is_empty());
    }

    #[test]
    fn generic_key_name_is_a_reserved_id() {
        let mut config = config();
        config.rules[0].id = "generic_key_name".into();
        let result = Scanner::new(&config, &Group::ALL);
        assert!(matches!(result, Err(crate::Error::DuplicateRule { .. })));
    }

    #[test]
    fn a_second_pass_changes_nothing() {
        let mut value = json!({"password": "hunter2", "note": "id EMP-123456"});
        all().redact_json(&mut value, &[]);
        let once = value.clone();
        let found = all().redact_json(&mut value, &[]);
        assert_eq!(value, once);
        assert!(found.is_empty());
    }

    #[test]
    fn skip_paths_protect_exact_positions() {
        let mut value = json!({"content": [
            {"type": "image", "data": token()},
            {"type": "text", "text": token()},
            {"type": "resource", "resource": {"blob": token(), "text": token()}}],
            "structuredContent": {"data": token()}});
        let found =
            secrets().redact_json(&mut value, &["content.*.data", "content.*.resource.blob"]);
        let marker = "[REDACTED:github_token]";
        assert_eq!(
            value,
            json!({"content": [
                {"type": "image", "data": token()},
                {"type": "text", "text": marker},
                {"type": "resource", "resource": {"blob": token(), "text": marker}}],
                "structuredContent": {"data": marker}})
        );
        assert_eq!(
            paths(&found),
            [
                "content.1.text",
                "content.2.resource.text",
                "structuredContent.data"
            ]
        );
    }

    #[test]
    fn a_skipped_path_protects_everything_under_it() {
        let mut value = json!({"raw": {"a": [token()], "b": token()}, "other": token()});
        let found = secrets().redact_json(&mut value, &["raw"]);
        assert_eq!(value["raw"], json!({"a": [token()], "b": token()}));
        assert_eq!(paths(&found), ["other"]);
    }

    #[test]
    fn star_matches_array_indexes_only() {
        let mut value = json!({"content": {"x": {"data": token()}}});
        let found =
            secrets().redact_json(&mut value, &["content.*.data", "content.*.resource.blob"]);
        assert_eq!(paths(&found), ["content.x.data"]);

        // Also not a key that is spelled `*`.
        let mut value = json!({"content": {"*": {"data": token()}}});
        let found = secrets().redact_json(&mut value, &["content.*.data"]);
        assert_eq!(paths(&found), ["content.*.data"]);
    }

    /// The value with every string emptied. Two values of the same shape give the same result.
    fn shape(value: &Value) -> Value {
        match value {
            Value::String(_) => json!(""),
            Value::Array(items) => items.iter().map(shape).collect(),
            Value::Object(members) => members
                .iter()
                .map(|(key, member)| (key.clone(), shape(member)))
                .collect(),
            other => other.clone(),
        }
    }

    #[test]
    fn shape_and_types_survive() {
        let mut value = json!({"a": [1, 1.5, 1e3, true, null, token(), {"password": "hunter2"}],
            "b": {"c": {"d": format!("x {} y", token())}}, "e": "", "f": [], "g": {}});
        let before = shape(&value);
        let found = all().redact_json(&mut value, &[]);
        assert_eq!(found.len(), 3);
        assert_eq!(shape(&value), before);
    }
}
