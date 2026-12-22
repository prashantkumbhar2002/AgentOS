//! The proxy logic, as a state machine with no I/O.
//!
//! [`Core::handle`] takes one [`Event`] and returns the [`Action`]s to perform.
//! It never reads, writes, or sleeps. The `runtime` module does that.
//! This split keeps every rule testable with plain function calls.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::audit::{AuditRecord, Outcome};
use crate::config::Config;
use crate::message::{INVALID_REQUEST, Id, Kind, Message, SERVER_EXITED, rpc_error_reply};

/// Something that happened outside the core.
#[derive(Debug)]
pub enum Event {
    /// One line from the client.
    FromClient(String),
    /// The client closed its side.
    ClientClosed,
    /// One line from the server.
    FromServer(String),
    /// The server closed its stdout, which means it exited.
    ServerClosed,
    /// The timer for one attempt of a call ran out.
    Timeout { call: u64, attempt: u32 },
    /// The wait before the next attempt of a call is over.
    RetryDue { call: u64 },
    /// The gateway received SIGINT or SIGTERM.
    Shutdown,
}

/// Something the core wants done.
#[derive(Debug, PartialEq)]
pub enum Action {
    ToClient(String),
    ToServer(String),
    Audit(AuditRecord),
    /// A line for stderr.
    Warn(String),
    /// Send `Event::Timeout` with these values after the delay.
    StartTimer {
        call: u64,
        attempt: u32,
        after: Duration,
    },
    /// Send `Event::RetryDue` for this call after the delay.
    StartRetry {
        call: u64,
        after: Duration,
    },
}

/// A `tools/call` that the server has not answered yet.
struct Call {
    /// The id the client used. The reply to the client must carry it.
    client_id: Id,
    tool: String,
    arguments: Value,
    started: Instant,
}

pub struct Core {
    log_arguments: bool,
    /// The number the next tracked call gets. Starts at 1.
    next_call: u64,
    calls: HashMap<u64, Call>,
    /// Finds a call by the id its request carried to the server.
    call_by_server_id: HashMap<Id, u64>,
    /// Ids of the other client requests that wait for a response.
    pending: HashSet<Id>,
}

impl Core {
    pub fn new(config: &Config) -> anyhow::Result<Core> {
        Ok(Core {
            log_arguments: config.audit.log_arguments,
            next_call: 1,
            calls: HashMap::new(),
            call_by_server_id: HashMap::new(),
            pending: HashSet::new(),
        })
    }

    /// Applies one event. `now` is passed in so tests control the clock.
    pub fn handle(&mut self, event: Event, now: Instant) -> Vec<Action> {
        match event {
            Event::FromClient(line) => self.on_client_message(Message::parse(line), now),
            Event::FromServer(line) => self.on_server_message(Message::parse(line), now),
            Event::ServerClosed => self.server_closed(now),
            Event::ClientClosed
            | Event::Shutdown
            | Event::Timeout { .. }
            | Event::RetryDue { .. } => Vec::new(),
        }
    }

    fn on_client_message(&mut self, message: Message, now: Instant) -> Vec<Action> {
        match &message.kind {
            Kind::Batch => {
                // Looking inside a batch would mean splitting it and joining the
                // replies. Forwarding it unread would let it skip policy.
                let reply = rpc_error_reply(
                    None,
                    INVALID_REQUEST,
                    "batch requests are not supported by mcp-gateway",
                );
                vec![Action::ToClient(reply)]
            }
            Kind::Request { id, method } => {
                let id = id.clone();
                match message.tool_call() {
                    Some((tool, arguments)) if method == "tools/call" => {
                        self.start_call(id, tool, arguments, message.raw, now)
                    }
                    _ => {
                        self.pending.insert(id);
                        vec![Action::ToServer(message.raw)]
                    }
                }
            }
            _ if message.value.get("method").and_then(Value::as_str) == Some("tools/call") => {
                self.drop_call_without_id(&message)
            }
            _ => vec![Action::ToServer(message.raw)],
        }
    }

    fn start_call(
        &mut self,
        client_id: Id,
        tool: String,
        arguments: Value,
        raw: String,
        now: Instant,
    ) -> Vec<Action> {
        let number = self.next_call;
        self.next_call += 1;
        self.call_by_server_id.insert(client_id.clone(), number);
        self.calls.insert(
            number,
            Call {
                client_id,
                tool,
                arguments,
                started: now,
            },
        );
        vec![Action::ToServer(raw)]
    }

