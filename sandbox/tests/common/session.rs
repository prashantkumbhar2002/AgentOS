//! A running `mcp-sandbox` in front of a server, with a small MCP client.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;
use tokio::time::timeout;

const SANDBOX: &str = env!("CARGO_BIN_EXE_mcp-sandbox");
const RECV_LIMIT: Duration = Duration::from_secs(20);
const EXIT_LIMIT: Duration = Duration::from_secs(20);

/// The gateway's test server.
pub fn fake_server() -> PathBuf {
    gateway_binary("fake-mcp-server")
}

pub fn gateway() -> PathBuf {
    gateway_binary("mcp-gateway")
}

/// Builds the gateway package's binaries once and asks cargo where they are.
fn gateway_binary(name: &str) -> PathBuf {
    static BINARIES: OnceLock<Vec<PathBuf>> = OnceLock::new();
    let binaries = BINARIES.get_or_init(|| {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("../Cargo.toml");
        let output = std::process::Command::new(cargo)
            .args(["build", "-p", "mcp-gateway", "--bins"])
            .arg("--message-format=json")
            .arg("--manifest-path")
            .arg(manifest)
            .output()
            .expect("cargo runs");
        assert!(
            output.status.success(),
            "the gateway does not build: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter_map(|message| message["executable"].as_str().map(PathBuf::from))
            .collect()
    });
    binaries
        .iter()
        .find(|path| path.file_stem().is_some_and(|stem| stem == name))
        .unwrap_or_else(|| panic!("no binary {name} in {binaries:?}"))
        .clone()
}

pub struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    /// Collects stderr in the background, so the process never waits on a full pipe.
    stderr: JoinHandle<String>,
    folder: TempDir,
    next_id: u64,
}

/// What a session left behind.
pub struct Finished {
    pub code: Option<i32>,
    pub stderr: String,
    /// The records of the run log.
    pub log: Vec<Value>,
}

impl Session {
    /// The sandbox in front of the fake server, with this `sandbox.toml` text.
    pub fn start(config: &str) -> Session {
        let server = fake_server();
        Session::start_with(config, &[server.to_str().unwrap()])
    }

    /// The sandbox in front of any command. Its folder is the working directory.
    pub fn start_with(config: &str, command: &[&str]) -> Session {
        let folder = tempfile::tempdir().unwrap();
        Session::start_in(folder, config, command)
    }

    pub fn start_in(folder: TempDir, config: &str, command: &[&str]) -> Session {
        let config_path = folder.path().join("sandbox.toml");
        std::fs::write(&config_path, config).unwrap();
        let mut child = Command::new(SANDBOX)
            .arg("--config")
            .arg(&config_path)
            .arg("--")
            .args(command)
            .current_dir(folder.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut pipe = child.stderr.take().unwrap();
        let stderr = tokio::spawn(async move {
            let mut text = String::new();
            let _ = pipe.read_to_string(&mut text).await;
            text
        });
        Session {
            child,
            stdin,
            stdout,
            stderr,
            folder,
            next_id: 0,
        }
    }

    pub fn folder(&self) -> &Path {
        self.folder.path()
    }

    pub fn pid(&self) -> i32 {
        i32::try_from(self.child.id().unwrap()).unwrap()
    }

    pub async fn send(&mut self, message: &Value) {
        let stdin = self.stdin.as_mut().unwrap();
        let line = format!("{message}\n");
        stdin.write_all(line.as_bytes()).await.unwrap();
        stdin.flush().await.unwrap();
    }

    /// The next message. Panics when none arrives in time.
    pub async fn recv(&mut self) -> Value {
        let mut line = String::new();
        let read = timeout(RECV_LIMIT, self.stdout.read_line(&mut line))
            .await
            .expect("no line on stdout in time")
            .unwrap();
        assert!(read > 0, "stdout closed while a line was expected");
        protocol_line(&line)
    }

    /// Sends a request without waiting. Returns its id.
    pub async fn post(&mut self, method: &str, params: Value) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        id
    }

    /// The answer to this request. Other messages that arrive first are skipped.
    pub async fn answer(&mut self, id: u64) -> Value {
        loop {
            let message = self.recv().await;
            if message.get("method").is_none() && message["id"] == id {
                return message;
            }
        }
    }

    pub async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.post(method, params).await;
        self.answer(id).await
    }

    /// The handshake. Returns the answer to `initialize`.
    pub async fn initialize(&mut self) -> Value {
        let params = json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "test", "version": "0"}
        });
        let answer = self.request("initialize", params).await;
        self.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        answer
    }

    pub async fn call(&mut self, tool: &str, arguments: Value) -> Value {
        let params = json!({"name": tool, "arguments": arguments});
        self.request("tools/call", params).await
    }

    pub async fn call_run_code(&mut self, code: &str) -> Value {
        self.call("run_code", json!({"code": code})).await
    }

    /// Runs a script that must succeed. Returns its value.
    pub async fn run_ok(&mut self, code: &str) -> Value {
        let answer = self.call_run_code(code).await;
        assert_ne!(answer["result"]["isError"], true, "{answer}");
        serde_json::from_str(text_of(&answer)).unwrap()
    }

    pub async fn cancel(&mut self, id: u64) {
        self.send(
            &json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": {"requestId": id}}),
        )
        .await;
    }

    /// The run log, once it has at least `count` records.
    pub async fn log_records(&self, count: usize) -> Vec<Value> {
        let deadline = tokio::time::Instant::now() + RECV_LIMIT;
        loop {
            let records = self.read_log();
            if records.len() >= count {
                return records;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "expected {count} records, found {records:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn read_log(&self) -> Vec<Value> {
        std::fs::read_to_string(self.folder().join("sandbox-runs.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).expect("a log line is JSON"))
            .collect()
    }

    /// Closes stdin, then waits for the process to exit.
    pub async fn finish(mut self) -> Finished {
        self.stdin = None;
        self.wait().await
    }

    /// Waits for the process to exit by itself.
    pub async fn wait(mut self) -> Finished {
        let status = timeout(EXIT_LIMIT, self.child.wait())
            .await
            .expect("the process exits in time")
            .unwrap();
        let mut rest = String::new();
        let _ = self.stdout.read_to_string(&mut rest).await;
        // Every line of the session is a protocol message.
        for line in rest.lines() {
            protocol_line(line);
        }
        let log = self.read_log();
        // Stderr closes when the last process that holds it is gone.
        let stderr = timeout(EXIT_LIMIT, self.stderr)
            .await
            .expect("stderr stays open: a process below still runs")
            .unwrap();
        Finished {
            code: status.code(),
            stderr,
            log,
        }
    }
}

/// Parses a stdout line. Panics when it is not a JSON-RPC message.
fn protocol_line(line: &str) -> Value {
    let value: Value =
        serde_json::from_str(line).unwrap_or_else(|_| panic!("a stdout line is not JSON: {line}"));
    assert_eq!(value["jsonrpc"], "2.0", "not a protocol message: {line}");
    value
}

/// The text of the first content item of a tool result.
pub fn text_of(answer: &Value) -> &str {
    answer["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no text in {answer}"))
}
