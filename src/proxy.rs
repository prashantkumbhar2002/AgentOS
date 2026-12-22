//! The proxy logic, as a state machine with no I/O.
//!
//! [`Core::handle`] takes one [`Event`] and returns the [`Action`]s to perform.
//! It never reads, writes, or sleeps. The `runtime` module does that.
//! This split keeps every rule testable with plain function calls.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::audit::{AuditRecord, Outcome};
use crate::config::Config;
use crate::message::{
    INVALID_REQUEST, Id, Kind, Message, SERVER_EXITED, cancelled_notification, rpc_error_reply,
    tool_error_reply,
};
use crate::policy::{Decision, Policy};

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
    /// The id the request carried to the server.
    server_id: Id,
    tool: String,
    arguments: Value,
    started: Instant,
    /// Which attempt is in flight. The first one is 1.
    attempt: u32,
    /// How long each attempt may take. `None` means no limit.
    timeout: Option<Duration>,
}

/// What to do with the response to a client request that is not a tracked call.
enum Pending {
    Forward,
    /// A `tools/list` result. Tools that policy blocks by name are removed from it.
    FilterToolList,
}

pub struct Core {
    config: Config,
    policy: Policy,
    /// The number the next tracked call gets. Starts at 1.
    next_call: u64,
    calls: HashMap<u64, Call>,
    /// Finds a call by the id its request carried to the server.
    call_by_server_id: HashMap<Id, u64>,
    /// The other client requests that wait for a response.
    pending: HashMap<Id, Pending>,
    /// Server-side ids of calls the gateway has given up on, with the tool name.
    /// A response that still arrives for one of them is dropped.
    abandoned: HashMap<Id, String>,
}

impl Core {
    pub fn new(config: &Config) -> anyhow::Result<Core> {
        Ok(Core {
            config: config.clone(),
            policy: Policy::from_config(&config.policy)?,
            next_call: 1,
            calls: HashMap::new(),
            call_by_server_id: HashMap::new(),
            pending: HashMap::new(),
            abandoned: HashMap::new(),
        })
    }

