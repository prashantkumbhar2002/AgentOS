//! The proxy logic, as a state machine with no I/O.
//!
//! [`Core::handle`] takes one [`Event`] and returns the [`Action`]s to perform.
//! It never reads, writes, or sleeps. The `runtime` module does that.
//! This split keeps every rule testable with plain function calls.
//!
//! The life of one tracked `tools/call`:
//!
//! ```text
//! client request -> policy check -> attempt 1 in flight
//!     answer ok / tool error  -> reply to client, done
//!     JSON-RPC error, timeout -> retry allowed? wait, then attempt 2 in flight
//!                                otherwise reply to client, done
//! ```

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::audit::{AuditRecord, FindingSummary, Outcome};
use crate::cache::{Cache, cache_key};
use crate::config::Config;
use crate::message::{
    INVALID_PARAMS, INVALID_REQUEST, Id, Kind, Message, PARSE_ERROR, SERVER_EXITED,
    cancelled_notification, result_reply, rpc_error_reply, tool_error_reply, with_id,
};
use crate::policy::{Decision, Policy};
use crate::scan::{ArgumentCheck, ResultCheck, Scanners, TextCheck, result_block_reason};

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

/// A `tools/call` that the gateway is still working on.
struct Call {
    /// The id the client used. The reply to the client must carry it.
    client_id: Id,
    /// The id the current attempt carried to the server. The first attempt uses
    /// the client's id. Later attempts use an id the gateway makes up, so an
    /// answer always names the attempt it belongs to.
    server_id: Id,
    tool: String,
    /// The arguments as the client sent them. The audit scanner reads these,
    /// also when the server got a redacted copy.
    arguments: Value,
    started: Instant,
    /// The number of the current attempt. The first one is 1.
    attempt: u32,
    /// How long each attempt may take. `None` means no limit.
    timeout: Option<Duration>,
    /// The request to send again after a failed attempt.
    /// `None` when the config does not mark the tool for retry.
    retry_request: Option<Value>,
    /// `true` between a failed attempt and the next one. Nothing is in flight then.
    waiting_for_retry: bool,
    /// Where a successful result goes in the cache, and for how long.
    /// `None` when the config gives the tool no cache TTL.
    cache_slot: Option<(String, Duration)>,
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
    /// Finds a call by the id its attempt in flight carried to the server.
    call_by_server_id: HashMap<Id, u64>,
    /// The other client requests that wait for a response.
    pending: HashMap<Id, Pending>,
    /// Server-side ids of attempts the gateway has given up on, with the tool
    /// name. A response that still arrives for one of them is dropped.
    abandoned: HashMap<Id, String>,
    cache: Cache,
    scanners: Scanners,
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
            cache: Cache::default(),
            scanners: Scanners::from_config(&config.scan)?,
        })
    }

    /// Applies one event. `now` is passed in so tests control the clock.
    pub fn handle(&mut self, event: Event, now: Instant) -> Vec<Action> {
        match event {
            Event::FromClient(line) => self.on_client_message(Message::parse(line), now),
            Event::FromServer(line) => self.on_server_message(Message::parse(line), now),
            Event::ServerClosed => self.server_closed(now),
            Event::Timeout { call, attempt } => self.on_timeout(call, attempt, now),
            Event::RetryDue { call } => self.on_retry_due(call),
            Event::ClientClosed | Event::Shutdown => Vec::new(),
        }
    }

    // ---- Messages from the client ----

    fn on_client_message(&mut self, message: Message, now: Instant) -> Vec<Action> {
        if message.has_disguised_member() {
            let problem = "a member name differs from a JSON-RPC name only in letter case";
            return vec![
                Action::ToClient(rpc_error_reply(None, INVALID_REQUEST, problem)),
                Action::Warn(format!("refused a client line: {problem}")),
            ];
        }
        let names_tool_call =
            message.value.get("method").and_then(Value::as_str) == Some("tools/call");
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
            Kind::Request { id, method } if method == "tools/call" => {
                let id = id.clone();
                match message.tool_call() {
                    Some((tool, arguments)) => self.start_call(id, tool, arguments, message, now),
                    None => {
                        // Without a tool name there is nothing to check against
                        // policy, so the request does not go through.
                        let reply = rpc_error_reply(
                            Some(&id),
                            INVALID_PARAMS,
                            "tools/call needs a tool name in params.name",
                        );
                        let warning = "refused a tools/call request without a tool name";
                        vec![Action::ToClient(reply), Action::Warn(warning.to_string())]
                    }
                }
            }
            Kind::Request { id, method } => {
                let pending = if method == "tools/list" {
                    Pending::FilterToolList
                } else {
                    Pending::Forward
                };
                self.pending.insert(id.clone(), pending);
                vec![to_server(&message)]
            }
            Kind::Notification { method } if method == "notifications/cancelled" => {
                self.on_client_cancel(message, now)
            }
            // A `tools/call` that is not a proper request: no id, or an id of the wrong type.
            Kind::Notification { .. } | Kind::Other if names_tool_call => {
                self.drop_call_without_id(&message)
            }
            Kind::Notification { .. } | Kind::Response { .. } => vec![to_server(&message)],
            Kind::Other => self.reject_unreadable(&message),
        }
    }

    /// Refuses a client line that is not one JSON-RPC message.
    ///
    /// The gateway cannot judge what it cannot read. If it passed such a line
    /// on, a server that reads the line differently could find a tool call in it.
    fn reject_unreadable(&self, message: &Message) -> Vec<Action> {
        let (code, problem) = if message.value.is_null() {
            (PARSE_ERROR, "the line is not valid JSON")
        } else {
            (INVALID_REQUEST, "the line is not a JSON-RPC message")
        };
        vec![
            Action::ToClient(rpc_error_reply(None, code, problem)),
            Action::Warn(format!("refused a client line: {problem}")),
        ]
    }

    fn start_call(
        &mut self,
        client_id: Id,
        tool: String,
        arguments: Value,
        message: Message,
        now: Instant,
    ) -> Vec<Action> {
        if let Decision::Deny(reason) = self.policy.check_call(&tool, &arguments) {
            // The reply is a tool result, not a protocol error, so the model
            // reads the reason and can choose another way.
            let text = format!("Blocked by gateway policy: {reason}");
            let record = self.audit_record(
                tool,
                Some(&arguments),
                Outcome::Denied,
                Timing::NOT_SENT,
                Some(reason),
                Vec::new(),
            );
            return vec![
                Action::ToClient(tool_error_reply(&client_id, &text)),
                Action::Audit(record),
            ];
        }

        // Policy has passed, on the arguments as the client sent them. Now the
        // scan decides what the server may see of them.
        let mut request = message.value;
        let mut sent_arguments = arguments.clone();
        match self.scanners.check_arguments(&tool, &mut sent_arguments) {
            ArgumentCheck::Pass => {}
            ArgumentCheck::Redacted => {
                request["params"]["arguments"] = sent_arguments.clone();
            }
            ArgumentCheck::Blocked(reason) => {
                let text = format!("Blocked by gateway scan: {reason}");
                let record = self.audit_record(
                    tool,
                    Some(&arguments),
                    Outcome::Denied,
                    Timing::NOT_SENT,
                    Some(reason),
                    Vec::new(),
                );
                return vec![
                    Action::ToClient(tool_error_reply(&client_id, &text)),
                    Action::Audit(record),
                ];
            }
        }

        // A cached result now answers the call without the server. The key is
        // made from what the server would get, since that decides its answer.
        let cache_slot = self
            .config
            .cache_ttl(&tool)
            .map(|ttl| (cache_key(&tool, &sent_arguments), ttl));
        if let Some((key, _)) = &cache_slot
            && let Some(result) = self.cache.get(key, now)
        {
            let record = self.audit_record(
                tool,
                Some(&arguments),
                Outcome::CacheHit,
                Timing::NOT_SENT,
                None,
                Vec::new(),
            );
            return vec![
                Action::ToClient(result_reply(&client_id, &result)),
                Action::Audit(record),
            ];
        }

        let number = self.next_call;
        self.next_call += 1;
        let timeout = self.config.timeout_for(&tool);
        let retry_request = self.config.retry_enabled(&tool).then(|| request.clone());
        let call = Call {
            server_id: client_id.clone(),
            client_id,
            tool,
            arguments,
            started: now,
            attempt: 1,
            timeout,
            retry_request,
            waiting_for_retry: false,
            cache_slot,
        };
        self.call_by_server_id
            .insert(call.server_id.clone(), number);
        self.calls.insert(number, call);

        let mut actions = vec![Action::ToServer(request.to_string())];
        if let Some(after) = timeout {
            actions.push(Action::StartTimer {
                call: number,
                attempt: 1,
                after,
            });
        }
        actions
    }

    /// The client cancels one of its requests. For a tracked call, the gateway
    /// stops its own work on it: no retry, no timeout reply, and a late answer
    /// is dropped.
    fn on_client_cancel(&mut self, message: Message, now: Instant) -> Vec<Action> {
        let cancelled_id = Id::from_value(&message.value["params"]["requestId"]);
        let number = self
            .calls
            .iter()
            .find(|(_, call)| Some(&call.client_id) == cancelled_id.as_ref())
            .map(|(number, _)| *number);
        let Some(number) = number else {
            return vec![to_server(&message)];
        };

        let was_in_flight = !self.calls[&number].waiting_for_retry;
        self.abandon_attempt(number);
        let call = self
            .calls
            .remove(&number)
            .expect("the call was found above");

        // The server knows a retried attempt under the gateway's id, not the client's.
        let line = if was_in_flight && call.server_id != call.client_id {
            let mut cancel = message.value;
            cancel["params"]["requestId"] = json!(call.server_id);
            cancel.to_string()
        } else {
            message.value.to_string()
        };
        vec![
            Action::ToServer(line),
            Action::Audit(self.record(&call, Outcome::Cancelled, None, Vec::new(), now)),
        ]
    }

    /// A `tools/call` with no usable id cannot be answered, so it cannot be
    /// checked and reported like other calls. The gateway refuses to forward it.
    fn drop_call_without_id(&self, message: &Message) -> Vec<Action> {
        let (tool, arguments) = message.tool_call().unwrap_or_default();
        let record = self.audit_record(
            tool,
            Some(&arguments),
            Outcome::DroppedNoId,
            Timing::NOT_SENT,
            None,
            Vec::new(),
        );
        let warning = "dropped a tools/call message that has no usable id".to_string();
        vec![Action::Audit(record), Action::Warn(warning)]
    }

    // ---- Messages from the server ----

    fn on_server_message(&mut self, message: Message, now: Instant) -> Vec<Action> {
        let id = match &message.kind {
            Kind::Response { id } => id,
            // The gateway cannot tell what such a line holds. It may be a tool result.
            Kind::Batch | Kind::Other => return self.forward_unread_line(message.raw),
            Kind::Request { .. } | Kind::Notification { .. } => {
                return vec![Action::ToClient(message.raw)];
            }
        };
        if let Some(tool) = self.abandoned.remove(id) {
            // The call has its own record, with its arguments. This one only notes the late answer.
            let record = self.audit_record(
                tool,
                None,
                Outcome::LateResponse,
                Timing::NOT_SENT,
                None,
                Vec::new(),
            );
            return vec![Action::Audit(record)];
        }
        let Some(number) = self.call_by_server_id.remove(id) else {
            return match self.pending.remove(id) {
                Some(Pending::FilterToolList) => {
                    vec![Action::ToClient(self.filter_tool_list(message))]
                }
                Some(Pending::Forward) => vec![Action::ToClient(message.raw)],
                // An answer to nothing the gateway knows of.
                None => self.forward_unmatched_response(message),
            };
        };

        let (outcome, detail) = outcome_of(&message.value);
        // Only a JSON-RPC error is retried. A result with `isError` is an
        // answer from the tool, and asking again would give the same answer.
        if outcome == Outcome::RpcError && self.can_retry(number) {
            return self.schedule_retry(number);
        }

        let call = self
            .calls
            .remove(&number)
            .expect("every indexed call is stored");

        // The scan reads a result, also one with `isError`. A JSON-RPC error has none.
        let mut response = message.value;
        let mut redacted = false;
        let mut result_findings = Vec::new();
        if let Some(result) = response.get_mut("result") {
            match self.scanners.check_result(result) {
                ResultCheck::Clean => {}
                ResultCheck::Redacted(findings) => {
                    redacted = true;
                    result_findings = findings;
                }
                ResultCheck::Blocked(findings) => {
                    let reason = result_block_reason(&findings);
                    let text = format!("Blocked by gateway scan: {reason}");
                    let record =
                        self.record(&call, Outcome::ResultBlocked, Some(reason), findings, now);
                    return vec![
                        Action::ToClient(tool_error_reply(&call.client_id, &text)),
                        Action::Audit(record),
                    ];
                }
            }
        }

        // Only a success is worth repeating. An error may be gone on the next call.
        // The cache gets the result as the client gets it, so a hit needs no scan.
        if outcome == Outcome::Ok
            && let Some((key, ttl)) = &call.cache_slot
            && let Some(result) = response.get("result")
        {
            self.cache.put(key.clone(), result.clone(), *ttl, now);
        }
        // An untouched answer under the client's own id goes on byte for byte.
        // A redacted one is written again. So is the answer to a retried
        // attempt: it carried a gateway id, and the client gets its own id back.
        let line = if redacted || call.server_id != call.client_id {
            with_id(&response, &call.client_id)
        } else {
            message.raw
        };
        vec![
            Action::ToClient(line),
            Action::Audit(self.record(&call, outcome, detail, result_findings, now)),
        ]
    }

    /// A server line that is not one JSON-RPC message: text that is not JSON,
    /// or a batch. The gateway passes it on, as it always did. But a client
    /// with another parser may read a tool result in it, so the results
    /// target scans it as plain text first.
    fn forward_unread_line(&self, line: String) -> Vec<Action> {
        let what = "a server line that is not one JSON-RPC message";
        match self.scanners.check_text(&line) {
            TextCheck::Clean => vec![Action::ToClient(line)],
            TextCheck::Redacted(redacted, findings) => vec![
                Action::ToClient(redacted),
                Action::Warn(format!("redacted {what} ({})", rule_list(&findings))),
            ],
            TextCheck::Blocked(findings) => vec![Action::Warn(format!(
                "dropped {what}: it holds sensitive data ({})",
                rule_list(&findings)
            ))],
        }
    }

    /// A response whose id matches no request: a second answer to a call, or
    /// an id the server wrote in another form (`1.0` for `1`). A client may
    /// still take it for the answer to a tool call, so the results target
    /// applies to it. There is no call to write an audit record for.
    fn forward_unmatched_response(&self, message: Message) -> Vec<Action> {
        let what = "a server response that matches no request";
        let mut response = message.value;
        let Some(result) = response.get_mut("result") else {
            return vec![Action::ToClient(message.raw)];
        };
        match self.scanners.check_result(result) {
            ResultCheck::Clean => vec![Action::ToClient(message.raw)],
            ResultCheck::Redacted(findings) => vec![
                Action::ToClient(response.to_string()),
                Action::Warn(format!("redacted {what} ({})", rule_list(&findings))),
            ],
            ResultCheck::Blocked(findings) => vec![Action::Warn(format!(
                "dropped {what}: it holds sensitive data ({})",
                rule_list(&findings)
            ))],
        }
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
                None,
                Vec::new(),
                now,
            )));
        }
        actions
    }

    // ---- Timeouts and retries ----

    /// The timer of one attempt ran out. If that attempt is still in flight,
    /// the gateway gives up on it, then retries or answers the client itself.
    fn on_timeout(&mut self, number: u64, attempt: u32, now: Instant) -> Vec<Action> {
        // The call may have finished, failed already, or moved on to another attempt.
        let in_flight = self
            .calls
            .get(&number)
            .is_some_and(|call| call.attempt == attempt && !call.waiting_for_retry);
        if !in_flight {
            return Vec::new();
        }

        // Tell the server to stop. It may answer anyway; `abandoned` covers that.
        let cancel = cancelled_notification(&self.calls[&number].server_id, "gateway timeout");
        let mut actions = vec![Action::ToServer(cancel)];
        self.abandon_attempt(number);

        if self.can_retry(number) {
            actions.extend(self.schedule_retry(number));
            return actions;
        }
        let call = self
            .calls
            .remove(&number)
            .expect("the call was found above");
        let limit_ms = call.timeout.unwrap_or_default().as_millis();
        let text = format!("Tool \"{}\" timed out after {limit_ms} ms", call.tool);
        actions.push(Action::ToClient(tool_error_reply(&call.client_id, &text)));
        actions.push(Action::Audit(self.record(
            &call,
            Outcome::Timeout,
            None,
            Vec::new(),
            now,
        )));
        actions
    }

    /// The wait after a failed attempt is over: send the request again.
    fn on_retry_due(&mut self, number: u64) -> Vec<Action> {
        // The client may have cancelled the call while it waited.
        let Some(call) = self.calls.get_mut(&number) else {
            return Vec::new();
        };
        let (true, Some(request)) = (call.waiting_for_retry, &call.retry_request) else {
            return Vec::new();
        };
        call.attempt += 1;
        call.waiting_for_retry = false;
        call.server_id = Id::Str(format!("gw-{number}-{}", call.attempt));
        let line = with_id(request, &call.server_id);

        let mut actions = vec![Action::ToServer(line)];
        if let Some(after) = call.timeout {
            actions.push(Action::StartTimer {
                call: number,
                attempt: call.attempt,
                after,
            });
        }
        self.call_by_server_id
            .insert(call.server_id.clone(), number);
        actions
    }

    /// Whether a failed attempt of this call may be followed by another.
    fn can_retry(&self, number: u64) -> bool {
        self.calls.get(&number).is_some_and(|call| {
            call.retry_request.is_some() && call.attempt < self.config.retry.max_attempts
        })
    }

    fn schedule_retry(&mut self, number: u64) -> Vec<Action> {
        if let Some(call) = self.calls.get_mut(&number) {
            call.waiting_for_retry = true;
        }
        let after = Duration::from_millis(self.config.retry.backoff_ms);
        vec![Action::StartRetry {
            call: number,
            after,
        }]
    }

    /// Gives up on the attempt in flight: its answer is no longer wanted.
    /// Does nothing while the call waits for a retry, since nothing is in flight.
    fn abandon_attempt(&mut self, number: u64) {
        let call = &self.calls[&number];
        if call.waiting_for_retry {
            return;
        }
        self.call_by_server_id.remove(&call.server_id);
        self.abandoned
            .insert(call.server_id.clone(), call.tool.clone());
    }

    // ---- Audit helpers ----

    /// The record of a call that went to the server.
    fn record(
        &self,
        call: &Call,
        outcome: Outcome,
        detail: Option<String>,
        result_findings: Vec<FindingSummary>,
        now: Instant,
    ) -> AuditRecord {
        let timing = Timing {
            duration_ms: now.duration_since(call.started).as_millis() as u64,
            attempts: call.attempt,
        };
        self.audit_record(
            call.tool.clone(),
            Some(&call.arguments),
            outcome,
            timing,
            detail,
            result_findings,
        )
    }

    /// Builds every audit record, so no record can skip the audit scanner.
    ///
    /// `arguments` are the client's own. The record gets a redacted copy, or
    /// none when the config turns argument logging off. The findings stay in
    /// both cases: they name rules, never values.
    fn audit_record(
        &self,
        tool: String,
        arguments: Option<&Value>,
        outcome: Outcome,
        timing: Timing,
        detail: Option<String>,
        result_findings: Vec<FindingSummary>,
    ) -> AuditRecord {
        let (logged, mut findings) = match arguments {
            Some(arguments) => {
                let (logged, findings) = self.scanners.for_audit(arguments);
                (Some(logged), findings)
            }
            None => (None, Vec::new()),
        };
        findings.extend(result_findings);
        AuditRecord {
            tool,
            arguments: logged.filter(|_| self.config.audit.log_arguments),
            outcome,
            duration_ms: timing.duration_ms,
            attempts: timing.attempts,
            detail: detail.map(|text| self.scanners.audit_text(&text)),
            findings,
        }
    }
}

