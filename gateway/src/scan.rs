//! The gateway's three scan targets: the audit log, tool arguments, tool results.
//!
//! Each target has its own [`Scanner`], because each has its own rule groups.
//! A target that is off has no scanner and costs nothing.

use std::collections::BTreeMap;

use anyhow::Context;
use scanner::{JsonFinding, ScanConfig, Scanner};
use serde_json::Value;

use crate::audit::{FindingSummary, Place};
use crate::config::{ScanAction, ScanSection};

/// The places in a tool result that hold base64 payloads: image and audio
/// data, and the bytes of an embedded resource. Random bytes can look like a
/// token, and a marker in them would break the file. Nothing else is skipped.
pub const RESULT_SKIP: [&str; 2] = ["content.*.data", "content.*.resource.blob"];

/// What the arguments target decided about one call.
#[derive(Debug, PartialEq)]
pub enum ArgumentCheck {
    Pass,
    /// The arguments were changed in place. They now hold markers.
    Redacted,
    /// The call must not reach the server. The text is the reason, with no secret in it.
    Blocked(String),
}

/// What the results target decided about one tool result.
#[derive(Debug, PartialEq)]
pub enum ResultCheck {
    Clean,
    /// The result was changed in place. It now holds markers.
    Redacted(Vec<FindingSummary>),
    /// The result must not reach the client. It holds markers now, like a redacted one.
    Blocked(Vec<FindingSummary>),
}

/// What the results target decided about a server line that is not one readable answer.
#[derive(Debug, PartialEq)]
pub enum TextCheck {
    Clean,
    /// The line with markers in place of the findings.
    Redacted(String, Vec<FindingSummary>),
    /// The line must not reach the client.
    Blocked(Vec<FindingSummary>),
}

pub struct Scanners {
    audit: Option<Scanner>,
    arguments: Option<(Scanner, ScanAction)>,
    results: Option<(Scanner, ScanAction)>,
}

impl Scanners {
    /// Fails on an invalid rule, also when every target is off.
    pub fn from_config(config: &ScanSection) -> anyhow::Result<Scanners> {
        let rules = ScanConfig {
            disable: config.disable.clone(),
            allow: config.allow.clone(),
            rules: config.rules.clone(),
        };
        let build = |groups: &[scanner::Group]| {
            Scanner::new(&rules, groups).context("invalid [scan] section")
        };
        // A scanner for no groups still checks every rule of the config.
        build(&[])?;

        let target = |action: ScanAction, groups: &[scanner::Group]| {
            if action == ScanAction::Off || groups.is_empty() {
                return Ok(None);
            }
            build(groups).map(|scanner| Some((scanner, action)))
        };
        Ok(Scanners {
            audit: if config.audit.groups.is_empty() {
                None
            } else {
                Some(build(&config.audit.groups)?)
            },
            arguments: target(config.arguments.action, &config.arguments.groups)?,
            results: target(config.results.action, &config.results.groups)?,
        })
    }

    /// The arguments as they may appear in the audit log, and what the audit scanner found in them.
    pub fn for_audit(&self, arguments: &Value) -> (Value, Vec<FindingSummary>) {
        let mut logged = arguments.clone();
        let Some(scanner) = &self.audit else {
            return (logged, Vec::new());
        };
        let findings = scanner.redact_json(&mut logged, &[]);
        (logged, summarize(Place::Arguments, &findings))
    }

    /// A `detail` text as it may appear in the audit log.
    pub fn audit_text(&self, text: &str) -> String {
        match &self.audit {
            Some(scanner) => scanner.redact(text).text.into_owned(),
            None => text.to_string(),
        }
    }

