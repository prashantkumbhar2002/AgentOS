//! The audit log: one JSON line per tool call.
//!
//! The proxy hands records to a channel and moves on. A separate task writes
//! the file. A slow disk must never slow down a tool call.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Context;
use chrono::{SecondsFormat, Utc};
use serde::Serialize;
use serde_json::Value;
use tokio::fs::{File, OpenOptions};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// How many records may wait for the writer before new ones are dropped.
pub const CHANNEL_CAPACITY: usize = 1024;

/// What happened to one tool call.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AuditRecord {
    pub tool: String,
    /// `None` when the config turns argument logging off.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Value>,
    pub outcome: Outcome,
    /// From the first attempt to the final answer.
    pub duration_ms: u64,
    /// How many times the call went to the server.
    pub attempts: u32,
    /// The denial reason or the error message, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// What the scanner found in the call. Present also when the arguments are not logged.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<FindingSummary>,
}

/// How often one scan rule matched in one part of a call. It never holds a matched value.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FindingSummary {
    #[serde(rename = "where")]
    pub place: Place,
    pub rule: String,
    pub count: u32,
}

/// The part of a call that a finding was in.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Place {
    Arguments,
    Result,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Ok,
    /// The tool answered with `isError: true`.
    ToolError,
    /// The server answered with a JSON-RPC error.
    RpcError,
    /// Policy blocked the call.
    Denied,
    Timeout,
    /// The gateway answered from its cache.
    CacheHit,
    /// The client cancelled the call.
    Cancelled,
    /// The server process exited before it answered.
    ChildExited,
    /// A `tools/call` without a usable id. The gateway did not forward it.
    DroppedNoId,
    /// The server answered after the gateway had given up on the call.
    LateResponse,
    /// The scan found sensitive data in the tool result, and the config says to block it.
    ResultBlocked,
}

/// The sending side of the audit log. Cheap to clone.
#[derive(Clone)]
pub struct AuditHandle {
    sender: mpsc::Sender<AuditRecord>,
    dropped: Arc<AtomicU64>,
}

impl AuditHandle {
    /// Queues a record. Never waits: when the queue is full the record is dropped and counted.
    pub fn record(&self, record: AuditRecord) {
        if self.sender.try_send(record).is_err() {
            count_drop(&self.dropped, "the audit queue is full");
        }
    }

    /// How many records were lost, to a full queue or a failed write.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// Opens the audit file for appending and starts the writer task.
///
/// Fails when the file cannot open, so the gateway can refuse to run without an audit log.
/// The task ends when every [`AuditHandle`] is dropped.
pub async fn start(path: &Path, capacity: usize) -> anyhow::Result<(AuditHandle, JoinHandle<()>)> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await
        .with_context(|| format!("cannot open audit file {}", path.display()))?;
    let (sender, mut records) = mpsc::channel::<AuditRecord>(capacity);
    let dropped = Arc::new(AtomicU64::new(0));
    let handle = AuditHandle {
        sender,
        dropped: dropped.clone(),
    };

    let writer = tokio::spawn(async move {
        while let Some(record) = records.recv().await {
            if let Err(error) = write_record(&mut file, &record).await {
                count_drop(&dropped, &format!("audit write failed: {error}"));
            }
        }
    });
    Ok((handle, writer))
}

/// A record plus the time it was written.
#[derive(Serialize)]
struct Stamped<'a> {
    ts: String,
    #[serde(flatten)]
    record: &'a AuditRecord,
}

async fn write_record(file: &mut File, record: &AuditRecord) -> std::io::Result<()> {
    let ts = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let mut line = serde_json::to_string(&Stamped { ts, record })?;
    line.push('\n');
    file.write_all(line.as_bytes()).await?;
    // Flush per record, so a reader that tails the file sees each call at once.
    file.flush().await
}