    /// A `tools/call` with no usable id cannot be answered, so it cannot be
    /// checked and reported like other calls. The gateway refuses to forward it.
    fn drop_call_without_id(&self, message: &Message) -> Vec<Action> {
        let (tool, arguments) = message.tool_call().unwrap_or_default();
        let record = AuditRecord {
            tool,
            arguments: self.loggable(arguments),
            outcome: Outcome::DroppedNoId,
            duration_ms: 0,
            attempts: 0,
            detail: None,
        };
        let warning = "dropped a tools/call message that has no usable id".to_string();
        vec![Action::Audit(record), Action::Warn(warning)]
    }

    fn on_server_message(&mut self, message: Message, now: Instant) -> Vec<Action> {
        let Kind::Response { id } = &message.kind else {
            return vec![Action::ToClient(message.raw)];
        };
        let Some(number) = self.call_by_server_id.remove(id) else {
            self.pending.remove(id);
            return vec![Action::ToClient(message.raw)];
        };
        let call = self
            .calls
            .remove(&number)
            .expect("every indexed call is stored");
        let (outcome, detail) = outcome_of(&message.value);
        let record = self.record(&call, outcome, 1, detail, now);
        vec![Action::ToClient(message.raw), Action::Audit(record)]
    }

    /// The server is gone. Every request that still waits gets an error,
    /// so the client does not wait forever.
    fn server_closed(&mut self, now: Instant) -> Vec<Action> {
        let exited = |id: &Id| {
            Action::ToClient(rpc_error_reply(
                Some(id),
                SERVER_EXITED,
                "MCP server exited before it answered",
            ))
        };
        let mut actions: Vec<Action> = self.pending.drain().map(|id| exited(&id)).collect();
        self.call_by_server_id.clear();
        let calls: Vec<Call> = self.calls.drain().map(|(_, call)| call).collect();
        for call in calls {
            actions.push(exited(&call.client_id));
            actions.push(Action::Audit(self.record(
                &call,
                Outcome::ChildExited,
                1,
                None,
                now,
            )));
        }
        actions
    }

    fn record(
        &self,
        call: &Call,
        outcome: Outcome,
        attempts: u32,
        detail: Option<String>,
        now: Instant,
    ) -> AuditRecord {
        AuditRecord {
            tool: call.tool.clone(),
            arguments: self.loggable(call.arguments.clone()),
            outcome,
            duration_ms: now.duration_since(call.started).as_millis() as u64,
            attempts,
            detail,
        }
    }

    /// The arguments as they may appear in the audit log.
    fn loggable(&self, arguments: Value) -> Option<Value> {
        self.log_arguments.then_some(arguments)
    }
}

