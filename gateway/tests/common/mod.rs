//! Test harness: runs the fake MCP server, alone or behind the gateway,
//! and talks to it over stdio the way an MCP client does.

// Each test file compiles its own copy of this module and uses only part of it.
#![allow(dead_code)]

use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;
use tokio::time::timeout;

pub const FAKE_SERVER: &str = env!("CARGO_BIN_EXE_fake-mcp-server");
pub const GATEWAY: &str = env!("CARGO_BIN_EXE_mcp-gateway");

const RECV_LIMIT: Duration = Duration::from_secs(5);
const EXIT_LIMIT: Duration = Duration::from_secs(10);
const AUDIT_FILE: &str = "mcp-gateway-audit.jsonl";

/// One running process under test, with its stdio.
pub struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    /// Collects stderr in the background so the child never blocks on a full pipe.
    stderr: JoinHandle<String>,
    dir: TempDir,
}

/// What a process left behind after it exited.
pub struct Finished {
    pub code: Option<i32>,
    pub stdout_rest: String,
    pub stderr: String,
    /// The audit records, one JSON object per line of the audit file.
    pub audit: Vec<Value>,
    /// The audit file as written. Empty when there is no file.
    pub audit_text: String,
}

impl Session {
    /// Runs the fake server alone.
    pub async fn fake_server() -> Session {
        let dir = tempfile::tempdir().unwrap();
        Session::spawn(Command::new(FAKE_SERVER), dir)
    }

    /// Runs the gateway in front of the fake server, with the given `gateway.toml` text.
    pub async fn gateway(config_toml: &str) -> Session {
        Session::gateway_with_command(config_toml, &[FAKE_SERVER]).await
    }

    /// Runs the gateway in front of any command.
    pub async fn gateway_with_command(config_toml: &str, command: &[&str]) -> Session {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("gateway.toml");
        std::fs::write(&config_path, config_toml).unwrap();
        let mut gateway = Command::new(GATEWAY);
        gateway
            .arg("--config")
            .arg(&config_path)
            .arg("--")
            .args(command);
        Session::spawn(gateway, dir)
    }

    fn spawn(mut command: Command, dir: TempDir) -> Session {
        let mut child = command
            .current_dir(dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut stderr_pipe = child.stderr.take().unwrap();
        let stderr = tokio::spawn(async move {
            let mut text = String::new();
            let _ = stderr_pipe.read_to_string(&mut text).await;
            text
        });
        Session {
            child,
            stdin,
            stdout,
            stderr,
            dir,
        }
    }

    pub fn pid(&self) -> u32 {
        self.child.id().unwrap()
    }

    pub async fn send(&mut self, message: Value) {
        self.send_raw(&message.to_string()).await;
    }

    pub async fn send_raw(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(line.as_bytes()).await.unwrap();
        stdin.write_all(b"\n").await.unwrap();
        stdin.flush().await.unwrap();
    }

    /// The next stdout line. Panics when none arrives in time.
    pub async fn recv_raw(&mut self) -> String {
        let mut line = String::new();
        let read = timeout(RECV_LIMIT, self.stdout.read_line(&mut line))
            .await
            .expect("no line on stdout within 5 s")
            .unwrap();
        assert!(read > 0, "stdout closed while a line was expected");
        line.trim_end().to_string()
    }

    /// The next stdout line as JSON.
    pub async fn recv(&mut self) -> Value {
        let line = self.recv_raw().await;
        serde_json::from_str(&line).unwrap_or_else(|_| panic!("stdout line is not JSON: {line}"))
    }

    /// Sends a request and returns the response with the same id.
    /// Other messages that arrive first are skipped.
    pub async fn request(&mut self, id: i64, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        loop {
            let message = self.recv().await;
            if message.get("method").is_none() && message["id"] == id {
                return message;
            }
        }
    }

    /// Sends a `tools/call` and returns its response.
    pub async fn call(&mut self, id: i64, tool: &str, arguments: Value) -> Value {
        self.request(
            id,
            "tools/call",
            json!({"name": tool, "arguments": arguments}),
        )
        .await
    }

    /// The audit records written so far, once there are at least `count` of them.
    /// Panics when they do not appear in time.
    ///
    /// Tests use this instead of a fixed sleep to wait for something the
    /// gateway does without telling the client, like dropping a late answer.
    pub async fn audit_records(&self, count: usize) -> Vec<Value> {
        let path = self.dir.path().join(AUDIT_FILE);
        let deadline = tokio::time::Instant::now() + RECV_LIMIT;
        loop {
            let records = read_audit(&path);
            if records.len() >= count {
                return records;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "expected {count} audit records within 5 s, found {records:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Closes stdin, then waits for the process to exit.
    pub async fn finish(mut self) -> Finished {
        self.stdin = None;
        self.wait().await
    }

    /// Waits for the process to exit by itself. Stdin stays open until it does.
    pub async fn wait(mut self) -> Finished {
        let status = timeout(EXIT_LIMIT, self.child.wait())
            .await
            .expect("process did not exit within 10 s")
            .unwrap();
        let mut stdout_rest = String::new();
        let _ = self.stdout.read_to_string(&mut stdout_rest).await;
        // Stderr closes when the last process that holds it is gone. If it
        // stays open, something the process started is still running.
        let stderr = timeout(EXIT_LIMIT, self.stderr)
            .await
            .expect("stderr stayed open for 10 s after exit: a descendant process still runs")
            .unwrap();
        let audit_path = self.dir.path().join(AUDIT_FILE);
        Finished {
            code: status.code(),
            stdout_rest,
            stderr,
            audit: read_audit(&audit_path),
            audit_text: std::fs::read_to_string(&audit_path).unwrap_or_default(),
        }
    }
}

/// The records in an audit file. A missing file has none.
fn read_audit(path: &std::path::Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).expect("audit line is JSON"))
        .collect()
}

/// The text of the first content block of a tool result.
pub fn text_of(response: &Value) -> &str {
    response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no text in {response}"))
}