/// Counts a lost record. Warns on the first loss and then on every hundredth.
fn count_drop(dropped: &AtomicU64, reason: &str) {
    let total = dropped.fetch_add(1, Ordering::Relaxed) + 1;
    if total == 1 || total.is_multiple_of(100) {
        eprintln!("mcp-gateway: audit record dropped ({reason}); {total} dropped so far");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn record(tool: &str) -> AuditRecord {
        AuditRecord {
            tool: tool.to_string(),
            arguments: Some(json!({"text": "hi"})),
            outcome: Outcome::Ok,
            duration_ms: 12,
            attempts: 1,
            detail: None,
            findings: Vec::new(),
        }
    }

    #[tokio::test]
    async fn writes_one_json_line_per_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let (handle, writer) = start(&path, CHANNEL_CAPACITY).await.unwrap();

        handle.record(record("echo"));
        handle.record(AuditRecord {
            arguments: None,
            outcome: Outcome::RpcError,
            detail: Some("boom".into()),
            ..record("fail")
        });
        drop(handle);
        writer.await.unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);

        let first = lines[0].as_object().unwrap();
        assert_eq!(first["tool"], "echo");
        assert_eq!(first["arguments"], json!({"text": "hi"}));
        assert_eq!(first["outcome"], "ok");
        assert_eq!(first["duration_ms"], 12);
        assert_eq!(first["attempts"], 1);
        assert!(!first.contains_key("detail"));
        let ts = first["ts"].as_str().unwrap();
        assert_eq!(ts.len(), "2026-12-23T10:15:30.123Z".len(), "ts: {ts}");
        assert!(ts.ends_with('Z'), "ts: {ts}");

        let second = lines[1].as_object().unwrap();
        assert_eq!(second["outcome"], "rpc_error");
        assert_eq!(second["detail"], "boom");
        assert!(!second.contains_key("arguments"));
    }

    #[tokio::test]
    async fn keeps_argument_numbers_digit_for_digit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let (handle, writer) = start(&path, CHANNEL_CAPACITY).await.unwrap();
        let arguments: Value =
            serde_json::from_str(r#"{"big":12345678901234567890123456789,"price":1.10}"#).unwrap();
        handle.record(AuditRecord {
            arguments: Some(arguments),
            ..record("echo")
        });
        drop(handle);
        writer.await.unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("12345678901234567890123456789"),
            "line: {text}"
        );
        assert!(text.contains("1.10"), "line: {text}");
    }

    #[tokio::test]
    async fn appends_to_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        std::fs::write(&path, "{\"old\":true}\n").unwrap();
        let (handle, writer) = start(&path, CHANNEL_CAPACITY).await.unwrap();
        handle.record(record("echo"));
        drop(handle);
        writer.await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 2);
    }

    #[tokio::test]
    async fn start_fails_when_directory_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing/audit.jsonl");
        let error = start(&path, CHANNEL_CAPACITY)
            .await
            .err()
            .expect("start must fail");
        assert!(format!("{error:#}").contains("audit"), "error: {error:#}");
    }

    #[tokio::test]
    async fn counts_drops_when_channel_is_full() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let (handle, _writer) = start(&path, 1).await.unwrap();
        // No await between these calls, so the writer task cannot empty the channel.
        handle.record(record("a"));
        handle.record(record("b"));
        handle.record(record("c"));
        assert_eq!(handle.dropped(), 2);
    }

    #[test]
    fn record_without_findings_has_no_findings_key() {
        let value = serde_json::to_value(record("echo")).unwrap();
        assert!(!value.as_object().unwrap().contains_key("findings"));
    }

    #[test]
    fn findings_serialize_with_where() {
        let record = AuditRecord {
            findings: vec![
                FindingSummary {
                    place: Place::Arguments,
                    rule: "email".into(),
                    count: 2,
                },
                FindingSummary {
                    place: Place::Result,
                    rule: "jwt".into(),
                    count: 1,
                },
            ],
            ..record("echo")
        };
        assert_eq!(
            serde_json::to_value(record).unwrap()["findings"],
            json!([{"where": "arguments", "rule": "email", "count": 2},
                {"where": "result", "rule": "jwt", "count": 1}])
        );
    }

    #[test]
    fn outcomes_serialize_in_snake_case() {
        let names: Vec<String> = [
            Outcome::Ok,
            Outcome::ToolError,
            Outcome::RpcError,
            Outcome::Denied,
            Outcome::Timeout,
            Outcome::CacheHit,
            Outcome::Cancelled,
            Outcome::ChildExited,
            Outcome::DroppedNoId,
            Outcome::LateResponse,
            Outcome::ResultBlocked,
        ]
        .iter()
        .map(|outcome| {
            serde_json::to_value(outcome)
                .unwrap()
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
        assert_eq!(
            names,
            [
                "ok",
                "tool_error",
                "rpc_error",
                "denied",
                "timeout",
                "cache_hit",
                "cancelled",
                "child_exited",
                "dropped_no_id",
                "late_response",
                "result_blocked"
            ]
        );
    }
}
