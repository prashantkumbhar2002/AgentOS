//! A small blocking MCP client, for `mcp-sandbox run` and `mcp-sandbox api`.
//!
//! It talks to one server and has one request in flight at a time.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use mcp_gateway::message::{Id, Kind, cancelled_notification, result_reply};
use serde_json::{Value, json};

use crate::engine::{FailureKind, Interrupted, ToolAnswer, ToolFailure, ToolHost};
use crate::server::list_request;
use crate::tools::{OWN_IDS, Pages, Step, ToolList, answer_value, server_message, unknown_tool};
use crate::watch::RunClock;

/// How long the server gets to answer each request of the start.
const START_LIMIT: Duration = Duration::from_secs(60);

/// How long the server gets to exit after its stdin closes.
const GRACE: Duration = Duration::from_secs(5);

/// How often a wait looks at the cancel flag of the run.
const POLL: Duration = Duration::from_millis(50);

/// A server process with an open MCP session.
pub struct ChildSession {
    child: Child,
    /// `None` once the session is closed.
    stdin: Option<ChildStdin>,
    /// Lines from the server. The channel closes when the server closes its stdout.
    lines: Receiver<String>,
    next_id: u64,
    tools: ToolList,
}

/// Why a request got no answer.
enum NoAnswer {
    TimedOut,
    Cancelled,
    /// The server process is gone.
    Ended,
}

impl ChildSession {
    /// Starts the command, does the handshake, and lists all tools.
    ///
    /// A tool with the sandbox's own `tool_name` is left out, as in serve mode.
    pub fn start(command: &[String], tool_name: &str) -> anyhow::Result<ChildSession> {
        let (program, arguments) = command.split_first().context("no server command given")?;
        let mut child = Command::new(program)
            .args(arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| format!("cannot start server command {program}"))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("child stdout is piped");

        // A thread reads the lines, so that a wait can have a time limit.
        let (sender, lines) = channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut buffer = Vec::new();
            while let Ok(1..) = reader.read_until(b'\n', &mut buffer) {
                let line = String::from_utf8_lossy(&buffer).trim_end().to_string();
                buffer.clear();
                if sender.send(line).is_err() {
                    break;
                }
            }
        });

        let mut session = ChildSession {
            child,
            stdin,
            lines,
            next_id: 0,
            tools: ToolList::default(),
        };
        // An error from here on drops the session, which stops the process.
        session.handshake(tool_name)?;
        Ok(session)
    }

    pub fn tools(&self) -> &ToolList {
        &self.tools
    }

    /// Closes the server's stdin and waits for the process to exit.
    pub fn close(mut self) -> anyhow::Result<()> {
        self.stdin = None;
        let deadline = Instant::now() + GRACE;
        while Instant::now() < deadline {
            if self.child.try_wait()?.is_some() {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(10));
        }
        bail!("the server did not exit after its stdin closed, so it was stopped");
    }

    fn handshake(&mut self, tool_name: &str) -> anyhow::Result<()> {
        let id = self.own_id();
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "mcp-sandbox", "version": env!("CARGO_PKG_VERSION")},
            },
        });
        let answer = self.start_request(&id, &request.to_string(), "initialize")?;
        if let Some(error) = answer.get("error") {
            bail!("the server refused initialize: {error}");
        }
        self.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string());

        let capability = answer.pointer("/result/capabilities/tools");
        if capability.is_none_or(Value::is_null) {
            return Ok(());
        }
        let mut pages = Pages::default();
        let mut cursor = None;
        loop {
            let id = self.own_id();
            let request = list_request(&id, cursor.as_deref());
            let answer = self.start_request(&id, &request, "tools/list")?;
            match pages.add(&answer) {
                Step::Next(next) => cursor = Some(next),
                Step::Done => break,
                Step::Endless => bail!("the server's tool list does not end"),
                Step::Unusable => bail!("the server gave no usable tool list"),
            }
        }
        pages.tools.retain(|tool| tool.name != tool_name);
        self.tools = ToolList::new(pages.tools);
        Ok(())
    }

    fn own_id(&mut self) -> Id {
        self.next_id += 1;
        Id::Str(format!("{OWN_IDS}{}", self.next_id))
    }

    /// A write to a server that is gone fails. The closed stdout reports that.
    fn send(&mut self, line: &str) {
        if let Some(stdin) = &mut self.stdin {
            let _ = stdin
                .write_all(format!("{line}\n").as_bytes())
                .and_then(|()| stdin.flush());
        }
    }

    fn start_request(&mut self, id: &Id, line: &str, method: &str) -> anyhow::Result<Value> {
        self.send(line);
        let deadline = Instant::now() + START_LIMIT;
        let left = || deadline.saturating_duration_since(Instant::now());
        match self.wait_for(id, left, || false) {
            Ok(answer) => Ok(answer),
            Err(NoAnswer::Ended) => bail!("the server ended before it answered {method}"),
            Err(_) => bail!("the server did not answer {method} in time"),
        }
    }

    /// Reads until the answer to `id` arrives. Everything else is skipped,
    /// except a `ping`, which gets its answer.
    fn wait_for(
        &mut self,
        id: &Id,
        left: impl Fn() -> Duration,
        cancelled: impl Fn() -> bool,
    ) -> Result<Value, NoAnswer> {
        loop {
            if cancelled() {
                return Err(NoAnswer::Cancelled);
            }
            let left = left();
            if left.is_zero() {
                return Err(NoAnswer::TimedOut);
            }
            let line = match self.lines.recv_timeout(left.min(POLL)) {
                Ok(line) => line,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Err(NoAnswer::Ended),
            };
            let message = server_message(line);
            match &message.kind {
                Kind::Response { id: answered } if answered == id => return Ok(message.value),
                Kind::Request { id, method } if method == "ping" => {
                    let pong = result_reply(id, &json!({}));
                    self.send(&pong);
                }
                _ => {}
            }
        }
    }
}

impl ToolHost for ChildSession {
    fn call_tool(&mut self, name: &str, args: &Value, until: &RunClock) -> ToolAnswer {
        if !self.tools.contains(name) {
            return Ok(Err(unknown_tool(name)));
        }
        let id = self.own_id();
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {"name": name, "arguments": args},
        });
        self.send(&request.to_string());
        let answer = self.wait_for(&id, || until.remaining(), || until.cancel().is_cancelled());
        let interrupted = match answer {
            Ok(answer) => return Ok(answer_value(&answer)),
            Err(NoAnswer::Ended) => {
                return Ok(Err(ToolFailure {
                    kind: FailureKind::RpcError,
                    message: "the server process ended".to_string(),
                }));
            }
            Err(NoAnswer::TimedOut) => Interrupted::TimedOut,
            Err(NoAnswer::Cancelled) => Interrupted::Cancelled,
        };
        self.send(&cancelled_notification(&id, "the run ended"));
        Err(interrupted)
    }
}

/// Stops a process that is still there: after an error, or one that ignored its closed stdin.
impl Drop for ChildSession {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}