    /// Applies one event. `now` is passed in so tests control the clock.
    pub fn handle(&mut self, event: Event, now: Instant) -> Vec<Action> {
        match event {
            Event::FromClient(line) => self.on_client_message(Message::parse(line), now),
            Event::FromServer(line) => self.on_server_message(Message::parse(line), now),
            Event::ServerClosed => self.server_closed(now),
            Event::Timeout { call, attempt } => self.on_timeout(call, attempt, now),
            Event::ClientClosed | Event::Shutdown | Event::RetryDue { .. } => Vec::new(),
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
                        let pending = if method == "tools/list" {
                            Pending::FilterToolList
                        } else {
                            Pending::Forward
                        };
                        self.pending.insert(id, pending);
                        vec![Action::ToServer(message.raw)]
                    }
                }
            }
            Kind::Notification { method } if method == "notifications/cancelled" => {
                self.on_client_cancel(message, now)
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
        if let Decision::Deny(reason) = self.policy.check_call(&tool, &arguments) {
            // The reply is a tool result, not a protocol error, so the model
            // reads the reason and can choose another way.
            let text = format!("Blocked by gateway policy: {reason}");
            let record = AuditRecord {
                tool,
                arguments: self.loggable(arguments),
                outcome: Outcome::Denied,
                duration_ms: 0,
                attempts: 0,
                detail: Some(reason),
            };
            return vec![
                Action::ToClient(tool_error_reply(&client_id, &text)),
                Action::Audit(record),
            ];
        }

        let number = self.next_call;
        self.next_call += 1;
        let timeout = self.config.timeout_for(&tool);
        // The first attempt goes out as the client wrote it, with the client's id.
        let call = Call {
            server_id: client_id.clone(),
            client_id,
            tool,
            arguments,
            started: now,
            attempt: 1,
            timeout,
        };
        self.call_by_server_id
            .insert(call.server_id.clone(), number);
        self.calls.insert(number, call);

        let mut actions = vec![Action::ToServer(raw)];
        if let Some(after) = timeout {
            actions.push(Action::StartTimer {
                call: number,
                attempt: 1,
                after,
            });
        }
        actions
    }

    /// The timer of one attempt ran out. If that attempt is still in flight,
    /// the gateway gives up on it and answers the client itself.
    fn on_timeout(&mut self, number: u64, attempt: u32, now: Instant) -> Vec<Action> {
        // The call may have finished, or moved on to another attempt.
        if self
            .calls
            .get(&number)
            .is_none_or(|call| call.attempt != attempt)
        {
            return Vec::new();
        }
        let call = self.abandon(number);
        let limit_ms = call.timeout.unwrap_or_default().as_millis();
        let text = format!("Tool \"{}\" timed out after {limit_ms} ms", call.tool);
        vec![
            // Tell the server to stop. It may answer anyway; `abandoned` covers that.
            Action::ToServer(cancelled_notification(&call.server_id, "gateway timeout")),
            Action::ToClient(tool_error_reply(&call.client_id, &text)),
            Action::Audit(self.record(&call, Outcome::Timeout, call.attempt, None, now)),
        ]
    }

    /// The client cancels one of its requests. For a tracked call, the gateway
    /// stops its own work on it: no timeout reply, and a late answer is dropped.
    fn on_client_cancel(&mut self, message: Message, now: Instant) -> Vec<Action> {
        let cancelled_id = Id::from_value(&message.value["params"]["requestId"]);
        let number = self
            .calls
            .iter()
            .find(|(_, call)| Some(&call.client_id) == cancelled_id.as_ref())
            .map(|(number, _)| *number);
        let Some(number) = number else {
            return vec![Action::ToServer(message.raw)];
        };
        let call = self.abandon(number);
        vec![
            Action::ToServer(message.raw),
            Action::Audit(self.record(&call, Outcome::Cancelled, call.attempt, None, now)),
        ]
    }

    /// Stops tracking a call whose answer the gateway no longer wants.
    fn abandon(&mut self, number: u64) -> Call {
        let call = self
            .calls
            .remove(&number)
            .expect("the caller checked that the call exists");
        self.call_by_server_id.remove(&call.server_id);
        self.abandoned
            .insert(call.server_id.clone(), call.tool.clone());
        call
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
        if let Some(tool) = self.abandoned.remove(id) {
            let record = AuditRecord {
                tool,
                arguments: None,
                outcome: Outcome::LateResponse,
                duration_ms: 0,
                attempts: 0,
                detail: None,
            };
            return vec![Action::Audit(record)];
        }
        let Some(number) = self.call_by_server_id.remove(id) else {
            return match self.pending.remove(id) {
                Some(Pending::FilterToolList) => {
                    vec![Action::ToClient(self.filter_tool_list(message))]
                }
                _ => vec![Action::ToClient(message.raw)],
            };
        };
        let call = self
            .calls
            .remove(&number)
            .expect("every indexed call is stored");
        let (outcome, detail) = outcome_of(&message.value);
        let record = self.record(&call, outcome, 1, detail, now);
        vec![Action::ToClient(message.raw), Action::Audit(record)]
    }

    /// Removes the tools that policy blocks by name from a `tools/list` response.
    /// Returns the original line when nothing has to go.
    fn filter_tool_list(&self, message: Message) -> String {
        let Some(tools) = message
            .value
            .pointer("/result/tools")
            .and_then(Value::as_array)
        else {
            return message.raw;
        };
        let visible: Vec<Value> = tools
            .iter()
            .filter(|tool| match tool.get("name").and_then(Value::as_str) {
                Some(name) => self.policy.tool_visible(name),
                // An entry without a name is not the gateway's to judge.
                None => true,
            })
            .cloned()
            .collect();
        if visible.len() == tools.len() {
            return message.raw;
        }
        let mut value = message.value;
        value["result"]["tools"] = Value::Array(visible);
        value.to_string()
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
        let mut actions: Vec<Action> = self.pending.drain().map(|(id, _)| exited(&id)).collect();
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
        self.config.audit.log_arguments.then_some(arguments)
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

    // ---- Policy ----

    const DENY_DELETE: &str = "[policy]\ndeny = [\"delete_*\"]";

    fn tools_list_response(id: i64, names: &[&str]) -> String {
        let tools: Vec<Value> = names
            .iter()
            .map(|name| json!({"name": name, "inputSchema": {"type": "object"}}))
            .collect();
        json!({"jsonrpc": "2.0", "id": id, "result": {"tools": tools, "nextCursor": "abc"}})
            .to_string()
    }

    #[test]
    fn denied_call_is_answered_by_gateway() {
        let mut core = core_with(DENY_DELETE);
        let request = call_line(3, "delete_file", json!({"path": "/tmp/a"}));
        let actions = core.handle(Event::FromClient(request), Instant::now());

        let reason = "tool \"delete_file\" is on the deny list";
        assert!(!sent_to_server(&actions));
        let replies = to_client_json(&actions);
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["id"], 3);
        assert_eq!(replies[0]["result"]["isError"], true);
        assert_eq!(
            replies[0]["result"]["content"][0]["text"],
            format!("Blocked by gateway policy: {reason}")
        );
        assert_eq!(
            audits(&actions),
            [&AuditRecord {
                tool: "delete_file".into(),
                arguments: Some(json!({"path": "/tmp/a"})),
                outcome: Outcome::Denied,
                duration_ms: 0,
                attempts: 0,
                detail: Some(reason.into()),
            }]
        );
    }

    #[test]
    fn denied_call_leaves_nothing_pending() {
        let mut core = core_with(DENY_DELETE);
        let now = Instant::now();
        core.handle(
            Event::FromClient(call_line(3, "delete_file", json!({}))),
            now,
        );
        assert_eq!(core.handle(Event::ServerClosed, now), []);
    }

    #[test]
    fn allowed_call_still_reaches_the_server() {
        let mut core = core_with(DENY_DELETE);
        let request = call_line(4, "read_file", json!({}));
        assert_eq!(
            core.handle(Event::FromClient(request.clone()), Instant::now()),
            [Action::ToServer(request)]
        );
    }

    #[test]
    fn tools_list_response_hides_denied_tools() {
        let mut core = core_with(DENY_DELETE);
        let now = Instant::now();
        let request = r#"{"jsonrpc":"2.0","id":4,"method":"tools/list"}"#.to_string();
        assert_eq!(
            core.handle(Event::FromClient(request.clone()), now),
            [Action::ToServer(request)]
        );

        let response = tools_list_response(4, &["read_file", "delete_file", "delete_dir"]);
        let actions = core.handle(Event::FromServer(response), now);

        let replies = to_client_json(&actions);
        assert_eq!(actions.len(), 1);
        assert_eq!(replies[0]["id"], 4);
        assert_eq!(replies[0]["result"]["nextCursor"], "abc");
        let tools = replies[0]["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(
            tools[0],
            json!({"name": "read_file", "inputSchema": {"type": "object"}})
        );
    }

    #[test]
    fn tools_list_response_untouched_when_nothing_hidden() {
        let mut core = core_with(DENY_DELETE);
        let now = Instant::now();
        core.handle(
            Event::FromClient(r#"{"jsonrpc":"2.0","id":4,"method":"tools/list"}"#.into()),
            now,
        );
        let response = tools_list_response(4, &["read_file", "write_file"]);
        assert_eq!(
            core.handle(Event::FromServer(response.clone()), now),
            [Action::ToClient(response)]
        );
    }

    #[test]
    fn only_tools_list_responses_are_filtered() {
        let mut core = core_with(DENY_DELETE);
        let now = Instant::now();
        // Another method whose result happens to hold a `tools` array.
        core.handle(
            Event::FromClient(r#"{"jsonrpc":"2.0","id":5,"method":"x/other"}"#.into()),
            now,
        );
        let response = tools_list_response(5, &["delete_file"]);
        assert_eq!(
            core.handle(Event::FromServer(response.clone()), now),
            [Action::ToClient(response)]
        );
    }

    #[test]
    fn tools_list_error_response_is_forwarded_unchanged() {
        let mut core = core_with(DENY_DELETE);
        let now = Instant::now();
        core.handle(
            Event::FromClient(r#"{"jsonrpc":"2.0","id":4,"method":"tools/list"}"#.into()),
            now,
        );
        let response =
            r#"{"jsonrpc":"2.0","id":4,"error":{"code":-32603,"message":"x"}}"#.to_string();
        assert_eq!(
            core.handle(Event::FromServer(response.clone()), now),
            [Action::ToClient(response)]
        );
    }

    #[test]
    fn new_fails_on_invalid_policy_regex() {
        let config = Config::from_toml(
            "[[policy.argument_rules]]\ntool = \"x\"\npath = \"p\"\npattern = \"(\"",
        )
        .unwrap();
        assert!(Core::new(&config).is_err());
    }

    // ---- Timeouts and client cancel ----

    const SLOW_TIMEOUT: &str = "[tools.slow]\ntimeout_ms = 50";

    fn cancel_line(request_id: i64) -> String {
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": {"requestId": request_id, "reason": "user stopped"}})
        .to_string()
    }

    /// A core with one `slow` call, id 5, in flight since `t0`.
    fn core_with_slow_call(t0: Instant) -> Core {
        let mut core = core_with(SLOW_TIMEOUT);
        core.handle(
            Event::FromClient(call_line(5, "slow", json!({"ms": 2000}))),
            t0,
        );
        core
    }

    #[test]
    fn starts_timer_for_tool_with_timeout() {
        let mut core = core_with(SLOW_TIMEOUT);
        let request = call_line(5, "slow", json!({}));
        assert_eq!(
            core.handle(Event::FromClient(request.clone()), Instant::now()),
            [
                Action::ToServer(request),
                Action::StartTimer {
                    call: 1,
                    attempt: 1,
                    after: ms(50)
                }
            ]
        );
    }

    #[test]
    fn no_timer_without_timeout() {
        let mut core = core_with(SLOW_TIMEOUT);
        let request = call_line(5, "echo", json!({}));
        assert_eq!(
            core.handle(Event::FromClient(request.clone()), Instant::now()),
            [Action::ToServer(request)]
        );
    }

    #[test]
    fn default_timeout_applies() {
        let mut core = core_with("[timeouts]\ndefault_ms = 1000");
        let request = call_line(5, "echo", json!({}));
        assert_eq!(
            core.handle(Event::FromClient(request.clone()), Instant::now()),
            [
                Action::ToServer(request),
                Action::StartTimer {
                    call: 1,
                    attempt: 1,
                    after: ms(1000)
                }
            ]
        );
    }

    #[test]
    fn call_numbers_count_up() {
        let mut core = core_with("[timeouts]\ndefault_ms = 1000");
        let now = Instant::now();
        core.handle(Event::FromClient(call_line(5, "echo", json!({}))), now);
        let actions = core.handle(Event::FromClient(call_line(6, "echo", json!({}))), now);
        assert_eq!(
            actions[1],
            Action::StartTimer {
                call: 2,
                attempt: 1,
                after: ms(1000)
            }
        );
    }

    #[test]
    fn timeout_cancels_replies_and_audits() {
        let t0 = Instant::now();
        let mut core = core_with_slow_call(t0);
        let actions = core.handle(
            Event::Timeout {
                call: 1,
                attempt: 1,
            },
            t0 + ms(50),
        );

        assert_eq!(actions.len(), 3);
        let Action::ToServer(cancel) = &actions[0] else {
            panic!("expected a cancel first")
        };
        let cancel: Value = serde_json::from_str(cancel).unwrap();
        assert_eq!(cancel["method"], "notifications/cancelled");
        assert_eq!(cancel["params"]["requestId"], 5);
        assert_eq!(cancel["params"]["reason"], "gateway timeout");

        let replies = to_client_json(&actions);
        assert_eq!(replies[0]["id"], 5);
        assert_eq!(replies[0]["result"]["isError"], true);
        assert_eq!(
            replies[0]["result"]["content"][0]["text"],
            "Tool \"slow\" timed out after 50 ms"
        );

        assert_eq!(
            audits(&actions),
            [&AuditRecord {
                tool: "slow".into(),
                arguments: Some(json!({"ms": 2000})),
                outcome: Outcome::Timeout,
                duration_ms: 50,
                attempts: 1,
                detail: None,
            }]
        );
    }

    #[test]
    fn late_response_is_dropped_and_audited() {
        let t0 = Instant::now();
        let mut core = core_with_slow_call(t0);
        core.handle(
            Event::Timeout {
                call: 1,
                attempt: 1,
            },
            t0 + ms(50),
        );

        let actions = core.handle(Event::FromServer(text_result_line(5, "done")), t0 + ms(90));
        assert_eq!(
            actions,
            [Action::Audit(AuditRecord {
                tool: "slow".into(),
                arguments: None,
                outcome: Outcome::LateResponse,
                duration_ms: 0,
                attempts: 0,
                detail: None,
            })]
        );
        // The id is forgotten after one late response.
        let again = text_result_line(5, "done");
        assert_eq!(
            core.handle(Event::FromServer(again.clone()), t0 + ms(95)),
            [Action::ToClient(again)]
        );
    }

    #[test]
    fn timer_for_finished_call_is_ignored() {
        let t0 = Instant::now();
        let mut core = core_with_slow_call(t0);
        core.handle(Event::FromServer(text_result_line(5, "done")), t0 + ms(10));
        assert_eq!(
            core.handle(
                Event::Timeout {
                    call: 1,
                    attempt: 1
                },
                t0 + ms(50)
            ),
            []
        );
    }

    #[test]
    fn timer_for_another_attempt_is_ignored() {
        let t0 = Instant::now();
        let mut core = core_with_slow_call(t0);
        assert_eq!(
            core.handle(
                Event::Timeout {
                    call: 1,
                    attempt: 2
                },
                t0 + ms(50)
            ),
            []
        );
        // The call is still in flight.
        let response = text_result_line(5, "done");
        assert_eq!(
            core.handle(Event::FromServer(response.clone()), t0 + ms(60))[0],
            Action::ToClient(response)
        );
    }

    #[test]
    fn timed_out_call_is_not_pending_when_server_closes() {
        let t0 = Instant::now();
        let mut core = core_with_slow_call(t0);
        core.handle(
            Event::Timeout {
                call: 1,
                attempt: 1,
            },
            t0 + ms(50),
        );
        assert_eq!(core.handle(Event::ServerClosed, t0 + ms(60)), []);
    }

    #[test]
    fn progress_does_not_reset_timer() {
        let t0 = Instant::now();
        let mut core = core_with_slow_call(t0);
        let progress = r#"{"jsonrpc":"2.0","method":"notifications/progress","params":{"progressToken":1,"progress":5}}"#;
        assert_eq!(
            core.handle(Event::FromServer(progress.to_string()), t0 + ms(40)),
            [Action::ToClient(progress.to_string())]
        );
        let actions = core.handle(
            Event::Timeout {
                call: 1,
                attempt: 1,
            },
            t0 + ms(50),
        );
        assert_eq!(audits(&actions)[0].outcome, Outcome::Timeout);
    }

    #[test]
    fn client_cancel_stops_tracking() {
        let t0 = Instant::now();
        let mut core = core_with_slow_call(t0);
        let cancel = cancel_line(5);

        let actions = core.handle(Event::FromClient(cancel.clone()), t0 + ms(20));
        assert_eq!(
            actions,
            [
                Action::ToServer(cancel),
                Action::Audit(AuditRecord {
                    tool: "slow".into(),
                    arguments: Some(json!({"ms": 2000})),
                    outcome: Outcome::Cancelled,
                    duration_ms: 20,
                    attempts: 1,
                    detail: None,
                }),
            ]
        );
        // No timeout reply for a cancelled call.
        assert_eq!(
            core.handle(
                Event::Timeout {
                    call: 1,
                    attempt: 1
                },
                t0 + ms(50)
            ),
            []
        );
        // A response that still arrives is not forwarded.
        let late = core.handle(Event::FromServer(text_result_line(5, "done")), t0 + ms(60));
        assert!(to_client_json(&late).is_empty());
        assert_eq!(audits(&late)[0].outcome, Outcome::LateResponse);
    }

    #[test]
    fn cancel_for_unknown_request_is_forwarded() {
        let mut core = core_with(SLOW_TIMEOUT);
        let cancel = cancel_line(99);
        assert_eq!(
            core.handle(Event::FromClient(cancel.clone()), Instant::now()),
            [Action::ToServer(cancel)]
        );
    }

    #[test]
    fn cancel_from_server_is_forwarded() {
        let t0 = Instant::now();
        let mut core = core_with_slow_call(t0);
        // The server cancels one of its own requests. Client call 5 is untouched.
        let cancel = cancel_line(5);
        assert_eq!(
            core.handle(Event::FromServer(cancel.clone()), t0),
            [Action::ToClient(cancel)]
        );
        let actions = core.handle(
            Event::Timeout {
                call: 1,
                attempt: 1,
            },
            t0 + ms(50),
        );
        assert_eq!(audits(&actions)[0].outcome, Outcome::Timeout);
    }

    #[test]
    fn client_close_and_shutdown_need_no_actions() {
        let mut core = core();
        let now = Instant::now();
        assert_eq!(core.handle(Event::ClientClosed, now), []);
        assert_eq!(core.handle(Event::Shutdown, now), []);
    }
}