    /// Applies the arguments target to the arguments of one call.
    pub fn check_arguments(&self, tool: &str, arguments: &mut Value) -> ArgumentCheck {
        let Some((scanner, action)) = &self.arguments else {
            return ArgumentCheck::Pass;
        };
        // A blocked call keeps its arguments as they came, so the scan runs on a copy.
        let mut redacted = arguments.clone();
        let findings = scanner.redact_json(&mut redacted, &[]);
        let Some(first) = findings.first() else {
            return ArgumentCheck::Pass;
        };
        if *action == ScanAction::Block {
            return ArgumentCheck::Blocked(format!(
                "argument \"{}\" of tool \"{tool}\" holds sensitive data (rule {})",
                first.path, first.rule
            ));
        }
        *arguments = redacted;
        ArgumentCheck::Redacted
    }

    /// Applies the results target to the `result` member of a `tools/call` response.
    pub fn check_result(&self, result: &mut Value) -> ResultCheck {
        let Some((scanner, action)) = &self.results else {
            return ResultCheck::Clean;
        };
        // In place, with no copy: a result can be megabytes, and a clean one stays as it is.
        let findings = scanner.redact_json(result, &RESULT_SKIP);
        if findings.is_empty() {
            return ResultCheck::Clean;
        }
        let summary = summarize(Place::Result, &findings);
        if *action == ScanAction::Block {
            return ResultCheck::Blocked(summary);
        }
        ResultCheck::Redacted(summary)
    }

    /// Applies the results target to a server line as plain text.
    ///
    /// For a line the gateway cannot read as one answer: text that is not
    /// JSON, or a batch. It may still hold a tool result, and a client with
    /// another parser may read it. A text scan cannot see through JSON
    /// escapes, and it knows no skip paths. It is the last line of defence,
    /// not the normal path.
    pub fn check_text(&self, line: &str) -> TextCheck {
        let Some((scanner, action)) = &self.results else {
            return TextCheck::Clean;
        };
        let redacted = scanner.redact(line);
        if redacted.findings.is_empty() {
            return TextCheck::Clean;
        }
        let mut counts: BTreeMap<&str, u32> = BTreeMap::new();
        for finding in &redacted.findings {
            *counts.entry(&finding.rule).or_default() += 1;
        }
        let summary = counts
            .into_iter()
            .map(|(rule, count)| FindingSummary {
                place: Place::Result,
                rule: rule.to_string(),
                count,
            })
            .collect();
        if *action == ScanAction::Block {
            return TextCheck::Blocked(summary);
        }
        TextCheck::Redacted(redacted.text.into_owned(), summary)
    }
}

/// The reason text for a blocked result. It names the rules, never a value.
pub fn result_block_reason(findings: &[FindingSummary]) -> String {
    let rules: Vec<&str> = findings
        .iter()
        .map(|finding| finding.rule.as_str())
        .collect();
    format!(
        "the tool result holds sensitive data (rules: {})",
        rules.join(", ")
    )
}

