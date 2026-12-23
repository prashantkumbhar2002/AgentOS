//! The run log: one JSON line per run.
//!
//! A record holds the redacted code, names, outcome codes, and numbers. It
//! holds no tool arguments, no tool results, and no message text of an error.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::time::Duration;

use anyhow::Context;
use chrono::{DateTime, SecondsFormat, Utc};
use scanner::{Group, ScanConfig, Scanner};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::config::{LogSection, ScanSection};
use crate::engine::RunReport;

/// A longer tool name is cut in the log. Only a script can produce one.
const MAX_NAME_CHARS: usize = 128;

/// One line of the log. The keys are written in this order.
#[derive(Serialize)]
struct Record<'a> {
    ts: String,
    run: String,
    outcome: &'static str,
    duration_ms: u64,
    compute_ms: u64,
    code_sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<&'a str>,
    tool_calls: Vec<CallRecord>,
}

#[derive(Serialize)]
struct CallRecord {
    tool: String,
    outcome: &'static str,
    duration_ms: u64,
}

/// The open log file and the rules for what goes in it.
pub struct RunLog {
    file: File,
    scanner: Scanner,
    with_code: bool,
}

impl RunLog {
    /// Opens the file for appending. A bad scan rule fails here.
    pub fn open(log: &LogSection, scan: &ScanSection) -> anyhow::Result<RunLog> {
        let rules = ScanConfig {
            disable: scan.disable.clone(),
            allow: scan.allow.clone(),
            rules: scan.rules.clone(),
        };
        let scanner = Scanner::new(&rules, &Group::ALL).context("invalid [scan] section")?;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log.path)
            .with_context(|| format!("cannot open the run log {}", log.path.display()))?;
        Ok(RunLog {
            file,
            scanner,
            with_code: log.code,
        })
    }

    /// The JSON line for one run, without the line break.
    pub fn line(&self, run: u64, code: &str, report: &RunReport, now: DateTime<Utc>) -> String {
        let code_sha256 = Sha256::digest(code.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let redacted = self.with_code.then(|| self.scanner.redact(code));
        let record = Record {
            ts: now.to_rfc3339_opts(SecondsFormat::Millis, true),
            run: format!("r-{run:06}"),
            outcome: report.outcome.code(),
            duration_ms: millis(report.duration),
            compute_ms: millis(report.compute),
            code_sha256,
            code: redacted.as_ref().map(|redacted| redacted.text.as_ref()),
            tool_calls: report
                .tool_calls
                .iter()
                .map(|call| CallRecord {
                    tool: self.tool_name(&call.tool),
                    outcome: call.outcome.code(),
                    duration_ms: millis(call.duration),
                })
                .collect(),
        };
        serde_json::to_string(&record).expect("a record of strings and numbers is JSON")
    }

    /// `tools[text]({})` lets a script put any text here, tool data included.
    /// So the name is redacted first, then cut.
    fn tool_name(&self, name: &str) -> String {
        let redacted = self.scanner.redact(name);
        match redacted.text.char_indices().nth(MAX_NAME_CHARS) {
            Some((end, _)) => format!("{}…", &redacted.text[..end]),
            None => redacted.text.to_string(),
        }
    }

    /// Writes one line to the file.
    pub fn append(&mut self, line: &str) -> std::io::Result<()> {
        // One write call, so that two processes with the same file do not mix lines.
        self.file.write_all(format!("{line}\n").as_bytes())
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::TimeZone;
    use serde_json::Value;
    use tempfile::TempDir;

    use super::*;
    use crate::engine::{CallOutcome, Outcome, ScriptError, ToolCallRecord};

    fn open(folder: &TempDir, code: bool, scan: &str) -> anyhow::Result<RunLog> {
        let log = LogSection {
            path: folder.path().join("runs.jsonl"),
            code,
        };
        let scan = crate::config::SandboxConfig::from_toml(scan).unwrap().scan;
        RunLog::open(&log, &scan)
    }

    fn report() -> RunReport {
        RunReport {
            outcome: Outcome::Ok,
            value: Some("1".to_string()),
            console: String::new(),
            error: None,
            duration: Duration::from_micros(412_900),
            compute: Duration::from_millis(9),
            tool_calls: vec![
                ToolCallRecord {
                    tool: "list_issues".to_string(),
                    outcome: CallOutcome::Ok,
                    duration: Duration::from_millis(180),
                },
                ToolCallRecord {
                    tool: "add_label".to_string(),
                    outcome: CallOutcome::ToolError,
                    duration: Duration::from_millis(95),
                },
            ],
        }
    }

    fn time() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 24, 10, 15, 2).unwrap() + Duration::from_millis(114)
    }

    fn parsed(log: &RunLog, code: &str, report: &RunReport) -> Value {
        serde_json::from_str(&log.line(1, code, report, time())).unwrap()
    }

    /// Built at run time, so that no complete token is in the repository.
    fn token() -> String {
        format!("ghp_{}", "A".repeat(36))
    }

    #[test]
    fn a_record_has_the_spec_fields() {
        let folder = tempfile::tempdir().unwrap();
        let log = open(&folder, true, "").unwrap();
        // The hash is SHA-256 of "abc", a published test value.
        assert_eq!(
            log.line(17, "abc", &report(), time()),
            concat!(
                r#"{"ts":"2026-12-24T10:15:02.114Z","run":"r-000017","outcome":"ok","#,
                r#""duration_ms":412,"compute_ms":9,"#,
                r#""code_sha256":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad","#,
                r#""code":"abc","tool_calls":["#,
                r#"{"tool":"list_issues","outcome":"ok","duration_ms":180},"#,
                r#"{"tool":"add_label","outcome":"tool_error","duration_ms":95}]}"#
            )
        );
    }

    #[test]
    fn the_code_is_redacted_but_the_hash_is_of_the_original() {
        let folder = tempfile::tempdir().unwrap();
        let log = open(&folder, true, "").unwrap();
        let code = format!("return \"{}\";", token());
        let record = parsed(&log, &code, &report());
        assert_eq!(record["code"], "return \"[REDACTED:github_token]\";");

        let without_code = open(&folder, false, "").unwrap();
        let redacted = parsed(&log, "return \"[REDACTED:github_token]\";", &report());
        assert_ne!(record["code_sha256"], redacted["code_sha256"]);
        assert_eq!(
            record["code_sha256"],
            parsed(&without_code, &code, &report())["code_sha256"]
        );
    }

    #[test]
    fn the_code_is_left_out_when_the_config_says_so() {
        let folder = tempfile::tempdir().unwrap();
        let log = open(&folder, false, "").unwrap();
        let record = parsed(&log, "return 1;", &report());
        assert_eq!(record.get("code"), None);
        assert_eq!(record["code_sha256"].as_str().unwrap().len(), 64);
    }

    #[test]
    fn a_custom_scan_rule_applies() {
        let folder = tempfile::tempdir().unwrap();
        let rule =
            "[[scan.rules]]\nid = \"ticket\"\ngroup = \"generic\"\npattern = \"TICKET-[0-9]+\"";
        let log = open(&folder, true, rule).unwrap();
        let record = parsed(&log, "return 'TICKET-42';", &report());
        assert_eq!(record["code"], "return '[REDACTED:ticket]';");
    }

    #[test]
    fn an_allowed_value_is_kept() {
        let folder = tempfile::tempdir().unwrap();
        let log = open(&folder, true, &format!("[scan]\nallow = [\"{}\"]", token())).unwrap();
        let code = format!("return \"{}\";", token());
        assert_eq!(parsed(&log, &code, &report())["code"], code);
    }

    #[test]
    fn a_bad_scan_rule_fails_open() {
        let folder = tempfile::tempdir().unwrap();
        let error = open(&folder, true, "[scan]\ndisable = [\"nope\"]")
            .err()
            .unwrap();
        assert!(format!("{error:#}").contains("nope"), "{error:#}");
        // A bad rule leaves no empty log file behind.
        assert!(!folder.path().join("runs.jsonl").exists());
    }

    #[test]
    fn a_path_that_cannot_open_fails() {
        let log = LogSection {
            path: "/no/such/folder/runs.jsonl".into(),
            code: true,
        };
        let error = RunLog::open(&log, &ScanSection::default()).err().unwrap();
        assert!(
            format!("{error:#}").contains("/no/such/folder"),
            "{error:#}"
        );
    }

    #[test]
    fn no_error_text_and_no_tool_data_reach_the_record() {
        let folder = tempfile::tempdir().unwrap();
        let log = open(&folder, true, "").unwrap();
        let mut report = report();
        report.outcome = Outcome::ScriptError;
        report.console = "MARKER-CONSOLE\n".to_string();
        report.value = Some("\"MARKER-VALUE\"".to_string());
        report.error = Some(ScriptError {
            name: "MARKER-NAME".to_string(),
            message: "MARKER-ERROR".to_string(),
            line: Some(1),
            column: Some(1),
        });
        let line = log.line(1, "return 1;", &report, time());
        assert!(!line.contains("MARKER"), "{line}");
        assert!(line.contains(r#""outcome":"script_error""#), "{line}");
    }

    #[test]
    fn a_tool_name_from_the_script_is_redacted_and_cut() {
        // `tools[x]({})` puts any text in the name of an unknown tool.
        let folder = tempfile::tempdir().unwrap();
        let log = open(&folder, true, "").unwrap();
        let mut report = report();
        report.tool_calls[0].tool = token();
        report.tool_calls[1].tool = "é".repeat(5000);
        let record = parsed(&log, "return 1;", &report);
        assert_eq!(record["tool_calls"][0]["tool"], "[REDACTED:github_token]");
        let cut = record["tool_calls"][1]["tool"].as_str().unwrap();
        assert_eq!(cut, format!("{}…", "é".repeat(128)));
    }

    #[test]
    fn append_writes_one_line_per_record() {
        let folder = tempfile::tempdir().unwrap();
        for run in 1..=2 {
            // Opened again: the second run adds to the file.
            let mut log = open(&folder, true, "").unwrap();
            let line = log.line(run, "return `a\nb`;", &report(), time());
            log.append(&line).unwrap();
        }
        let text = std::fs::read_to_string(folder.path().join("runs.jsonl")).unwrap();
        assert!(text.ends_with('\n'));
        let runs: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap()["run"].clone())
            .collect();
        assert_eq!(runs, ["r-000001", "r-000002"]);
    }
}