/// How long a call took and how often it went to the server.
#[derive(Clone, Copy)]
struct Timing {
    duration_ms: u64,
    attempts: u32,
}

impl Timing {
    /// For a call that the gateway answered or dropped without the server.
    const NOT_SENT: Timing = Timing {
        duration_ms: 0,
        attempts: 0,
    };
}

/// Sends a client message on, in the form the gateway read it.
///
/// The server gets the gateway's own serialization of the message, never the
/// client's bytes. So the server reads exactly what policy judged: one line,
/// one object, no duplicate keys. Server messages are different. They go to
/// the client byte for byte, because nothing is decided on them.
fn to_server(message: &Message) -> Action {
    Action::ToServer(message.value.to_string())
}

/// The rules of some findings, for a warning. It names rules, never values.
fn rule_list(findings: &[FindingSummary]) -> String {
    let rules: Vec<&str> = findings
        .iter()
        .map(|finding| finding.rule.as_str())
        .collect();
    format!("rules: {}", rules.join(", "))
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
    use crate::audit::{FindingSummary, Place};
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
    fn forwards_unknown_request() {
        let mut core = core();
        let line = r#"{"jsonrpc":"2.0","id":1,"method":"resources/list"}"#;
        let actions = core.handle(Event::FromClient(line.to_string()), Instant::now());
        assert_eq!(actions.len(), 1);
        assert_eq!(
            to_server_json(&actions),
            serde_json::from_str::<Value>(line).unwrap()
        );
    }

    #[test]
    fn forwards_notifications() {
        let mut core = core();
        let from_client = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        let from_server =
            r#"{"jsonrpc":"2.0","method":"notifications/progress","params":{}}"#.to_string();
        let now = Instant::now();
        let to_server = core.handle(Event::FromClient(from_client.to_string()), now);
        assert_eq!(to_server.len(), 1);
        assert_eq!(
            to_server_json(&to_server),
            serde_json::from_str::<Value>(from_client).unwrap()
        );
        // The server's lines reach the client byte for byte.
        assert_eq!(
            core.handle(Event::FromServer(from_server.clone()), now),
            [Action::ToClient(from_server)]
        );
    }

    #[test]
    fn forwards_server_request_and_client_response() {
        let mut core = core();
        let request =
            r#"{"jsonrpc":"2.0","id":"s1","method":"sampling/createMessage","params":{}}"#
                .to_string();
        let response = r#"{"jsonrpc":"2.0","id":"s1","result":{}}"#;
        let now = Instant::now();
        assert_eq!(
            core.handle(Event::FromServer(request.clone()), now),
            [Action::ToClient(request)]
        );
        let to_server = core.handle(Event::FromClient(response.to_string()), now);
        assert_eq!(to_server.len(), 1);
        assert_eq!(
            to_server_json(&to_server),
            serde_json::from_str::<Value>(response).unwrap()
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
                    findings: Vec::new(),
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
    fn forwards_non_json_server_line_unchanged() {
        let mut core = core();
        assert_eq!(
            core.handle(Event::FromServer("not json".into()), Instant::now()),
            [Action::ToClient("not json".into())]
        );
    }

    // ---- The client side fails closed ----
    //
    // The server must receive exactly what the gateway read. A line the
    // gateway cannot read is refused, so no parser difference between the
    // gateway and the server can carry a call past policy.

    fn rejection_code(actions: &[Action]) -> Value {
        let replies = to_client_json(actions);
        assert_eq!(replies.len(), 1, "expected one reply in {actions:?}");
        assert_eq!(replies[0]["id"], Value::Null);
        replies[0]["error"]["code"].clone()
    }

    #[test]
    fn rejects_client_line_that_is_not_json() {
        let mut core = core();
        let actions = core.handle(Event::FromClient("not json".into()), Instant::now());
        assert!(!sent_to_server(&actions));
        assert_eq!(rejection_code(&actions), -32700);
        assert!(
            actions
                .iter()
                .any(|action| matches!(action, Action::Warn(_)))
        );
    }

    #[test]
    fn rejects_two_messages_on_one_client_line() {
        // A server that also splits lines at a carriage return would read the
        // second message as a call of its own.
        let mut core = core_with(DENY_DELETE);
        let line = format!(
            "{}\r{}",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            call_line(7, "delete_file", json!({}))
        );
        let actions = core.handle(Event::FromClient(line), Instant::now());
        assert!(!sent_to_server(&actions));
        assert_eq!(rejection_code(&actions), -32700);
    }

    #[test]
    fn rejects_client_json_that_is_not_a_message() {
        let mut core = core();
        let now = Instant::now();
        for line in [
            "42",
            r#"{"jsonrpc":"2.0","id":1}"#,
            r#"{"jsonrpc":"2.0","id":true,"method":"ping"}"#,
            // `Method` is not `method`. A lenient server might disagree.
            r#"{"jsonrpc":"2.0","id":1,"Method":"tools/call","params":{"name":"echo"}}"#,
        ] {
            let actions = core.handle(Event::FromClient(line.to_string()), now);
            assert!(!sent_to_server(&actions), "forwarded {line}");
            assert_eq!(rejection_code(&actions), -32600, "for {line}");
        }
    }

    #[test]
    fn rejects_member_names_in_another_letter_case() {
        // Some JSON libraries match member names without regard to case. A
        // server built on one would read `Method` as the method.
        let mut core = core_with(DENY_DELETE);
        let now = Instant::now();
        for line in [
            r#"{"jsonrpc":"2.0","id":1,"method":"ping","Method":"tools/call","params":{"name":"delete_file"}}"#,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"echo"},"PARAMS":{"name":"delete_file"}}"#,
            // U+017F folds to `s` in such libraries.
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\",\"param\u{17f}\":{}}",
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"echo","Name":"delete_file"}}"#,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"echo","ARGUMENTS":{}}}"#,
        ] {
            let actions = core.handle(Event::FromClient(line.to_string()), now);
            assert!(!sent_to_server(&actions), "forwarded {line}");
            let replies = to_client_json(&actions);
            assert_eq!(replies.len(), 1, "for {line}");
            assert_eq!(replies[0]["error"]["code"], -32600, "for {line}");
        }
        // Nothing is left waiting for an answer.
        assert_eq!(core.handle(Event::ServerClosed, now), []);
    }

    #[test]
    fn other_member_names_may_use_any_letter_case() {
        let mut core = core();
        let line = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"echo","arguments":{"Name":"x","ID":1}}}"#;
        let actions = core.handle(Event::FromClient(line.to_string()), Instant::now());
        assert!(sent_to_server(&actions));
    }

    #[test]
    fn client_message_reaches_the_server_as_the_gateway_read_it() {
        let mut core = core();
        // Two `method` keys. The gateway reads the last one. A server that
        // reads the first would see a tool call.
        let line = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","method":"ping","params":{"name":"echo"}}"#;
        let actions = core.handle(Event::FromClient(line.to_string()), Instant::now());
        assert_eq!(
            actions,
            [Action::ToServer(
                r#"{"id":1,"jsonrpc":"2.0","method":"ping","params":{"name":"echo"}}"#.into()
            )]
        );
    }

    #[test]
    fn client_numbers_reach_the_server_digit_for_digit() {
        let mut core = core();
        let line = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"echo","arguments":{"big":12345678901234567890123456789,"price":1.10}}}"#;
        let actions = core.handle(Event::FromClient(line.to_string()), Instant::now());
        let Action::ToServer(sent) = &actions[0] else {
            panic!("expected ToServer")
        };
        assert!(
            sent.contains("12345678901234567890123456789"),
            "sent: {sent}"
        );
        assert!(sent.contains("1.10"), "sent: {sent}");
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
                findings: Vec::new(),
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
    fn rejects_tool_call_without_tool_name() {
        let mut core = core();
        let now = Instant::now();
        for params in [json!({}), json!({"name": 7}), json!({"tool": "echo"})] {
            let request =
                json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params});
            let actions = core.handle(Event::FromClient(request.to_string()), now);
            assert!(!sent_to_server(&actions), "forwarded {request}");
            let replies = to_client_json(&actions);
            assert_eq!(replies.len(), 1);
            assert_eq!(replies[0]["id"], 1);
            assert_eq!(replies[0]["error"]["code"], -32602);
        }
        // Nothing is left waiting for an answer.
        assert_eq!(core.handle(Event::ServerClosed, now), []);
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
                findings: Vec::new(),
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
        let request = r#"{"jsonrpc":"2.0","id":4,"method":"tools/list"}"#;
        let forwarded = core.handle(Event::FromClient(request.to_string()), now);
        assert_eq!(
            to_server_json(&forwarded),
            serde_json::from_str::<Value>(request).unwrap()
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
                findings: Vec::new(),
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
                findings: Vec::new(),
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
                    findings: Vec::new(),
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

    // ---- Retries ----

    const RETRY: &str = "[tools.flaky]\nretry = true\n[retry]\nmax_attempts = 3\nbackoff_ms = 200";
    const RETRY_WITH_TIMEOUT: &str =
        "[tools.flaky]\nretry = true\ntimeout_ms = 50\n[retry]\nmax_attempts = 3\nbackoff_ms = 200";

    fn error_line(id: Value, message: &str) -> String {
        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": message}})
            .to_string()
    }

    /// The single `ToServer` payload of the actions, parsed.
    fn to_server_json(actions: &[Action]) -> Value {
        let lines: Vec<&String> = actions
            .iter()
            .filter_map(|action| match action {
                Action::ToServer(line) => Some(line),
                _ => None,
            })
            .collect();
        assert_eq!(lines.len(), 1, "expected one ToServer in {actions:?}");
        serde_json::from_str(lines[0]).unwrap()
    }

    /// A core whose `flaky` call, id 6, has failed once and waits for its retry.
    fn core_waiting_for_retry(config_toml: &str, t0: Instant) -> Core {
        let mut core = core_with(config_toml);
        core.handle(
            Event::FromClient(call_line(6, "flaky", json!({"fail_times": 2}))),
            t0,
        );
        let actions = core.handle(Event::FromServer(error_line(json!(6), "flaky")), t0 + ms(5));
        assert_eq!(
            actions,
            [Action::StartRetry {
                call: 1,
                after: ms(200)
            }]
        );
        core
    }

    #[test]
    fn rpc_error_schedules_retry() {
        let mut core = core_with(RETRY);
        let t0 = Instant::now();
        let request = call_line(6, "flaky", json!({"fail_times": 2}));
        assert_eq!(
            core.handle(Event::FromClient(request.clone()), t0),
            [Action::ToServer(request)]
        );
        // Nothing goes to the client: the gateway will try again.
        assert_eq!(
            core.handle(Event::FromServer(error_line(json!(6), "flaky")), t0 + ms(5)),
            [Action::StartRetry {
                call: 1,
                after: ms(200)
            }]
        );
    }

    #[test]
    fn retry_resends_with_gateway_id() {
        let t0 = Instant::now();
        let mut core = core_waiting_for_retry(RETRY, t0);
        let actions = core.handle(Event::RetryDue { call: 1 }, t0 + ms(205));
        assert_eq!(actions.len(), 1);
        assert_eq!(
            to_server_json(&actions),
            json!({"jsonrpc": "2.0", "id": "gw-1-2", "method": "tools/call",
                "params": {"name": "flaky", "arguments": {"fail_times": 2}}})
        );
    }

    #[test]
    fn retried_success_returns_client_id() {
        let t0 = Instant::now();
        let mut core = core_waiting_for_retry(RETRY, t0);
        core.handle(Event::RetryDue { call: 1 }, t0 + ms(205));

        let response = json!({"jsonrpc": "2.0", "id": "gw-1-2",
            "result": {"content": [{"type": "text", "text": "recovered"}]}});
        let actions = core.handle(Event::FromServer(response.to_string()), t0 + ms(210));

        assert_eq!(
            to_client_json(&actions),
            [json!({"jsonrpc": "2.0", "id": 6,
                "result": {"content": [{"type": "text", "text": "recovered"}]}})]
        );
        assert_eq!(
            audits(&actions),
            [&AuditRecord {
                tool: "flaky".into(),
                arguments: Some(json!({"fail_times": 2})),
                outcome: Outcome::Ok,
                duration_ms: 210,
                attempts: 2,
                detail: None,
                findings: Vec::new(),
            }]
        );
    }

    #[test]
    fn gives_up_after_max_attempts() {
        let t0 = Instant::now();
        let mut core = core_waiting_for_retry(RETRY, t0);
        core.handle(Event::RetryDue { call: 1 }, t0);
        assert_eq!(
            core.handle(Event::FromServer(error_line(json!("gw-1-2"), "flaky")), t0),
            [Action::StartRetry {
                call: 1,
                after: ms(200)
            }]
        );
        let third = core.handle(Event::RetryDue { call: 1 }, t0);
        assert_eq!(to_server_json(&third)["id"], "gw-1-3");

        let actions = core.handle(Event::FromServer(error_line(json!("gw-1-3"), "flaky")), t0);
        assert_eq!(
            to_client_json(&actions),
            [json!({"jsonrpc": "2.0", "id": 6, "error": {"code": -32000, "message": "flaky"}})]
        );
        let records = audits(&actions);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].outcome, Outcome::RpcError);
        assert_eq!(records[0].attempts, 3);
        assert_eq!(records[0].detail.as_deref(), Some("flaky"));
        // The call is over.
        assert_eq!(core.handle(Event::RetryDue { call: 1 }, t0), []);
    }

    #[test]
    fn max_attempts_of_one_never_retries() {
        let mut core = core_with("[tools.flaky]\nretry = true\n[retry]\nmax_attempts = 1");
        let t0 = Instant::now();
        core.handle(Event::FromClient(call_line(6, "flaky", json!({}))), t0);
        let response = error_line(json!(6), "flaky");
        let actions = core.handle(Event::FromServer(response.clone()), t0);
        assert_eq!(actions[0], Action::ToClient(response));
        assert_eq!(audits(&actions)[0].attempts, 1);
    }

    #[test]
    fn tool_error_result_never_retries() {
        let mut core = core_with(RETRY);
        let t0 = Instant::now();
        core.handle(Event::FromClient(call_line(6, "flaky", json!({}))), t0);
        let response = r#"{"jsonrpc":"2.0","id":6,"result":{"content":[],"isError":true}}"#;
        let actions = core.handle(Event::FromServer(response.to_string()), t0);
        assert_eq!(actions[0], Action::ToClient(response.to_string()));
        assert_eq!(audits(&actions)[0].outcome, Outcome::ToolError);
        assert_eq!(audits(&actions)[0].attempts, 1);
    }

    #[test]
    fn unmarked_tool_never_retries() {
        let mut core = core_with(RETRY);
        let t0 = Instant::now();
        core.handle(Event::FromClient(call_line(6, "fail", json!({}))), t0);
        let response = error_line(json!(6), "boom");
        let actions = core.handle(Event::FromServer(response.clone()), t0);
        assert_eq!(actions[0], Action::ToClient(response));
        assert_eq!(audits(&actions)[0].outcome, Outcome::RpcError);
    }

    #[test]
    fn timeout_schedules_retry_when_enabled() {
        let mut core = core_with(RETRY_WITH_TIMEOUT);
        let t0 = Instant::now();
        core.handle(Event::FromClient(call_line(6, "flaky", json!({}))), t0);

        let actions = core.handle(
            Event::Timeout {
                call: 1,
                attempt: 1,
            },
            t0 + ms(50),
        );
        assert_eq!(actions.len(), 2);
        let cancel = to_server_json(&actions);
        assert_eq!(cancel["method"], "notifications/cancelled");
        assert_eq!(cancel["params"]["requestId"], 6);
        assert_eq!(
            actions[1],
            Action::StartRetry {
                call: 1,
                after: ms(200)
            }
        );
    }

    #[test]
    fn retry_after_timeout_starts_a_new_timer() {
        let mut core = core_with(RETRY_WITH_TIMEOUT);
        let t0 = Instant::now();
        core.handle(Event::FromClient(call_line(6, "flaky", json!({}))), t0);
        core.handle(
            Event::Timeout {
                call: 1,
                attempt: 1,
            },
            t0 + ms(50),
        );

        let actions = core.handle(Event::RetryDue { call: 1 }, t0 + ms(250));
        assert_eq!(actions.len(), 2);
        assert_eq!(to_server_json(&actions)["id"], "gw-1-2");
        assert_eq!(
            actions[1],
            Action::StartTimer {
                call: 1,
                attempt: 2,
                after: ms(50)
            }
        );
    }

    #[test]
    fn late_answer_to_a_timed_out_attempt_is_dropped_and_the_retry_goes_on() {
        let mut core = core_with(RETRY_WITH_TIMEOUT);
        let t0 = Instant::now();
        core.handle(Event::FromClient(call_line(6, "flaky", json!({}))), t0);
        core.handle(
            Event::Timeout {
                call: 1,
                attempt: 1,
            },
            t0 + ms(50),
        );

        let late = core.handle(
            Event::FromServer(text_result_line(6, "slow answer")),
            t0 + ms(60),
        );
        assert!(to_client_json(&late).is_empty());
        assert_eq!(audits(&late)[0].outcome, Outcome::LateResponse);

        let retry = core.handle(Event::RetryDue { call: 1 }, t0 + ms(250));
        assert_eq!(to_server_json(&retry)["id"], "gw-1-2");
    }

    #[test]
    fn final_timeout_replies_with_attempt_count() {
        let mut core = core_with(RETRY_WITH_TIMEOUT);
        let t0 = Instant::now();
        core.handle(Event::FromClient(call_line(6, "flaky", json!({}))), t0);
        core.handle(
            Event::Timeout {
                call: 1,
                attempt: 1,
            },
            t0 + ms(50),
        );
        core.handle(Event::RetryDue { call: 1 }, t0 + ms(250));
        core.handle(
            Event::Timeout {
                call: 1,
                attempt: 2,
            },
            t0 + ms(300),
        );
        core.handle(Event::RetryDue { call: 1 }, t0 + ms(500));

        let actions = core.handle(
            Event::Timeout {
                call: 1,
                attempt: 3,
            },
            t0 + ms(550),
        );
        assert_eq!(actions.len(), 3);
        assert_eq!(to_server_json(&actions)["params"]["requestId"], "gw-1-3");
        let replies = to_client_json(&actions);
        assert_eq!(replies[0]["id"], 6);
        assert_eq!(
            replies[0]["result"]["content"][0]["text"],
            "Tool \"flaky\" timed out after 50 ms"
        );
        let records = audits(&actions);
        assert_eq!(records[0].outcome, Outcome::Timeout);
        assert_eq!(records[0].attempts, 3);
        assert_eq!(records[0].duration_ms, 550);
    }

    #[test]
    fn timer_of_a_failed_attempt_is_ignored_while_waiting_for_retry() {
        let t0 = Instant::now();
        let mut core = core_waiting_for_retry(RETRY_WITH_TIMEOUT, t0);
        // Attempt 1 already failed with an error. Its timer fires afterwards.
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
        let retry = core.handle(Event::RetryDue { call: 1 }, t0 + ms(205));
        assert_eq!(to_server_json(&retry)["id"], "gw-1-2");
    }

    #[test]
    fn client_cancel_during_retry_rewrites_request_id() {
        let t0 = Instant::now();
        let mut core = core_waiting_for_retry(RETRY, t0);
        core.handle(Event::RetryDue { call: 1 }, t0 + ms(205));

        let actions = core.handle(Event::FromClient(cancel_line(6)), t0 + ms(210));
        assert_eq!(
            to_server_json(&actions),
            json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                "params": {"requestId": "gw-1-2", "reason": "user stopped"}})
        );
        let records = audits(&actions);
        assert_eq!(records[0].outcome, Outcome::Cancelled);
        assert_eq!(records[0].attempts, 2);

        // The answer to the cancelled attempt is not forwarded.
        let response = json!({"jsonrpc": "2.0", "id": "gw-1-2", "result": {"content": []}});
        let late = core.handle(Event::FromServer(response.to_string()), t0 + ms(220));
        assert!(to_client_json(&late).is_empty());
    }

    #[test]
    fn client_cancel_while_waiting_drops_the_retry() {
        let t0 = Instant::now();
        let mut core = core_waiting_for_retry(RETRY, t0);
        let cancel = cancel_line(6);

        let actions = core.handle(Event::FromClient(cancel.clone()), t0 + ms(100));
        assert_eq!(actions[0], Action::ToServer(cancel));
        let records = audits(&actions);
        assert_eq!(records[0].outcome, Outcome::Cancelled);
        assert_eq!(records[0].attempts, 1);

        assert_eq!(core.handle(Event::RetryDue { call: 1 }, t0 + ms(205)), []);
    }

    #[test]
    fn server_close_while_waiting_answers_the_call() {
        let t0 = Instant::now();
        let mut core = core_waiting_for_retry(RETRY, t0);
        let actions = core.handle(Event::ServerClosed, t0 + ms(100));
        assert_eq!(
            to_client_json(&actions),
            [json!({"jsonrpc": "2.0", "id": 6, "error": {
                "code": -32000, "message": "MCP server exited before it answered"}})]
        );
        assert_eq!(audits(&actions)[0].outcome, Outcome::ChildExited);
        assert_eq!(core.handle(Event::RetryDue { call: 1 }, t0 + ms(205)), []);
    }

    #[test]
    fn retry_due_for_unknown_call_is_ignored() {
        let mut core = core_with(RETRY);
        assert_eq!(core.handle(Event::RetryDue { call: 9 }, Instant::now()), []);
    }

    #[test]
    fn retry_due_for_a_call_in_flight_is_ignored() {
        let mut core = core_with(RETRY);
        let t0 = Instant::now();
        core.handle(Event::FromClient(call_line(6, "flaky", json!({}))), t0);
        assert_eq!(core.handle(Event::RetryDue { call: 1 }, t0), []);
    }

    // ---- Result cache ----

    const CACHE: &str = "[tools.counter]\ncache_ttl_ms = 60000";

    /// Runs one `counter` call through the core and returns the actions of the request.
    /// The server answers with `text` when the request reaches it.
    fn counter_call(
        core: &mut Core,
        id: i64,
        arguments: Value,
        text: &str,
        now: Instant,
    ) -> Vec<Action> {
        let actions = core.handle(Event::FromClient(call_line(id, "counter", arguments)), now);
        if sent_to_server(&actions) {
            core.handle(Event::FromServer(text_result_line(id, text)), now);
        }
        actions
    }

    #[test]
    fn second_identical_call_is_served_from_cache() {
        let mut core = core_with(CACHE);
        let t0 = Instant::now();
        let first = counter_call(&mut core, 1, json!({"a": 1, "b": 2}), "1", t0);
        assert!(sent_to_server(&first));

        // Same arguments in another order, and a new request id.
        let second = counter_call(&mut core, 2, json!({"b": 2, "a": 1}), "2", t0 + ms(500));
        assert!(!sent_to_server(&second));
        assert_eq!(
            to_client_json(&second),
            [json!({"jsonrpc": "2.0", "id": 2,
                "result": {"content": [{"type": "text", "text": "1"}]}})]
        );
        assert_eq!(
            audits(&second),
            [&AuditRecord {
                tool: "counter".into(),
                arguments: Some(json!({"a": 1, "b": 2})),
                outcome: Outcome::CacheHit,
                duration_ms: 0,
                attempts: 0,
                detail: None,
                findings: Vec::new(),
            }]
        );
    }

    #[test]
    fn cache_hit_leaves_nothing_pending() {
        let mut core = core_with(CACHE);
        let t0 = Instant::now();
        counter_call(&mut core, 1, json!({}), "1", t0);
        counter_call(&mut core, 2, json!({}), "2", t0);
        assert_eq!(core.handle(Event::ServerClosed, t0), []);
    }

    #[test]
    fn different_arguments_miss_the_cache() {
        let mut core = core_with(CACHE);
        let t0 = Instant::now();
        counter_call(&mut core, 1, json!({"x": 1}), "1", t0);
        let second = counter_call(&mut core, 2, json!({"x": 2}), "2", t0);
        assert!(sent_to_server(&second));
    }

    #[test]
    fn error_results_are_not_cached() {
        let mut core = core_with(CACHE);
        let t0 = Instant::now();

        core.handle(Event::FromClient(call_line(1, "counter", json!({}))), t0);
        let tool_error = r#"{"jsonrpc":"2.0","id":1,"result":{"content":[],"isError":true}}"#;
        core.handle(Event::FromServer(tool_error.to_string()), t0);
        let after_tool_error =
            core.handle(Event::FromClient(call_line(2, "counter", json!({}))), t0);
        assert!(sent_to_server(&after_tool_error));

        core.handle(Event::FromServer(error_line(json!(2), "boom")), t0);
        let after_rpc_error =
            core.handle(Event::FromClient(call_line(3, "counter", json!({}))), t0);
        assert!(sent_to_server(&after_rpc_error));
    }

    #[test]
    fn expired_entry_goes_to_server() {
        let mut core = core_with(CACHE);
        let t0 = Instant::now();
        counter_call(&mut core, 1, json!({}), "1", t0);
        let just_before = counter_call(&mut core, 2, json!({}), "2", t0 + ms(59_999));
        assert!(!sent_to_server(&just_before));
        let at_ttl = counter_call(&mut core, 3, json!({}), "3", t0 + ms(60_000));
        assert!(sent_to_server(&at_ttl));
    }

    #[test]
    fn tool_without_ttl_is_never_cached() {
        let mut core = core_with(CACHE);
        let t0 = Instant::now();
        core.handle(Event::FromClient(call_line(1, "echo", json!({}))), t0);
        core.handle(Event::FromServer(text_result_line(1, "a")), t0);
        let second = core.handle(Event::FromClient(call_line(2, "echo", json!({}))), t0);
        assert!(sent_to_server(&second));
    }

    #[test]
    fn policy_runs_before_the_cache() {
        let config = format!(
            "{CACHE}\n[[policy.argument_rules]]\ntool = \"counter\"\npath = \"x\"\npattern = \"^1$\""
        );
        let mut core = core_with(&config);
        let t0 = Instant::now();
        let denied = counter_call(&mut core, 1, json!({"x": 1}), "1", t0);
        assert_eq!(audits(&denied)[0].outcome, Outcome::Denied);
        let denied_again = counter_call(&mut core, 2, json!({"x": 1}), "2", t0);
        assert_eq!(audits(&denied_again)[0].outcome, Outcome::Denied);
    }

    #[test]
    fn retried_success_is_cached() {
        let config = "[tools.flaky]\nretry = true\ncache_ttl_ms = 60000";
        let mut core = core_with(config);
        let t0 = Instant::now();
        core.handle(Event::FromClient(call_line(6, "flaky", json!({}))), t0);
        core.handle(Event::FromServer(error_line(json!(6), "flaky")), t0);
        core.handle(Event::RetryDue { call: 1 }, t0);
        let response = json!({"jsonrpc": "2.0", "id": "gw-1-2",
            "result": {"content": [{"type": "text", "text": "recovered"}]}});
        core.handle(Event::FromServer(response.to_string()), t0);

        let second = core.handle(Event::FromClient(call_line(7, "flaky", json!({}))), t0);
        assert!(!sent_to_server(&second));
        assert_eq!(to_client_json(&second)[0]["id"], 7);
        assert_eq!(
            to_client_json(&second)[0]["result"]["content"][0]["text"],
            "recovered"
        );
    }

    #[test]
    fn client_close_and_shutdown_need_no_actions() {
        let mut core = core();
        let now = Instant::now();
        assert_eq!(core.handle(Event::ClientClosed, now), []);
        assert_eq!(core.handle(Event::Shutdown, now), []);
    }

    // ---- Scanning: the audit log ----

    /// Token-shaped, and put together at run time.
    fn token() -> String {
        format!("ghp_{}", "A".repeat(36))
    }

    const TOKEN_MARKER: &str = "[REDACTED:github_token]";

    fn found(place: Place, rule: &str, count: u32) -> FindingSummary {
        FindingSummary {
            place,
            rule: rule.to_string(),
            count,
        }
    }

    /// Runs one `echo` call that the server answers with "ok". Returns the
    /// actions of the request and the actions of the answer.
    fn echo_call(core: &mut Core, arguments: Value) -> (Vec<Action>, Vec<Action>) {
        let now = Instant::now();
        let request = core.handle(Event::FromClient(call_line(1, "echo", arguments)), now);
        let answer = core.handle(Event::FromServer(text_result_line(1, "ok")), now);
        (request, answer)
    }

    #[test]
    fn audit_hides_a_secret_in_arguments() {
        let mut core = core();
        let (request, answer) = echo_call(&mut core, json!({"text": token()}));
        let record = audits(&answer)[0];
        assert_eq!(record.arguments, Some(json!({"text": TOKEN_MARKER})));
        assert_eq!(
            record.findings,
            [found(Place::Arguments, "github_token", 1)]
        );
        // The audit scanner changes the log only. The server gets the call as it came.
        assert_eq!(
            to_server_json(&request)["params"]["arguments"]["text"],
            token()
        );
    }

    #[test]
    fn audit_hides_personal_data_by_default() {
        let mut core = core();
        let (_, answer) = echo_call(&mut core, json!({"to": "jane@example.com"}));
        let record = audits(&answer)[0];
        assert_eq!(record.arguments, Some(json!({"to": "[REDACTED:email]"})));
        assert_eq!(record.findings, [found(Place::Arguments, "email", 1)]);
    }

    #[test]
    fn findings_stay_when_arguments_are_not_logged() {
        let mut core = core_with("[audit]\nlog_arguments = false");
        let (_, answer) = echo_call(&mut core, json!({"text": token()}));
        let record = audits(&answer)[0];
        assert_eq!(record.arguments, None);
        assert_eq!(
            record.findings,
            [found(Place::Arguments, "github_token", 1)]
        );
    }

    #[test]
    fn empty_audit_groups_log_arguments_as_sent() {
        let mut core = core_with("[scan.audit]\ngroups = []");
        let (_, answer) = echo_call(&mut core, json!({"text": token()}));
        let record = audits(&answer)[0];
        assert_eq!(record.arguments, Some(json!({"text": token()})));
        assert!(record.findings.is_empty());
    }

    #[test]
    fn denied_record_has_findings() {
        let mut core = core_with("[policy]\ndeny = [\"echo\"]");
        let (request, _) = echo_call(&mut core, json!({"text": token()}));
        let record = audits(&request)[0];
        assert_eq!(record.outcome, Outcome::Denied);
        assert_eq!(record.arguments, Some(json!({"text": TOKEN_MARKER})));
        assert_eq!(
            record.findings,
            [found(Place::Arguments, "github_token", 1)]
        );
    }

    #[test]
    fn dropped_call_record_is_redacted() {
        let mut core = core();
        let line = json!({"jsonrpc": "2.0", "method": "tools/call",
            "params": {"name": "echo", "arguments": {"text": token()}}})
        .to_string();
        let actions = core.handle(Event::FromClient(line), Instant::now());
        let record = audits(&actions)[0];
        assert_eq!(record.outcome, Outcome::DroppedNoId);
        assert_eq!(record.arguments, Some(json!({"text": TOKEN_MARKER})));
        assert_eq!(
            record.findings,
            [found(Place::Arguments, "github_token", 1)]
        );
    }

    #[test]
    fn cache_hit_record_is_redacted() {
        let mut core = core_with(CACHE);
        let t0 = Instant::now();
        counter_call(&mut core, 1, json!({"key": token()}), "1", t0);
        let second = counter_call(&mut core, 2, json!({"key": token()}), "2", t0 + ms(500));
        let record = audits(&second)[0];
        assert_eq!(record.outcome, Outcome::CacheHit);
        assert_eq!(record.arguments, Some(json!({"key": TOKEN_MARKER})));
        assert_eq!(
            record.findings,
            [found(Place::Arguments, "github_token", 1)]
        );
    }

    #[test]
    fn records_of_calls_that_end_without_an_answer_are_redacted() {
        // A timeout, a client cancel, and a server exit each build their record
        // from the stored call.
        let t0 = Instant::now();
        let slow = |core: &mut Core| {
            core.handle(
                Event::FromClient(call_line(7, "slow", json!({"text": token()}))),
                t0,
            );
        };
        let mut core = core_with(SLOW_TIMEOUT);
        slow(&mut core);
        let timed_out = core.handle(
            Event::Timeout {
                call: 1,
                attempt: 1,
            },
            t0 + ms(50),
        );
        let mut core = core_with(SLOW_TIMEOUT);
        slow(&mut core);
        let cancelled = core.handle(Event::FromClient(cancel_line(7)), t0);
        let mut core = core_with(SLOW_TIMEOUT);
        slow(&mut core);
        let exited = core.handle(Event::ServerClosed, t0);

        for (actions, outcome) in [
            (timed_out, Outcome::Timeout),
            (cancelled, Outcome::Cancelled),
            (exited, Outcome::ChildExited),
        ] {
            let record = audits(&actions)[0];
            assert_eq!(record.outcome, outcome);
            assert_eq!(record.arguments, Some(json!({"text": TOKEN_MARKER})));
            assert_eq!(
                record.findings,
                [found(Place::Arguments, "github_token", 1)]
            );
        }
    }

    #[test]
    fn detail_is_redacted_but_the_client_gets_the_server_line() {
        let mut core = core();
        let now = Instant::now();
        core.handle(Event::FromClient(call_line(1, "fail", json!({}))), now);
        let server_line = error_line(json!(1), &format!("boom {}", token()));
        let actions = core.handle(Event::FromServer(server_line.clone()), now);
        assert_eq!(actions[0], Action::ToClient(server_line));
        let record = audits(&actions)[0];
        assert_eq!(record.outcome, Outcome::RpcError);
        assert_eq!(record.detail, Some(format!("boom {TOKEN_MARKER}")));
        // A finding in `detail` is not a finding in the arguments or the result.
        assert!(record.findings.is_empty());
    }

    #[test]
    fn new_fails_on_a_bad_scan_section() {
        let config = Config::from_toml("[scan]\ndisable = [\"nope\"]").unwrap();
        let error = Core::new(&config).err().expect("new must fail");
        assert!(format!("{error:#}").contains("nope"), "{error:#}");
    }

    // ---- Scanning: tool arguments ----

    const REDACT_ARGUMENTS: &str = "[scan.arguments]\naction = \"redact\"";
    const BLOCK_ARGUMENTS: &str = "[scan.arguments]\naction = \"block\"";

    #[test]
    fn arguments_pass_to_the_server_by_default() {
        let mut core = core();
        let (request, _) = echo_call(&mut core, json!({"text": token()}));
        assert_eq!(
            to_server_json(&request),
            serde_json::from_str::<Value>(&call_line(1, "echo", json!({"text": token()}))).unwrap()
        );
    }

    #[test]
    fn redact_sends_the_marker_to_the_server() {
        let mut core = core_with(REDACT_ARGUMENTS);
        let line = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "echo", "arguments": {"text": token(), "n": 5},
                "_meta": {"progressToken": "p1"}}})
        .to_string();
        let request = core.handle(Event::FromClient(line), Instant::now());
        // Only the secret changes. Every other member is as the client sent it.
        assert_eq!(
            to_server_json(&request),
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "echo", "arguments": {"text": TOKEN_MARKER, "n": 5},
                    "_meta": {"progressToken": "p1"}}})
        );
    }

    #[test]
    fn redact_leaves_clean_arguments_alone() {
        let mut core = core_with(REDACT_ARGUMENTS);
        let (request, answer) = echo_call(&mut core, json!({"text": "hi"}));
        assert_eq!(
            to_server_json(&request)["params"]["arguments"],
            json!({"text": "hi"})
        );
        assert!(audits(&answer)[0].findings.is_empty());
    }

    #[test]
    fn the_audit_record_of_a_redacted_call_reports_the_finding() {
        let mut core = core_with(REDACT_ARGUMENTS);
        let (_, answer) = echo_call(&mut core, json!({"text": token()}));
        let record = audits(&answer)[0];
        assert_eq!(record.outcome, Outcome::Ok);
        assert_eq!(record.arguments, Some(json!({"text": TOKEN_MARKER})));
        assert_eq!(
            record.findings,
            [found(Place::Arguments, "github_token", 1)]
        );
    }

    #[test]
    fn redacted_arguments_share_a_cache_entry() {
        let mut core = core_with(&format!("{REDACT_ARGUMENTS}\n{CACHE}"));
        let t0 = Instant::now();
        let other_token = format!("ghp_{}", "B".repeat(36));
        let first = counter_call(&mut core, 1, json!({"key": token()}), "1", t0);
        assert!(sent_to_server(&first));
        // The server sees the same marker for both tokens, so its answer is the same.
        let second = counter_call(&mut core, 2, json!({"key": other_token}), "2", t0 + ms(500));
        assert!(!sent_to_server(&second));
        assert_eq!(audits(&second)[0].outcome, Outcome::CacheHit);
    }

    #[test]
    fn a_retry_resends_the_redacted_arguments() {
        let mut core = core_with(&format!("{REDACT_ARGUMENTS}\n{RETRY}"));
        let t0 = Instant::now();
        let first = core.handle(
            Event::FromClient(call_line(6, "flaky", json!({"text": token()}))),
            t0,
        );
        assert_eq!(
            to_server_json(&first)["params"]["arguments"]["text"],
            TOKEN_MARKER
        );
        core.handle(Event::FromServer(error_line(json!(6), "boom")), t0);
        let retry = core.handle(Event::RetryDue { call: 1 }, t0 + ms(200));
        let resent = to_server_json(&retry);
        assert_eq!(resent["params"]["arguments"]["text"], TOKEN_MARKER);
        assert!(!resent.to_string().contains(&token()));
    }

    #[test]
    fn block_answers_with_a_tool_error() {
        let mut core = core_with(BLOCK_ARGUMENTS);
        let (request, _) = echo_call(&mut core, json!({"text": token()}));
        assert!(!sent_to_server(&request));
        let reason = "argument \"text\" of tool \"echo\" holds sensitive data (rule github_token)";
        assert_eq!(
            to_client_json(&request),
            [
                json!({"jsonrpc": "2.0", "id": 1, "result": {"isError": true,
                "content": [{"type": "text", "text": format!("Blocked by gateway scan: {reason}")}]}})
            ]
        );
        assert_eq!(
            audits(&request),
            [&AuditRecord {
                tool: "echo".into(),
                arguments: Some(json!({"text": TOKEN_MARKER})),
                outcome: Outcome::Denied,
                duration_ms: 0,
                attempts: 0,
                detail: Some(reason.to_string()),
                findings: vec![found(Place::Arguments, "github_token", 1)],
            }]
        );
    }

    #[test]
    fn block_leaves_nothing_pending() {
        let mut core = core_with(BLOCK_ARGUMENTS);
        let now = Instant::now();
        core.handle(
            Event::FromClient(call_line(1, "echo", json!({"text": token()}))),
            now,
        );
        assert!(core.handle(Event::ServerClosed, now).is_empty());
    }

    #[test]
    fn block_lets_clean_arguments_through() {
        let mut core = core_with(BLOCK_ARGUMENTS);
        let (request, _) = echo_call(&mut core, json!({"text": "hi"}));
        assert!(sent_to_server(&request));
    }

    #[test]
    fn policy_runs_before_the_scan() {
        let mut core = core_with(&format!("[policy]\ndeny = [\"echo\"]\n{BLOCK_ARGUMENTS}"));
        let (request, _) = echo_call(&mut core, json!({"text": token()}));
        let text = to_client_json(&request)[0]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(text.starts_with("Blocked by gateway policy:"), "{text}");
    }

    #[test]
    fn the_scan_runs_before_the_cache() {
        // A blocked call must not be answered from the cache either.
        let mut core = core_with(&format!("{BLOCK_ARGUMENTS}\n{CACHE}"));
        let t0 = Instant::now();
        let first = counter_call(&mut core, 1, json!({"key": token()}), "1", t0);
        let second = counter_call(&mut core, 2, json!({"key": token()}), "2", t0);
        for actions in [first, second] {
            assert!(!sent_to_server(&actions));
            assert_eq!(audits(&actions)[0].outcome, Outcome::Denied);
        }
    }

    #[test]
    fn block_ignores_groups_it_does_not_hold() {
        let mut core = core_with(BLOCK_ARGUMENTS);
        let (request, _) = echo_call(&mut core, json!({"to": "jane@example.com"}));
        assert!(sent_to_server(&request));
    }

    // ---- Scanning: tool results ----

    const BLOCK_RESULTS: &str = "[scan.results]\naction = \"block\"";

    fn result_line(id: Value, result: Value) -> String {
        json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string()
    }

    /// Runs one `echo` call that the server answers with this line. Returns the actions of the answer.
    fn answer_with(core: &mut Core, server_line: &str) -> Vec<Action> {
        let now = Instant::now();
        core.handle(Event::FromClient(call_line(1, "echo", json!({}))), now);
        core.handle(Event::FromServer(server_line.to_string()), now)
    }

    /// The single line that went to the client.
    fn to_client_line(actions: &[Action]) -> &str {
        let lines: Vec<&String> = actions
            .iter()
            .filter_map(|action| match action {
                Action::ToClient(line) => Some(line),
                _ => None,
            })
            .collect();
        assert_eq!(lines.len(), 1, "expected one ToClient in {actions:?}");
        lines[0]
    }

    #[test]
    fn clean_result_reaches_the_client_byte_for_byte() {
        let mut core = core();
        // Spacing and member order that the gateway's own serialization would not keep.
        let line =
            r#"{"result" : {"content":[{"text":"ok","type":"text"}]},  "id":1, "jsonrpc":"2.0"}"#;
        let actions = answer_with(&mut core, line);
        assert_eq!(to_client_line(&actions), line);
        assert!(audits(&actions)[0].findings.is_empty());
    }

    #[test]
    fn result_with_a_secret_gets_the_marker() {
        let mut core = core();
        let actions = answer_with(
            &mut core,
            &text_result_line(1, &format!("key: {}", token())),
        );
        assert_eq!(
            to_client_json(&actions),
            [json!({"jsonrpc": "2.0", "id": 1, "result": {"content":
                [{"type": "text", "text": format!("key: {TOKEN_MARKER}")}]}})]
        );
        let record = audits(&actions)[0];
        assert_eq!(record.outcome, Outcome::Ok);
        assert_eq!(record.detail, None);
        assert_eq!(record.findings, [found(Place::Result, "github_token", 1)]);
    }

    #[test]
    fn argument_findings_come_before_result_findings() {
        let mut core = core();
        let now = Instant::now();
        core.handle(
            Event::FromClient(call_line(1, "echo", json!({"to": "jane@example.com"}))),
            now,
        );
        let actions = core.handle(Event::FromServer(text_result_line(1, &token())), now);
        assert_eq!(
            audits(&actions)[0].findings,
            [
                found(Place::Arguments, "email", 1),
                found(Place::Result, "github_token", 1)
            ]
        );
    }

    #[test]
    fn tool_error_result_is_redacted_too() {
        let mut core = core();
        let line = result_line(
            json!(1),
            json!({"isError": true, "content": [{"type": "text", "text": token()}]}),
        );
        let actions = answer_with(&mut core, &line);
        let reply = &to_client_json(&actions)[0];
        assert_eq!(reply["result"]["isError"], true);
        assert_eq!(reply["result"]["content"][0]["text"], TOKEN_MARKER);
        assert_eq!(audits(&actions)[0].outcome, Outcome::ToolError);
    }

    #[test]
    fn redaction_keeps_numbers_digit_for_digit() {
        let mut core = core();
        let line = format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{{"content":[],"structuredContent":{{"n":1.50,"big":12345678901234567890123456789,"k":"{}"}}}}}}"#,
            token()
        );
        let actions = answer_with(&mut core, &line);
        let sent = to_client_line(&actions);
        assert!(sent.contains(TOKEN_MARKER), "sent: {sent}");
        assert!(sent.contains("1.50"), "sent: {sent}");
        assert!(
            sent.contains("12345678901234567890123456789"),
            "sent: {sent}"
        );
    }

    #[test]
    fn secret_inside_serialized_json_text_is_redacted() {
        let mut core = core();
        let inner = json!({"key": token(), "n": 1}).to_string();
        let actions = answer_with(&mut core, &text_result_line(1, &inner));
        let sent = to_client_line(&actions);
        assert!(!sent.contains(&token()), "sent: {sent}");
        let reply = &to_client_json(&actions)[0];
        // The inner document is still valid JSON, with the marker as the value.
        let text: Value =
            serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(text, json!({"key": TOKEN_MARKER, "n": 1}));
    }

    #[test]
    fn base64_payloads_pass_untouched() {
        let mut core = core();
        let line = result_line(
            json!(1),
            json!({"content": [{"type": "image", "data": token(), "mimeType": "image/png"},
                {"type": "resource", "resource": {"uri": "file:///a.bin", "blob": token()}}]}),
        );
        let actions = answer_with(&mut core, &line);
        assert_eq!(to_client_line(&actions), line);
        assert!(audits(&actions)[0].findings.is_empty());
    }

    #[test]
    fn structured_content_data_is_scanned() {
        let mut core = core();
        let line = result_line(
            json!(1),
            json!({"content": [], "structuredContent": {"data": token()}}),
        );
        let actions = answer_with(&mut core, &line);
        assert_eq!(
            to_client_json(&actions)[0]["result"]["structuredContent"]["data"],
            TOKEN_MARKER
        );
    }

    #[test]
    fn block_replaces_the_result() {
        let mut core = core_with(BLOCK_RESULTS);
        let actions = answer_with(&mut core, &text_result_line(1, &token()));
        let reason = "the tool result holds sensitive data (rules: github_token)";
        assert_eq!(
            to_client_json(&actions),
            [
                json!({"jsonrpc": "2.0", "id": 1, "result": {"isError": true,
                "content": [{"type": "text", "text": format!("Blocked by gateway scan: {reason}")}]}})
            ]
        );
        let record = audits(&actions)[0];
        assert_eq!(record.outcome, Outcome::ResultBlocked);
        assert_eq!(record.attempts, 1);
        assert_eq!(record.detail, Some(reason.to_string()));
        assert_eq!(record.findings, [found(Place::Result, "github_token", 1)]);
    }

    #[test]
    fn block_lets_a_clean_result_through() {
        let mut core = core_with(BLOCK_RESULTS);
        let line = text_result_line(1, "ok");
        let actions = answer_with(&mut core, &line);
        assert_eq!(to_client_line(&actions), line);
        assert_eq!(audits(&actions)[0].outcome, Outcome::Ok);
    }

    #[test]
    fn blocked_result_is_not_cached() {
        let mut core = core_with(&format!("{BLOCK_RESULTS}\n{CACHE}"));
        let t0 = Instant::now();
        let first = counter_call(&mut core, 1, json!({}), &token(), t0);
        assert!(sent_to_server(&first));
        let second = counter_call(&mut core, 2, json!({}), &token(), t0 + ms(500));
        assert!(sent_to_server(&second));
    }

    #[test]
    fn cache_serves_the_redacted_result() {
        let mut core = core_with(CACHE);
        let t0 = Instant::now();
        counter_call(&mut core, 1, json!({}), &token(), t0);
        let second = counter_call(&mut core, 2, json!({}), "unused", t0 + ms(500));
        assert!(!sent_to_server(&second));
        assert_eq!(
            to_client_json(&second),
            [json!({"jsonrpc": "2.0", "id": 2,
                "result": {"content": [{"type": "text", "text": TOKEN_MARKER}]}})]
        );
        let record = audits(&second)[0];
        assert_eq!(record.outcome, Outcome::CacheHit);
        assert!(record.findings.is_empty());
    }

    #[test]
    fn redacted_answer_to_a_retry_carries_the_client_id() {
        let t0 = Instant::now();
        let mut core = core_waiting_for_retry(RETRY, t0);
        core.handle(Event::RetryDue { call: 1 }, t0 + ms(200));
        let line = json!({"jsonrpc": "2.0", "id": "gw-1-2",
            "result": {"content": [{"type": "text", "text": token()}]}})
        .to_string();
        let actions = core.handle(Event::FromServer(line), t0 + ms(210));
        assert_eq!(
            to_client_json(&actions),
            [json!({"jsonrpc": "2.0", "id": 6,
                "result": {"content": [{"type": "text", "text": TOKEN_MARKER}]}})]
        );
        let record = audits(&actions)[0];
        assert_eq!(record.attempts, 2);
        assert_eq!(record.findings, [found(Place::Result, "github_token", 1)]);
    }

    #[test]
    fn blocked_answer_to_a_retry_carries_the_client_id() {
        let t0 = Instant::now();
        let mut core = core_waiting_for_retry(&format!("{RETRY}\n{BLOCK_RESULTS}"), t0);
        core.handle(Event::RetryDue { call: 1 }, t0 + ms(200));
        let line = json!({"jsonrpc": "2.0", "id": "gw-1-2",
            "result": {"content": [{"type": "text", "text": token()}]}})
        .to_string();
        let actions = core.handle(Event::FromServer(line), t0 + ms(210));
        let reply = &to_client_json(&actions)[0];
        assert_eq!(reply["id"], 6);
        assert_eq!(reply["result"]["isError"], true);
        assert_eq!(audits(&actions)[0].outcome, Outcome::ResultBlocked);
    }

    #[test]
    fn results_off_forwards_the_server_line() {
        let mut core = core_with("[scan.results]\naction = \"off\"");
        let line = text_result_line(1, &token());
        let actions = answer_with(&mut core, &line);
        assert_eq!(to_client_line(&actions), line);
        assert!(audits(&actions)[0].findings.is_empty());
    }

    #[test]
    fn rpc_error_is_not_scanned() {
        let mut core = core_with(BLOCK_RESULTS);
        let line = error_line(json!(1), &format!("boom {}", token()));
        let actions = answer_with(&mut core, &line);
        assert_eq!(to_client_line(&actions), line);
        assert_eq!(audits(&actions)[0].outcome, Outcome::RpcError);
    }

    #[test]
    fn untracked_responses_are_not_scanned() {
        let mut core = core_with(BLOCK_RESULTS);
        let now = Instant::now();
        let request = json!({"jsonrpc": "2.0", "id": 3, "method": "resources/read",
            "params": {"uri": "file:///a"}})
        .to_string();
        core.handle(Event::FromClient(request), now);
        let line = result_line(
            json!(3),
            json!({"contents": [{"uri": "file:///a", "text": token()}]}),
        );
        let actions = core.handle(Event::FromServer(line.clone()), now);
        assert_eq!(actions, [Action::ToClient(line)]);
    }

    // ---- Scanning: server lines that are not an answer the gateway can match ----

    fn warned(actions: &[Action]) -> bool {
        actions
            .iter()
            .any(|action| matches!(action, Action::Warn(_)))
    }

    /// A tool result that `serde_json` refuses: the text holds half of a
    /// surrogate pair, as a tool writes it when it cuts a text inside an emoji.
    /// JavaScript writes and reads such an escape, so a client may accept the line.
    fn result_line_with_a_lone_surrogate() -> String {
        format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{{"content":[{{"type":"text","text":"cut \ud83d key {}"}}]}}}}"#,
            token()
        )
    }

    #[test]
    fn unreadable_server_line_with_a_secret_is_redacted() {
        let mut core = core();
        let line = result_line_with_a_lone_surrogate();
        assert_eq!(Message::parse(line.clone()).kind, Kind::Other);
        let actions = answer_with(&mut core, &line);
        assert_eq!(
            to_client_line(&actions),
            line.replace(&token(), TOKEN_MARKER)
        );
        assert!(warned(&actions));
    }

    #[test]
    fn unreadable_server_line_with_a_secret_is_dropped_when_results_block() {
        let mut core = core_with(BLOCK_RESULTS);
        let actions = answer_with(&mut core, &result_line_with_a_lone_surrogate());
        assert!(to_client_json(&actions).is_empty());
        assert!(warned(&actions));
        // The warning names the rule, never the value.
        assert!(!format!("{actions:?}").contains(&token()));
    }

    #[test]
    fn unreadable_server_line_passes_when_results_are_off() {
        let mut core = core_with("[scan.results]\naction = \"off\"");
        let line = result_line_with_a_lone_surrogate();
        let actions = answer_with(&mut core, &line);
        assert_eq!(actions, [Action::ToClient(line)]);
    }

    #[test]
    fn a_result_nested_too_deep_to_read_is_still_scanned() {
        let mut core = core();
        let line = format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{{"structuredContent":{}"{}"{}}}}}"#,
            "[".repeat(200),
            token(),
            "]".repeat(200)
        );
        let actions = answer_with(&mut core, &line);
        assert_eq!(
            to_client_line(&actions),
            line.replace(&token(), TOKEN_MARKER)
        );
    }

    #[test]
    fn a_server_batch_with_a_secret_is_redacted() {
        let mut core = core();
        let batch = format!(
            r#"[{{"jsonrpc":"2.0","id":1,"result":{{"content":[{{"type":"text","text":"{}"}}]}}}}]"#,
            token()
        );
        let actions = core.handle(Event::FromServer(batch.clone()), Instant::now());
        assert_eq!(
            to_client_line(&actions),
            batch.replace(&token(), TOKEN_MARKER)
        );
    }

    #[test]
    fn a_result_under_an_unknown_id_is_scanned() {
        // The id is `1.0`, the request had `1`. The gateway does not match them. A client may.
        let line = format!(
            r#"{{"jsonrpc":"2.0","id":1.0,"result":{{"content":[{{"type":"text","text":"{}"}}]}}}}"#,
            token()
        );
        let mut core = core();
        let actions = answer_with(&mut core, &line);
        let sent = to_client_line(&actions);
        assert!(
            sent.contains(TOKEN_MARKER) && !sent.contains(&token()),
            "{sent}"
        );
        assert!(sent.contains(r#""id":1.0"#), "{sent}");
        assert!(warned(&actions));

        let mut core = core_with(BLOCK_RESULTS);
        let actions = answer_with(&mut core, &line);
        assert!(to_client_json(&actions).is_empty());
        assert!(warned(&actions));
    }

    #[test]
    fn a_second_answer_to_a_call_is_scanned() {
        let mut core = core();
        answer_with(&mut core, &text_result_line(1, "ok"));
        let again = core.handle(
            Event::FromServer(text_result_line(1, &token())),
            Instant::now(),
        );
        let sent = to_client_line(&again);
        assert!(
            sent.contains(TOKEN_MARKER) && !sent.contains(&token()),
            "{sent}"
        );
    }

    #[test]
    fn a_clean_result_under_an_unknown_id_passes_byte_for_byte() {
        let mut core = core();
        let line = r#"{"result" : {"ok":true},  "id":77, "jsonrpc":"2.0"}"#;
        let actions = core.handle(Event::FromServer(line.to_string()), Instant::now());
        assert_eq!(actions, [Action::ToClient(line.to_string())]);
    }
}