/// Reads the outcome of a call from the server's response.
fn outcome_of(response: &Value) -> (Outcome, Option<String>) {
    if let Some(error) = response.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string);
        return (Outcome::RpcError, message);
    }
    if response["result"]["isError"] == true {
        return (Outcome::ToolError, None);
    }
    (Outcome::Ok, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn core() -> Core {
        core_with("")
    }

    fn core_with(config_toml: &str) -> Core {
        Core::new(&Config::from_toml(config_toml).unwrap()).unwrap()
    }

    fn call_line(id: i64, tool: &str, arguments: Value) -> String {
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments}})
        .to_string()
    }

    fn text_result_line(id: i64, text: &str) -> String {
        json!({"jsonrpc": "2.0", "id": id, "result": {"content": [{"type": "text", "text": text}]}})
            .to_string()
    }

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    /// Parses the payload of the `ToClient` actions, in order.
    fn to_client_json(actions: &[Action]) -> Vec<Value> {
        actions
            .iter()
            .filter_map(|action| match action {
                Action::ToClient(line) => Some(serde_json::from_str(line).unwrap()),
                _ => None,
            })
            .collect()
    }

    fn audits(actions: &[Action]) -> Vec<&AuditRecord> {
        actions
            .iter()
            .filter_map(|action| match action {
                Action::Audit(record) => Some(record),
                _ => None,
            })
            .collect()
    }

    fn sent_to_server(actions: &[Action]) -> bool {
        actions
            .iter()
            .any(|action| matches!(action, Action::ToServer(_)))
    }

    #[test]
    fn forwards_unknown_request_unchanged() {
        let mut core = core();
        let line = r#"{"jsonrpc":"2.0","id":1,"method":"resources/list"}"#.to_string();
        let actions = core.handle(Event::FromClient(line.clone()), Instant::now());
        assert_eq!(actions, [Action::ToServer(line)]);
    }

    #[test]
    fn forwards_notifications_unchanged() {
        let mut core = core();
        let from_client = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_string();
        let from_server =
            r#"{"jsonrpc":"2.0","method":"notifications/progress","params":{}}"#.to_string();
        let now = Instant::now();
        assert_eq!(
            core.handle(Event::FromClient(from_client.clone()), now),
            [Action::ToServer(from_client)]
        );
        assert_eq!(
            core.handle(Event::FromServer(from_server.clone()), now),
            [Action::ToClient(from_server)]
        );
    }

    #[test]
    fn forwards_server_request_and_client_response_unchanged() {
        let mut core = core();
        let request =
            r#"{"jsonrpc":"2.0","id":"s1","method":"sampling/createMessage","params":{}}"#
                .to_string();
        let response = r#"{"jsonrpc":"2.0","id":"s1","result":{}}"#.to_string();
        let now = Instant::now();
        assert_eq!(
            core.handle(Event::FromServer(request.clone()), now),
            [Action::ToClient(request)]
        );
        assert_eq!(
            core.handle(Event::FromClient(response.clone()), now),
            [Action::ToServer(response)]
        );
    }

    #[test]
    fn audits_successful_tool_call() {
        let mut core = core();
        let t0 = Instant::now();
        let request = call_line(7, "echo", json!({"text": "hi"}));
        let response = text_result_line(7, "hi");

        assert_eq!(
            core.handle(Event::FromClient(request.clone()), t0),
            [Action::ToServer(request)]
        );
        assert_eq!(
            core.handle(Event::FromServer(response.clone()), t0 + ms(40)),
            [
                Action::ToClient(response),
                Action::Audit(AuditRecord {
                    tool: "echo".into(),
                    arguments: Some(json!({"text": "hi"})),
                    outcome: Outcome::Ok,
                    duration_ms: 40,
                    attempts: 1,
                    detail: None,
                }),
            ]
        );
    }

    #[test]
    fn audits_rpc_error_with_message() {
        let mut core = core();
        let t0 = Instant::now();
        core.handle(Event::FromClient(call_line(1, "fail", json!({}))), t0);
        let response =
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"boom"}}"#.to_string();
        let actions = core.handle(Event::FromServer(response.clone()), t0);
        assert_eq!(actions[0], Action::ToClient(response));
        let records = audits(&actions);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].outcome, Outcome::RpcError);
        assert_eq!(records[0].detail.as_deref(), Some("boom"));
    }

    #[test]
    fn audits_tool_error() {
        let mut core = core();
        let t0 = Instant::now();
        core.handle(Event::FromClient(call_line(1, "tool_error", json!({}))), t0);
        let response = r#"{"jsonrpc":"2.0","id":1,"result":{"content":[],"isError":true}}"#;
        let actions = core.handle(Event::FromServer(response.to_string()), t0);
        assert_eq!(audits(&actions)[0].outcome, Outcome::ToolError);
    }

    #[test]
    fn audits_each_call_once() {
        let mut core = core();
        let t0 = Instant::now();
        core.handle(Event::FromClient(call_line(1, "echo", json!({}))), t0);
        core.handle(Event::FromServer(text_result_line(1, "a")), t0);
        // A second response with the same id belongs to no call.
        let again = text_result_line(1, "a");
        assert_eq!(
            core.handle(Event::FromServer(again.clone()), t0),
            [Action::ToClient(again)]
        );
    }

    #[test]
    fn omits_arguments_when_logging_is_off() {
        let mut core = core_with("[audit]\nlog_arguments = false");
        let t0 = Instant::now();
        core.handle(
            Event::FromClient(call_line(1, "echo", json!({"text": "secret"}))),
            t0,
        );
        let actions = core.handle(Event::FromServer(text_result_line(1, "secret")), t0);
        assert_eq!(audits(&actions)[0].arguments, None);
    }

    #[test]
    fn rejects_client_batch() {
        let mut core = core();
        let batch = r#"[{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"echo"}}]"#;
        let actions = core.handle(Event::FromClient(batch.to_string()), Instant::now());
        assert_eq!(actions.len(), 1);
        assert_eq!(
            to_client_json(&actions),
            [json!({"jsonrpc": "2.0", "id": null, "error": {
                "code": -32600, "message": "batch requests are not supported by mcp-gateway"}})]
        );
    }

    #[test]
    fn forwards_server_batch_unchanged() {
        let mut core = core();
        let batch = r#"[{"jsonrpc":"2.0","method":"notifications/message","params":{}}]"#;
        let actions = core.handle(Event::FromServer(batch.to_string()), Instant::now());
        assert_eq!(actions, [Action::ToClient(batch.to_string())]);
    }

    #[test]
    fn forwards_non_json_lines_unchanged() {
        let mut core = core();
        let now = Instant::now();
        assert_eq!(
            core.handle(Event::FromServer("not json".into()), now),
            [Action::ToClient("not json".into())]
        );
        assert_eq!(
            core.handle(Event::FromClient("not json".into()), now),
            [Action::ToServer("not json".into())]
        );
    }

    #[test]
    fn drops_tool_call_without_id() {
        let mut core = core();
        let line = r#"{"jsonrpc":"2.0","method":"tools/call","params":{"name":"echo","arguments":{"text":"x"}}}"#;
        let actions = core.handle(Event::FromClient(line.to_string()), Instant::now());
        assert!(!sent_to_server(&actions));
        assert_eq!(
            audits(&actions),
            [&AuditRecord {
                tool: "echo".into(),
                arguments: Some(json!({"text": "x"})),
                outcome: Outcome::DroppedNoId,
                duration_ms: 0,
                attempts: 0,
                detail: None,
            }]
        );
        assert!(
            actions
                .iter()
                .any(|action| matches!(action, Action::Warn(_)))
        );
    }

    #[test]
    fn drops_tool_call_with_unusable_id() {
        let mut core = core();
        let line = r#"{"jsonrpc":"2.0","id":null,"method":"tools/call","params":{"name":"echo"}}"#;
        let actions = core.handle(Event::FromClient(line.to_string()), Instant::now());
        assert!(!sent_to_server(&actions));
        assert_eq!(audits(&actions)[0].outcome, Outcome::DroppedNoId);
    }

    #[test]
    fn forwards_tool_call_without_name_untracked() {
        let mut core = core();
        let now = Instant::now();
        let request = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{}}"#.to_string();
        assert_eq!(
            core.handle(Event::FromClient(request.clone()), now),
            [Action::ToServer(request)]
        );
        let response =
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"no name"}}"#.to_string();
        assert_eq!(
            core.handle(Event::FromServer(response.clone()), now),
            [Action::ToClient(response)]
        );
    }

    #[test]
    fn answers_pending_requests_when_server_closes() {
        let mut core = core();
        let t0 = Instant::now();
        let list = r#"{"jsonrpc":"2.0","id":1,"method":"resources/list"}"#;
        core.handle(Event::FromClient(list.to_string()), t0);
        core.handle(Event::FromClient(call_line(2, "echo", json!({}))), t0);

        let actions = core.handle(Event::ServerClosed, t0 + ms(5));

        let mut replies = to_client_json(&actions);
        replies.sort_by_key(|reply| reply["id"].as_i64());
        let expected = |id: i64| {
            json!({"jsonrpc": "2.0", "id": id, "error": {
                "code": -32000, "message": "MCP server exited before it answered"}})
        };
        assert_eq!(replies, [expected(1), expected(2)]);

        let records = audits(&actions);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].tool, "echo");
        assert_eq!(records[0].outcome, Outcome::ChildExited);
        assert_eq!(records[0].duration_ms, 5);
        assert_eq!(records[0].attempts, 1);
    }

    #[test]
    fn answered_requests_are_not_pending_when_server_closes() {
        let mut core = core();
        let t0 = Instant::now();
        core.handle(
            Event::FromClient(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#.into()),
            t0,
        );
        core.handle(
            Event::FromServer(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#.into()),
            t0,
        );
        assert_eq!(core.handle(Event::ServerClosed, t0), []);
    }

    #[test]
    fn client_close_and_shutdown_need_no_actions() {
        let mut core = core();
        let now = Instant::now();
        assert_eq!(core.handle(Event::ClientClosed, now), []);
        assert_eq!(core.handle(Event::Shutdown, now), []);
    }
}