/// One entry per rule, sorted by rule id, with how often the rule matched.
fn summarize(place: Place, findings: &[JsonFinding]) -> Vec<FindingSummary> {
    let mut counts: BTreeMap<&str, u32> = BTreeMap::new();
    for finding in findings {
        *counts.entry(&finding.rule).or_default() += 1;
    }
    counts
        .into_iter()
        .map(|(rule, count)| FindingSummary {
            place,
            rule: rule.to_string(),
            count,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use serde_json::json;

    fn scanners(config_toml: &str) -> Scanners {
        let config = Config::from_toml(config_toml).unwrap();
        Scanners::from_config(&config.scan).unwrap()
    }

    /// Token-shaped, and put together at run time.
    fn token() -> String {
        format!("ghp_{}", "A".repeat(36))
    }

    const MARKER: &str = "[REDACTED:github_token]";

    fn summary(place: Place, rule: &str, count: u32) -> FindingSummary {
        FindingSummary {
            place,
            rule: rule.to_string(),
            count,
        }
    }

    fn text_result(text: &str) -> Value {
        json!({"content": [{"type": "text", "text": text}]})
    }

    // ---- Audit ----

    #[test]
    fn audit_redacts_all_groups_by_default() {
        let arguments = json!({"text": token(), "to": "jane@example.com", "n": 5});
        let (logged, found) = scanners("").for_audit(&arguments);
        assert_eq!(
            logged,
            json!({"text": MARKER, "to": "[REDACTED:email]", "n": 5})
        );
        assert_eq!(
            found,
            [
                summary(Place::Arguments, "email", 1),
                summary(Place::Arguments, "github_token", 1)
            ]
        );
    }

    #[test]
    fn audit_counts_per_rule() {
        let arguments = json!({"a": token(), "b": [format!("x {} y {}", token(), token())]});
        let (_, found) = scanners("").for_audit(&arguments);
        assert_eq!(found, [summary(Place::Arguments, "github_token", 3)]);
    }

    #[test]
    fn audit_off_with_empty_groups() {
        let scanners = scanners("[scan.audit]\ngroups = []");
        let arguments = json!({"text": token()});
        let (logged, found) = scanners.for_audit(&arguments);
        assert_eq!(logged, arguments);
        assert!(found.is_empty());
        assert_eq!(scanners.audit_text(&token()), token());
    }

    #[test]
    fn audit_text_redacts() {
        let text = format!("boom {}", token());
        assert_eq!(scanners("").audit_text(&text), format!("boom {MARKER}"));
        assert_eq!(scanners("").audit_text("boom"), "boom");
    }

    // ---- Arguments ----

    #[test]
    fn arguments_pass_by_default() {
        let mut arguments = json!({"text": token()});
        let check = scanners("").check_arguments("echo", &mut arguments);
        assert_eq!(check, ArgumentCheck::Pass);
        assert_eq!(arguments, json!({"text": token()}));
    }

    #[test]
    fn arguments_redact_in_place() {
        let scanners = scanners("[scan.arguments]\naction = \"redact\"");
        let mut arguments = json!({"text": token()});
        assert_eq!(
            scanners.check_arguments("echo", &mut arguments),
            ArgumentCheck::Redacted
        );
        assert_eq!(arguments, json!({"text": MARKER}));

        let mut clean = json!({"text": "hi"});
        assert_eq!(
            scanners.check_arguments("echo", &mut clean),
            ArgumentCheck::Pass
        );
    }

    #[test]
    fn arguments_block_names_tool_path_and_rule() {
        let scanners = scanners("[scan.arguments]\naction = \"block\"");
        let mut arguments = json!({"options": {"text": token()}});
        assert_eq!(
            scanners.check_arguments("echo", &mut arguments),
            ArgumentCheck::Blocked(
                "argument \"options.text\" of tool \"echo\" holds sensitive data (rule github_token)"
                    .to_string()
            )
        );
        // A blocked call is not forwarded, so its arguments stay as they came.
        assert_eq!(arguments, json!({"options": {"text": token()}}));
    }

    #[test]
    fn arguments_target_uses_its_own_groups() {
        let scanners = scanners("[scan.arguments]\naction = \"block\"");
        let mut arguments = json!({"to": "jane@example.com"});
        assert_eq!(
            scanners.check_arguments("echo", &mut arguments),
            ArgumentCheck::Pass
        );
    }

    // ---- Results ----

    #[test]
    fn results_redact_by_default() {
        let mut result = text_result(&token());
        let check = scanners("").check_result(&mut result);
        assert_eq!(
            check,
            ResultCheck::Redacted(vec![summary(Place::Result, "github_token", 1)])
        );
        assert_eq!(result, text_result(MARKER));
    }

    #[test]
    fn results_clean_is_clean() {
        let mut result = text_result("hi");
        assert_eq!(scanners("").check_result(&mut result), ResultCheck::Clean);
        assert_eq!(result, text_result("hi"));
    }

    #[test]
    fn results_skip_base64_payloads_only() {
        let mut image = json!({"content": [{"type": "image", "data": token(), "mimeType": "image/png"},
            {"type": "resource", "resource": {"uri": "file:///a", "blob": token()}}]});
        let before = image.clone();
        assert_eq!(scanners("").check_result(&mut image), ResultCheck::Clean);
        assert_eq!(image, before);

        let mut structured = json!({"structuredContent": {"data": token()}});
        assert!(matches!(
            scanners("").check_result(&mut structured),
            ResultCheck::Redacted(_)
        ));
        assert_eq!(structured, json!({"structuredContent": {"data": MARKER}}));
    }

    #[test]
    fn results_block() {
        let scanners = scanners("[scan.results]\naction = \"block\"");
        let mut result = text_result(&format!("{} and {JWT}", token()));
        let ResultCheck::Blocked(found) = scanners.check_result(&mut result) else {
            panic!("the result must be blocked");
        };
        assert_eq!(
            found,
            [
                summary(Place::Result, "github_token", 1),
                summary(Place::Result, "jwt", 1)
            ]
        );
        assert_eq!(
            result_block_reason(&found),
            "the tool result holds sensitive data (rules: github_token, jwt)"
        );
    }

    const JWT: &str = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.c2lnbmF0dXJlMTIz";

    #[test]
    fn results_off() {
        let scanners = scanners("[scan.results]\naction = \"off\"");
        let mut result = text_result(&token());
        assert_eq!(scanners.check_result(&mut result), ResultCheck::Clean);
        assert_eq!(result, text_result(&token()));
    }

    #[test]
    fn results_ignore_generic_and_pii_by_default() {
        let mut result = text_result("DB_PASSWORD=hunter2 jane@example.com");
        assert_eq!(scanners("").check_result(&mut result), ResultCheck::Clean);
    }

    // ---- Config ----

    #[test]
    fn bad_scan_config_fails_with_the_rule_name() {
        let config = Config::from_toml("[scan]\ndisable = [\"nope\"]").unwrap();
        let error = Scanners::from_config(&config.scan).err().unwrap();
        assert!(format!("{error:#}").contains("nope"), "{error:#}");
    }

    #[test]
    fn a_bad_rule_fails_even_when_every_target_is_off() {
        let config = Config::from_toml(
            "[scan]\ndisable = [\"nope\"]\n[scan.audit]\ngroups = []\n[scan.results]\naction = \"off\"",
        )
        .unwrap();
        assert!(Scanners::from_config(&config.scan).is_err());
    }

    #[test]
    fn custom_rule_and_allow_reach_every_target() {
        let scanners = scanners(&format!(
            "[scan]\nallow = [\"{}\"]\n[[scan.rules]]\nid = \"emp\"\ngroup = \"secret\"\npattern = 'EMP-\\d{{6}}'",
            token()
        ));
        let (logged, _) = scanners.for_audit(&json!({"a": "EMP-123456", "b": token()}));
        assert_eq!(logged, json!({"a": "[REDACTED:emp]", "b": token()}));

        let mut result = text_result(&format!("EMP-123456 {}", token()));
        assert!(matches!(
            scanners.check_result(&mut result),
            ResultCheck::Redacted(_)
        ));
        assert_eq!(result, text_result(&format!("[REDACTED:emp] {}", token())));
    }

    // ---- Lines the gateway cannot read ----

    #[test]
    fn text_check_redacts_by_default() {
        let line = format!("not json, but a key: {}", token());
        assert_eq!(
            scanners("").check_text(&line),
            TextCheck::Redacted(
                format!("not json, but a key: {MARKER}"),
                vec![summary(Place::Result, "github_token", 1)]
            )
        );
        assert_eq!(scanners("").check_text("not json"), TextCheck::Clean);
    }

    #[test]
    fn text_check_follows_the_results_target() {
        let line = format!("key: {}", token());
        let blocking = scanners("[scan.results]\naction = \"block\"");
        assert_eq!(
            blocking.check_text(&line),
            TextCheck::Blocked(vec![summary(Place::Result, "github_token", 1)])
        );
        let off = scanners("[scan.results]\naction = \"off\"");
        assert_eq!(off.check_text(&line), TextCheck::Clean);
    }
}
