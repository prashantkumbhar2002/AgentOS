//! The proxy core: events in, actions out.
//!
//! It sits between an MCP client and an MCP server (the child). It adds the
//! `run_code` tool and passes every other message through. The core does no
//! I/O and starts no thread. `runtime` does both.

use std::collections::{BTreeMap, HashMap};

use mcp_gateway::message::{
    INVALID_REQUEST, Id, Kind, Message, SERVER_EXITED, cancelled_notification, result_reply,
    rpc_error_reply, tool_error_reply,
};
use serde_json::{Value, json};

use crate::api::typescript_api;
use crate::config::SandboxConfig;
use crate::engine::{Interrupted, Outcome, RunReport, ToolAnswer, UNKNOWN_TOOL};
use crate::tools::{
    OWN_IDS, Pages, Step, Tool, ToolList, answer_value, is_own, server_message, unknown_tool,
};

/// Something that happened outside the core.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// A line from the client.
    FromClient(String),
    ClientClosed,
    /// A line from the server below.
    FromChild(String),
    ChildClosed,
    /// A script calls a tool.
    ToolCall {
        run: u64,
        name: String,
        args: Value,
    },
    /// The run stopped waiting for its tool call.
    ToolCallAbandoned {
        run: u64,
    },
    RunDone {
        run: u64,
        report: RunReport,
    },
}

/// Something the caller must do, in order.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    ToClient(String),
    ToChild(String),
    /// A line for stderr.
    Warn(String),
    StartRun {
        run: u64,
        code: String,
    },
    AnswerToolCall {
        run: u64,
        answer: ToolAnswer,
    },
    CancelRun {
        run: u64,
    },
    Log {
        run: u64,
        code: String,
        report: RunReport,
    },
}

/// Whether the sandbox offers its tool in this session.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Mode {
    /// The child's capabilities are not known yet.
    Starting,
    On,
    /// The child has no tools. Every message passes through.
    Off,
}

/// The sandbox's own `tools/list`, page by page.
struct Listing {
    /// The id of the page in flight.
    id: Id,
    pages: Pages,
}

/// A client's `tools/list` that the child has not answered yet.
struct ClientList {
    first_page: bool,
}

/// One `run_code` call.
struct Run {
    /// The client's request.
    request: Id,
    /// The client's line, for a session that turns out to have no tools.
    raw: String,
    code: String,
    active: bool,
    /// The tool call that waits for the child's answer.
    inner: Option<Id>,
    /// The run must end, and its request needs no reply any more.
    ended: bool,
}

/// The state of one session.
pub struct Proxy {
    tool_name: String,
    hide_others: bool,
    api_max_bytes: usize,
    mode: Mode,
    /// The client's `initialize` request, until the child answers it.
    initialize: Option<Id>,
    initialized: bool,
    next_id: u64,
    listing: Option<Listing>,
    /// The tools that a script can call: the last complete list.
    tools: ToolList,
    /// The sandbox's entry in the tool list. `None` while the list is not ready.
    entry: Option<Value>,
    client_lists: HashMap<Id, ClientList>,
    /// Pages from the child that wait for `entry`.
    held_pages: Vec<(ClientList, Message)>,
    /// Client listings that the sandbox answers itself, waiting for `entry`.
    waiting_lists: Vec<(Id, String)>,
    max_active: usize,
    last_run: u64,
    /// Waiting and active runs. The order of the numbers is the order of arrival.
    runs: BTreeMap<u64, Run>,
    child_closed: bool,
}

impl Proxy {
    pub fn new(config: &SandboxConfig) -> Proxy {
        Proxy {
            tool_name: config.tools.name.clone(),
            hide_others: config.tools.hide_others,
            api_max_bytes: config.tools.api_max_bytes,
            mode: Mode::Starting,
            initialize: None,
            initialized: false,
            next_id: 0,
            listing: None,
            tools: ToolList::default(),
            entry: None,
            client_lists: HashMap::new(),
            held_pages: Vec::new(),
            waiting_lists: Vec::new(),
            max_active: config.limits.max_concurrent_runs,
            last_run: 0,
            runs: BTreeMap::new(),
            child_closed: false,
        }
    }

    pub fn handle(&mut self, event: Event) -> Vec<Action> {
        let mut out = Vec::new();
        match event {
            Event::FromClient(line) => self.on_client(Message::parse(line), &mut out),
            Event::FromChild(line) => self.on_child(server_message(line), &mut out),
            Event::ClientClosed => self.client_closed(&mut out),
            Event::ChildClosed => self.child_closed(&mut out),
            Event::ToolCall { run, name, args } => self.tool_call(run, &name, &args, &mut out),
            Event::ToolCallAbandoned { run } => {
                self.cancel_inner(run, &mut out);
            }
            Event::RunDone { run, report } => self.run_done(run, report, &mut out),
        }
        out
    }

    // ---- Client ----

    fn on_client(&mut self, message: Message, out: &mut Vec<Action>) {
        match &message.kind {
            Kind::Request { id, .. } if is_own(id) => {
                let text = format!("request ids that start with \"{OWN_IDS}\" are reserved");
                out.push(Action::ToClient(rpc_error_reply(
                    Some(id),
                    INVALID_REQUEST,
                    &text,
                )));
                return;
            }
            Kind::Request { id, method } if self.mode != Mode::Off => match method.as_str() {
                "initialize" => self.initialize = Some(id.clone()),
                "tools/list" => return self.client_list(id.clone(), message, out),
                "tools/call" => {
                    if let Some((name, arguments)) = message.tool_call()
                        && name == self.tool_name
                    {
                        return self.run_code(id.clone(), &arguments, message.raw, out);
                    }
                }
                _ => {}
            },
            Kind::Notification { method } if method == "notifications/cancelled" => {
                let id = message.value.pointer("/params/requestId");
                if let Some(id) = id.and_then(Id::from_value)
                    && self.client_cancel(&id, out)
                {
                    return;
                }
            }
            Kind::Notification { method } if method == "notifications/initialized" => {
                out.push(Action::ToChild(message.raw));
                self.initialized = true;
                if self.mode == Mode::On && !self.has_listed() {
                    self.start_listing(out);
                }
                return;
            }
            _ => {}
        }
        out.push(Action::ToChild(message.raw));
    }

    fn client_list(&mut self, id: Id, message: Message, out: &mut Vec<Action>) {
        self.list_without_handshake(out);
        if !self.hide_others {
            let first_page = message
                .value
                .pointer("/params/cursor")
                .is_none_or(Value::is_null);
            self.client_lists.insert(id, ClientList { first_page });
            out.push(Action::ToChild(message.raw));
            return;
        }
        match &self.entry {
            Some(entry) => out.push(only_entry(&id, entry)),
            None => self.waiting_lists.push((id, message.raw)),
        }
    }

    // ---- Child ----

    fn on_child(&mut self, message: Message, out: &mut Vec<Action>) {
        match &message.kind {
            Kind::Response { id } if is_own(id) => {
                let id = id.clone();
                return self.own_answer(&id, &message, out);
            }
            Kind::Response { id } if self.initialize.as_ref() == Some(id) => {
                self.initialize = None;
                let result = message.value.get("result").cloned();
                out.push(Action::ToClient(message.raw));
                if let Some(result) = result {
                    self.server_initialized(&result, out);
                }
                return;
            }
            Kind::Response { id } => {
                if let Some(list) = self.client_lists.remove(id) {
                    match &self.entry {
                        Some(entry) => out.push(self.page(entry, &list, message)),
                        // The sandbox has no tool to add in this session.
                        None if self.mode == Mode::Off => out.push(Action::ToClient(message.raw)),
                        None => self.held_pages.push((list, message)),
                    }
                    return;
                }
            }
            Kind::Notification { method } if method == "notifications/tools/list_changed" => {
                out.push(Action::ToClient(message.raw));
                if self.has_listed() {
                    self.start_listing(out);
                }
                return;
            }
            _ => {}
        }
        out.push(Action::ToClient(message.raw));
    }

    /// The child answered `initialize`: now its capabilities are known.
    fn server_initialized(&mut self, result: &Value, out: &mut Vec<Action>) {
        let tools = result.pointer("/capabilities/tools");
        if tools.is_some_and(|tools| !tools.is_null()) {
            self.mode = Mode::On;
            if self.initialized && !self.has_listed() {
                self.start_listing(out);
            }
            return;
        }
        self.mode = Mode::Off;
        out.push(Action::Warn(format!(
            "the server has no tools, so {} is not offered",
            self.tool_name
        )));
        for (_, raw) in self.waiting_lists.drain(..) {
            out.push(Action::ToChild(raw));
        }
        for (_, page) in self.held_pages.drain(..) {
            out.push(Action::ToClient(page.raw));
        }
        for (_, run) in std::mem::take(&mut self.runs) {
            out.push(Action::ToChild(run.raw));
        }
    }

    // ---- The sandbox's own listing ----

    fn has_listed(&self) -> bool {
        self.listing.is_some() || self.entry.is_some()
    }

    /// A client that sends no `initialize` still gets the tool: the first
    /// message that needs the list starts the listing.
    fn list_without_handshake(&mut self, out: &mut Vec<Action>) {
        if self.initialize.is_none() && !self.has_listed() {
            self.mode = Mode::On;
            self.start_listing(out);
        }
    }

    /// Starts from the first page. A listing in flight is forgotten.
    fn start_listing(&mut self, out: &mut Vec<Action>) {
        self.entry = None;
        let id = self.own_id();
        out.push(Action::ToChild(list_request(&id, None)));
        self.listing = Some(Listing {
            id,
            pages: Pages::default(),
        });
    }

    fn own_id(&mut self) -> Id {
        self.next_id += 1;
        Id::Str(format!("{OWN_IDS}{}", self.next_id))
    }

    /// An answer to a request of the sandbox. It never goes to the client.
    fn own_answer(&mut self, id: &Id, message: &Message, out: &mut Vec<Action>) {
        if self
            .listing
            .as_ref()
            .is_some_and(|listing| listing.id == *id)
        {
            return self.own_page(message, out);
        }
        let waiting = self
            .runs
            .iter_mut()
            .find(|(_, run)| run.inner.as_ref() == Some(id));
        // Anything else is late: nobody waits for it.
        if let Some((number, run)) = waiting {
            run.inner = None;
            out.push(Action::AnswerToolCall {
                run: *number,
                answer: Ok(answer_value(&message.value)),
            });
        }
    }

    fn own_page(&mut self, message: &Message, out: &mut Vec<Action>) {
        let Some(mut listing) = self.listing.take() else {
            return;
        };
        let warning = match listing.pages.add(&message.value) {
            Step::Next(cursor) => {
                listing.id = self.own_id();
                out.push(Action::ToChild(list_request(&listing.id, Some(&cursor))));
                self.listing = Some(listing);
                return;
            }
            Step::Done => None,
            Step::Endless => {
                Some("the server's tool list does not end, so scripts have only its first pages")
            }
            Step::Unusable => {
                listing.pages.tools.clear();
                Some("the server gave no usable tool list, so scripts have no tools")
            }
        };
        out.extend(warning.map(|text| Action::Warn(text.to_string())));
        self.finish_listing(listing.pages.tools, out);
    }

    /// The list is complete: builds the entry and releases what waited for it.
    fn finish_listing(&mut self, mut tools: Vec<Tool>, out: &mut Vec<Action>) {
        let count = tools.len();
        tools.retain(|tool| tool.name != self.tool_name);
        if tools.len() < count {
            out.push(Action::Warn(format!(
                "the server has its own tool named {0}, which is hidden; tools.name in the config renames the sandbox's tool",
                self.tool_name
            )));
        }
        self.tools = ToolList::new(tools);
        let api = typescript_api(&self.tools, self.api_max_bytes);
        if api.shortened {
            out.push(Action::Warn(format!(
                "the typed API is larger than api_max_bytes ({}), so each tool has its short form",
                self.api_max_bytes
            )));
        }
        let entry = json!({
            "name": self.tool_name,
            "description": format!("{INSTRUCTIONS}\n```ts\n{}```", api.text),
            "inputSchema": {
                "type": "object",
                "properties": {"code": {"type": "string"}},
                "required": ["code"],
                "additionalProperties": false,
            },
        });

        for (id, _) in self.waiting_lists.drain(..) {
            out.push(only_entry(&id, &entry));
        }
        for (list, message) in std::mem::take(&mut self.held_pages) {
            out.push(self.page(&entry, &list, message));
        }
        self.entry = Some(entry);
        self.start_runs(out);
    }

    /// One page of the child's list, as the client gets it.
    ///
    /// The child's own tool with the sandbox's name is removed. The first page
    /// gets the sandbox's entry. A page with no change keeps its exact bytes.
    fn page(&self, entry: &Value, list: &ClientList, message: Message) -> Action {
        let Message { raw, mut value, .. } = message;
        let Some(tools) = value
            .pointer_mut("/result/tools")
            .and_then(Value::as_array_mut)
        else {
            return Action::ToClient(raw);
        };
        let count = tools.len();
        tools.retain(|tool| tool.get("name").and_then(Value::as_str) != Some(&self.tool_name));
        if tools.len() == count && !list.first_page {
            return Action::ToClient(raw);
        }
        if list.first_page {
            tools.insert(0, entry.clone());
        }
        Action::ToClient(value.to_string())
    }
}

impl Proxy {
    // ---- Runs ----

    /// A client calls the sandbox's tool.
    fn run_code(&mut self, request: Id, arguments: &Value, raw: String, out: &mut Vec<Action>) {
        let members = arguments.as_object();
        let code = members
            .filter(|members| members.len() == 1)
            .and_then(|members| members.get("code"))
            .and_then(Value::as_str);
        let Some(code) = code else {
            let text = format!("{} takes one argument: code, a string", self.tool_name);
            out.push(Action::ToClient(tool_error_reply(&request, &text)));
            return;
        };
        self.list_without_handshake(out);
        self.last_run += 1;
        let run = Run {
            request,
            raw,
            code: code.to_string(),
            active: false,
            inner: None,
            ended: false,
        };
        self.runs.insert(self.last_run, run);
        self.start_runs(out);
    }

    /// Starts waiting runs, oldest first, while there is a free slot.
    fn start_runs(&mut self, out: &mut Vec<Action>) {
        if self.entry.is_none() || self.child_closed {
            return;
        }
        let active = self.runs.values().filter(|run| run.active).count();
        let free = self.max_active.saturating_sub(active);
        for (number, run) in self
            .runs
            .iter_mut()
            .filter(|(_, run)| !run.active)
            .take(free)
        {
            run.active = true;
            out.push(Action::StartRun {
                run: *number,
                code: run.code.clone(),
            });
        }
    }

    fn tool_call(&mut self, number: u64, name: &str, args: &Value, out: &mut Vec<Action>) {
        let mut answer = |answer| {
            out.push(Action::AnswerToolCall {
                run: number,
                answer,
            });
        };
        // The run was told to end while this call was on its way here.
        if self.runs.get(&number).is_none_or(|run| run.ended) {
            return answer(Err(Interrupted::Cancelled));
        }
        // The list never holds the sandbox's own tool.
        if !self.tools.contains(name) {
            return answer(Ok(Err(unknown_tool(name))));
        }
        let id = self.own_id();
        out.push(Action::ToChild(
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {"name": name, "arguments": args},
            })
            .to_string(),
        ));
        if let Some(run) = self.runs.get_mut(&number) {
            run.inner = Some(id);
        }
    }

    /// Cancels the tool call in flight at the child. `false` when there is none.
    fn cancel_inner(&mut self, number: u64, out: &mut Vec<Action>) -> bool {
        let inner = self.runs.get_mut(&number).and_then(|run| run.inner.take());
        let Some(id) = inner else {
            return false;
        };
        if !self.child_closed {
            out.push(Action::ToChild(cancelled_notification(
                &id,
                "the run ended",
            )));
        }
        true
    }

    /// Ends an active run. Its request gets no reply from `run_done`.
    fn end_run(&mut self, number: u64, out: &mut Vec<Action>) {
        out.push(Action::CancelRun { run: number });
        if self.cancel_inner(number, out) {
            out.push(Action::AnswerToolCall {
                run: number,
                answer: Err(Interrupted::Cancelled),
            });
        }
        if let Some(run) = self.runs.get_mut(&number) {
            run.ended = true;
        }
    }

    /// The client cancels a request. `false` when the request is not one of the sandbox's.
    fn client_cancel(&mut self, request: &Id, out: &mut Vec<Action>) -> bool {
        if let Some(at) = self.waiting_lists.iter().position(|(id, _)| id == request) {
            self.waiting_lists.remove(at);
            return true;
        }
        let found = self
            .runs
            .iter()
            .find(|(_, run)| run.request == *request && !run.ended)
            .map(|(number, run)| (*number, run.active));
        match found {
            Some((number, true)) => self.end_run(number, out),
            Some((number, false)) => {
                self.runs.remove(&number);
            }
            None => return false,
        }
        true
    }

    fn run_done(&mut self, number: u64, mut report: RunReport, out: &mut Vec<Action>) {
        // A script thread can end while its call is on its way to the child.
        self.cancel_inner(number, out);
        let Some(run) = self.runs.remove(&number) else {
            return;
        };
        if !run.ended {
            out.push(Action::ToClient(run_reply(&run.request, &report)));
        }
        // Any other name is text of the script, which can hold tool data.
        for call in &mut report.tool_calls {
            if !self.tools.contains(&call.tool) {
                call.tool = UNKNOWN_TOOL.to_string();
            }
        }
        out.push(Action::Log {
            run: number,
            code: run.code,
            report,
        });
        self.start_runs(out);
    }

    // ---- The end of the session ----

    /// Drops the waiting runs and ends the active ones. Returns the requests without a reply.
    fn end_all_runs(&mut self, out: &mut Vec<Action>) -> Vec<Id> {
        let mut open = Vec::new();
        for (number, run) in std::mem::take(&mut self.runs) {
            if !run.ended {
                open.push(run.request.clone());
            }
            if run.active {
                self.runs.insert(number, run);
            }
        }
        let active: Vec<u64> = self.runs.keys().copied().collect();
        for number in active {
            self.end_run(number, out);
        }
        open
    }

    fn client_closed(&mut self, out: &mut Vec<Action>) {
        self.end_all_runs(out);
    }

    fn child_closed(&mut self, out: &mut Vec<Action>) {
        self.child_closed = true;
        let mut open = self.end_all_runs(out);
        open.extend(self.waiting_lists.drain(..).map(|(id, _)| id));
        for (_, page) in self.held_pages.drain(..) {
            open.extend(page.value.get("id").and_then(Id::from_value));
        }
        for id in open {
            out.push(Action::ToClient(rpc_error_reply(
                Some(&id),
                SERVER_EXITED,
                "the server process ended",
            )));
        }
    }
}

/// The answer to a `run_code` request.
fn run_reply(request: &Id, report: &RunReport) -> String {
    let text = match (report.outcome, &report.value, &report.error) {
        (Outcome::Ok, Some(value), _) => value.clone(),
        (Outcome::ScriptError, _, Some(error)) => error.to_string(),
        (Outcome::Ok | Outcome::ScriptError | Outcome::InternalError, _, _) => {
            "The sandbox failed to run the script.".to_string()
        }
        (stopped, _, _) => format!("The run stopped: {}.", stopped.code()),
    };
    let mut content = vec![json!({"type": "text", "text": text})];
    if !report.console.is_empty() {
        let console = format!("console:\n{}", report.console);
        content.push(json!({"type": "text", "text": console}));
    }
    let mut result = json!({"content": content});
    if report.outcome != Outcome::Ok {
        result["isError"] = json!(true);
    }
    result_reply(request, &result)
}

/// The fixed part of the tool description. The typed API follows it.
const INSTRUCTIONS: &str = "\
Runs JavaScript in a sandbox and returns the result. Use it to call several tools in one step, \
or to filter and combine their results.

- The code is the body of an async function. `return` gives the result, which must be JSON data.
- Call a tool with `await tools.name(args)`. Calls run one at a time.
- A failed call throws a `ToolError` with `kind` and `message`.
- `console.log` output comes back with the result.
- There is no `import`, `require`, `fetch`, or `setTimeout`, and no file or network access.

The tools:
";

pub(crate) fn list_request(id: &Id, cursor: Option<&str>) -> String {
    let params = match cursor {
        Some(cursor) => json!({"cursor": cursor}),
        None => json!({}),
    };
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/list", "params": params}).to_string()
}

/// A tool list that holds the sandbox's entry only.
fn only_entry(id: &Id, entry: &Value) -> Action {
    Action::ToClient(result_reply(id, &json!({"tools": [entry]})))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::engine::{CallOutcome, FailureKind, ScriptError, ToolCallRecord, ToolFailure};

    // ---- Helpers ----

    fn proxy() -> Proxy {
        proxy_with("")
    }

    fn proxy_with(toml: &str) -> Proxy {
        Proxy::new(&SandboxConfig::from_toml(toml).unwrap())
    }

    fn client(proxy: &mut Proxy, line: impl ToString) -> Vec<Action> {
        proxy.handle(Event::FromClient(line.to_string()))
    }

    fn child(proxy: &mut Proxy, line: impl ToString) -> Vec<Action> {
        proxy.handle(Event::FromChild(line.to_string()))
    }

    /// Plays the handshake. Returns the actions after `notifications/initialized`.
    fn handshake(proxy: &mut Proxy, capabilities: Value) -> Vec<Action> {
        let request = json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{}}).to_string();
        assert_eq!(client(proxy, &request), [Action::ToChild(request)]);
        let answer =
            json!({"jsonrpc":"2.0","id":0,"result":{"capabilities":capabilities}}).to_string();
        let mut actions = child(proxy, &answer);
        assert_eq!(actions.remove(0), Action::ToClient(answer));
        let done = json!({"jsonrpc":"2.0","method":"notifications/initialized"}).to_string();
        let after = client(proxy, &done);
        assert_eq!(after[0], Action::ToChild(done));
        actions.extend(after.into_iter().skip(1));
        actions
    }

    /// The handshake with a tools capability. The own listing is in flight after it.
    fn initialize(proxy: &mut Proxy) {
        let actions = handshake(proxy, json!({"tools": {}}));
        assert_eq!(actions, [Action::ToChild(own_list(1, None))]);
    }

    /// The sandbox's own `tools/list` request.
    fn own_list(n: u64, cursor: Option<&str>) -> String {
        let params = match cursor {
            Some(cursor) => json!({"cursor": cursor}),
            None => json!({}),
        };
        json!({"jsonrpc":"2.0","id":format!("mcp-sandbox:{n}"),"method":"tools/list","params":params})
            .to_string()
    }

    fn listed(name: &str) -> Value {
        json!({"name": name, "description": format!("Does {name}."), "inputSchema": {"type": "object"}})
    }

    fn list_answer(id: impl Into<Value>, names: &[&str]) -> String {
        let tools: Vec<Value> = names.iter().map(|name| listed(name)).collect();
        json!({"jsonrpc":"2.0","id":id.into(),"result":{"tools":tools}}).to_string()
    }

    /// A session whose list holds these tools.
    fn ready(toml: &str, names: &[&str]) -> Proxy {
        let mut proxy = proxy_with(toml);
        initialize(&mut proxy);
        let actions = child(&mut proxy, list_answer("mcp-sandbox:1", names));
        assert_eq!(actions, []);
        proxy
    }

    fn client_list(id: u64) -> String {
        json!({"jsonrpc":"2.0","id":id,"method":"tools/list"}).to_string()
    }

    /// The names in the one `tools/list` answer among these actions.
    fn names_to_client(actions: &[Action]) -> Vec<String> {
        listing_to_client(actions)
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_string())
            .collect()
    }

    fn listing_to_client(actions: &[Action]) -> Vec<Value> {
        match actions {
            [Action::ToClient(line)] => {
                serde_json::from_str::<Value>(line).unwrap()["result"]["tools"]
                    .as_array()
                    .unwrap()
                    .clone()
            }
            other => panic!("expected one answer: {other:?}"),
        }
    }

    fn is_warning(action: &Action) -> bool {
        matches!(action, Action::Warn(_))
    }

    // ---- Pass-through ----

    #[test]
    fn passes_other_messages_both_ways_byte_for_byte() {
        let mut proxy = ready("", &["echo"]);
        for line in [
            r#"{"jsonrpc": "2.0",  "id": 7, "method": "resources/read", "params": {"uri": "x"}}"#,
            r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"echo","arguments":{"n":1.00}}}"#,
            r#"{ "id":"a", "result":{}, "jsonrpc":"2.0" }"#,
            r#"{"method":"notifications/progress","jsonrpc":"2.0"}"#,
            r#"[{"jsonrpc":"2.0","id":9,"method":"ping"}]"#,
            "not json at all",
            "",
        ] {
            assert_eq!(
                client(&mut proxy, line),
                [Action::ToChild(line.to_string())]
            );
            assert_eq!(
                child(&mut proxy, line),
                [Action::ToClient(line.to_string())]
            );
        }
    }

    #[test]
    fn refuses_a_client_id_in_the_sandbox_namespace() {
        let mut proxy = ready("", &["echo"]);
        let actions = client(
            &mut proxy,
            json!({"jsonrpc":"2.0","id":"mcp-sandbox:9","method":"ping"}),
        );
        let [Action::ToClient(line)] = actions.as_slice() else {
            panic!("{actions:?}");
        };
        let answer: Value = serde_json::from_str(line).unwrap();
        assert_eq!(answer["id"], "mcp-sandbox:9");
        assert_eq!(answer["error"]["code"], -32600);
    }

    // ---- The own listing ----

    #[test]
    fn lists_tools_after_initialized() {
        let mut proxy = proxy();
        let actions = handshake(&mut proxy, json!({"tools": {"listChanged": true}}));
        assert_eq!(actions, [Action::ToChild(own_list(1, None))]);
    }

    #[test]
    fn the_own_listing_answer_does_not_reach_the_client() {
        let mut proxy = proxy();
        initialize(&mut proxy);
        assert_eq!(
            child(&mut proxy, list_answer("mcp-sandbox:1", &["echo"])),
            []
        );
        // A second answer to the same id does not either.
        assert_eq!(
            child(&mut proxy, list_answer("mcp-sandbox:1", &["echo"])),
            []
        );
    }

    #[test]
    fn follows_the_cursor_across_pages() {
        let mut proxy = proxy_with("[tools]\nhide_others = true");
        initialize(&mut proxy);
        let page = |id: &str, name: &str, next: &str| json!({"jsonrpc":"2.0","id":id,"result":{"tools":[listed(name)],"nextCursor":next}});
        assert_eq!(
            child(&mut proxy, page("mcp-sandbox:1", "one", "p2")),
            [Action::ToChild(own_list(2, Some("p2")))]
        );
        assert_eq!(
            child(&mut proxy, page("mcp-sandbox:2", "two", "p3")),
            [Action::ToChild(own_list(3, Some("p3")))]
        );
        assert_eq!(
            child(&mut proxy, list_answer("mcp-sandbox:3", &["three"])),
            []
        );
        let tools = listing_to_client(&client(&mut proxy, client_list(5)));
        let text = tools[0]["description"].as_str().unwrap();
        for name in ["one", "two", "three"] {
            assert!(text.contains(&format!("  {name}(args")), "{text}");
        }
    }

    #[test]
    fn a_cursor_that_repeats_ends_the_listing() {
        let mut proxy = proxy_with("[tools]\nhide_others = true");
        initialize(&mut proxy);
        let page = |id: &str| json!({"jsonrpc":"2.0","id":id,"result":{"tools":[listed("one")],"nextCursor":"same"}});
        assert_eq!(
            child(&mut proxy, page("mcp-sandbox:1")),
            [Action::ToChild(own_list(2, Some("same")))]
        );
        let actions = child(&mut proxy, page("mcp-sandbox:2"));
        assert_eq!(actions.len(), 1, "{actions:?}");
        assert!(is_warning(&actions[0]));
        assert_eq!(
            names_to_client(&client(&mut proxy, client_list(5))),
            ["run_code"]
        );
    }

    #[test]
    fn an_error_to_the_own_listing_gives_an_empty_list() {
        for answer in [
            json!({"jsonrpc":"2.0","id":"mcp-sandbox:1","error":{"code":-32000,"message":"boom"}}),
            json!({"jsonrpc":"2.0","id":"mcp-sandbox:1","result":{"tools":"odd"}}),
            json!({"jsonrpc":"2.0","id":"mcp-sandbox:1","result":{}}),
        ] {
            let mut proxy = proxy_with("[tools]\nhide_others = true");
            initialize(&mut proxy);
            let actions = child(&mut proxy, &answer);
            assert_eq!(actions.len(), 1, "{actions:?}");
            assert!(is_warning(&actions[0]));
            let tools = listing_to_client(&client(&mut proxy, client_list(5)));
            assert_eq!(tools.len(), 1);
            let text = tools[0]["description"].as_str().unwrap();
            assert!(text.contains("declare const tools: {\n};"), "{text}");
        }
    }

    #[test]
    fn relists_after_a_list_change() {
        let mut proxy = ready("", &["echo"]);
        let changed =
            json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"}).to_string();
        assert_eq!(
            child(&mut proxy, &changed),
            [
                Action::ToClient(changed.clone()),
                Action::ToChild(own_list(2, None))
            ]
        );
        // The list is not ready: a client listing waits for the new one.
        client(&mut proxy, client_list(5));
        assert_eq!(child(&mut proxy, list_answer(5, &["fresh"])), []);
        // A second change replaces the listing in flight.
        child(&mut proxy, &changed);
        assert_eq!(
            child(&mut proxy, list_answer("mcp-sandbox:2", &["stale"])),
            []
        );
        let actions = child(&mut proxy, list_answer("mcp-sandbox:3", &["fresh"]));
        let tools = listing_to_client(&actions);
        let text = tools[0]["description"].as_str().unwrap();
        assert!(
            text.contains("fresh(args") && !text.contains("stale("),
            "{text}"
        );
    }

    #[test]
    fn a_client_that_skips_the_handshake_still_gets_run_code() {
        let mut proxy = proxy();
        let list = client_list(5);
        let actions = client(&mut proxy, &list);
        assert_eq!(
            actions,
            [Action::ToChild(own_list(1, None)), Action::ToChild(list)]
        );
        child(&mut proxy, list_answer("mcp-sandbox:1", &["echo"]));
        let actions = child(&mut proxy, list_answer(5, &["echo"]));
        assert_eq!(names_to_client(&actions), ["run_code", "echo"]);
    }

    // ---- The client's listing ----

    #[test]
    fn adds_run_code_to_the_first_page_only() {
        let mut proxy = ready("", &["echo", "more"]);
        let list = client_list(5);
        assert_eq!(client(&mut proxy, &list), [Action::ToChild(list)]);
        let actions = child(&mut proxy, list_answer(5, &["echo"]));
        assert_eq!(names_to_client(&actions), ["run_code", "echo"]);
        let entry = &listing_to_client(&actions)[0];
        assert_eq!(
            entry["inputSchema"],
            json!({
                "type": "object",
                "properties": {"code": {"type": "string"}},
                "required": ["code"],
                "additionalProperties": false
            })
        );

        client(
            &mut proxy,
            json!({"jsonrpc":"2.0","id":6,"method":"tools/list","params":{"cursor":"p2"}}),
        );
        let actions = child(&mut proxy, list_answer(6, &["more"]));
        assert_eq!(names_to_client(&actions), ["more"]);
    }

    #[test]
    fn a_page_with_nothing_to_change_passes_byte_for_byte() {
        let mut proxy = ready("", &["echo"]);
        client(
            &mut proxy,
            json!({"jsonrpc":"2.0","id":6,"method":"tools/list","params":{"cursor":"p2"}}),
        );
        let page =
            r#"{"jsonrpc": "2.0", "result": {"tools": [ {"name":"z", "x": 1.0} ]}, "id": 6}"#;
        assert_eq!(
            child(&mut proxy, page),
            [Action::ToClient(page.to_string())]
        );

        // An error answer has no list to change.
        client(&mut proxy, client_list(7));
        let error = r#"{"jsonrpc": "2.0", "id": 7, "error": {"code": 1, "message": "no"}}"#;
        assert_eq!(
            child(&mut proxy, error),
            [Action::ToClient(error.to_string())]
        );
    }

    #[test]
    fn hides_a_tool_with_the_sandbox_name_and_warns() {
        let mut proxy = proxy();
        initialize(&mut proxy);
        let actions = child(
            &mut proxy,
            list_answer("mcp-sandbox:1", &["run_code", "echo"]),
        );
        assert_eq!(actions.len(), 1, "{actions:?}");
        assert!(is_warning(&actions[0]));

        client(&mut proxy, client_list(5));
        let actions = child(&mut proxy, list_answer(5, &["run_code", "echo"]));
        assert_eq!(names_to_client(&actions), ["run_code", "echo"]);
        let own = &listing_to_client(&actions)[0];
        let text = own["description"].as_str().unwrap();
        assert!(text.contains("declare const tools"), "{text}");
        assert!(!text.contains("run_code("), "{text}");

        // On a later page too.
        client(
            &mut proxy,
            json!({"jsonrpc":"2.0","id":6,"method":"tools/list","params":{"cursor":"p2"}}),
        );
        let actions = child(&mut proxy, list_answer(6, &["run_code", "more"]));
        assert_eq!(names_to_client(&actions), ["more"]);
    }

    #[test]
    fn hide_others_answers_without_the_child() {
        let mut proxy = proxy_with("[tools]\nhide_others = true");
        initialize(&mut proxy);
        // Not ready yet: the client waits, and the child sees nothing.
        assert_eq!(client(&mut proxy, client_list(5)), []);
        let actions = child(&mut proxy, list_answer("mcp-sandbox:1", &["echo"]));
        assert_eq!(names_to_client(&actions), ["run_code"]);
        let actions = client(&mut proxy, client_list(6));
        assert_eq!(names_to_client(&actions), ["run_code"]);
    }

    #[test]
    fn holds_a_client_listing_until_the_list_is_ready() {
        let mut proxy = proxy();
        initialize(&mut proxy);
        client(&mut proxy, client_list(5));
        assert_eq!(child(&mut proxy, list_answer(5, &["echo"])), []);
        let actions = child(&mut proxy, list_answer("mcp-sandbox:1", &["echo"]));
        assert_eq!(names_to_client(&actions), ["run_code", "echo"]);
    }

    #[test]
    fn the_description_holds_the_typed_api() {
        let mut proxy = proxy_with("[tools]\nhide_others = true");
        initialize(&mut proxy);
        child(
            &mut proxy,
            json!({"jsonrpc":"2.0","id":"mcp-sandbox:1","result":{"tools":[{
                "name": "add",
                "description": "Adds.",
                "inputSchema": {"type":"object","properties":{"a":{"type":"number"}},"required":["a"]}
            }]}}),
        );
        let tools = listing_to_client(&client(&mut proxy, client_list(5)));
        let text = tools[0]["description"].as_str().unwrap();
        assert!(
            text.contains("  /** Adds. */\n  add(args: { a: number }): Promise<unknown>;\n"),
            "{text}"
        );
        for part in [
            "async function",
            "`return`",
            "await tools.name(args)",
            "ToolError",
            "`kind`",
            "`message`",
            "one at a time",
            "`import`",
            "`require`",
            "`fetch`",
            "`setTimeout`",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
    }

    #[test]
    fn a_large_api_is_shortened_with_a_warning() {
        let mut proxy = proxy_with("[tools]\nhide_others = true\napi_max_bytes = 40");
        initialize(&mut proxy);
        let actions = child(&mut proxy, list_answer("mcp-sandbox:1", &["echo"]));
        assert_eq!(actions.len(), 1, "{actions:?}");
        assert!(is_warning(&actions[0]));
        let tools = listing_to_client(&client(&mut proxy, client_list(5)));
        let text = tools[0]["description"].as_str().unwrap();
        assert!(
            text.contains("/** Does echo. */ echo(args: object)"),
            "{text}"
        );
    }

    #[test]
    fn the_tool_name_comes_from_the_config() {
        let mut proxy = ready("[tools]\nname = \"execute\"", &["run_code"]);
        client(&mut proxy, client_list(5));
        let actions = child(&mut proxy, list_answer(5, &["run_code"]));
        assert_eq!(names_to_client(&actions), ["execute", "run_code"]);
    }

    // ---- A server without tools ----

    #[test]
    fn stays_off_without_a_tools_capability() {
        for toml in ["", "[tools]\nhide_others = true"] {
            let mut proxy = proxy_with(toml);
            let actions = handshake(&mut proxy, json!({"resources": {}}));
            assert_eq!(actions.len(), 1, "{actions:?}");
            assert!(is_warning(&actions[0]));

            let list = client_list(5);
            assert_eq!(client(&mut proxy, &list), [Action::ToChild(list)]);
            let answer = list_answer(5, &["echo"]);
            assert_eq!(child(&mut proxy, &answer), [Action::ToClient(answer)]);
            let call = json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"run_code","arguments":{"code":"1"}}}).to_string();
            assert_eq!(client(&mut proxy, &call), [Action::ToChild(call)]);
            let changed =
                json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"}).to_string();
            assert_eq!(child(&mut proxy, &changed), [Action::ToClient(changed)]);
        }
    }

    // ---- Runs ----

    fn call(id: u64, arguments: Value) -> String {
        json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"run_code","arguments":arguments}})
            .to_string()
    }

    fn start(run: u64, code: &str) -> Action {
        Action::StartRun {
            run,
            code: code.to_string(),
        }
    }

    /// A session with one tool, `echo`, and these runs started from the client ids 10, 11, ...
    fn running(count: u64) -> Proxy {
        let mut proxy = ready("", &["echo"]);
        for run in 1..=count {
            let actions = client(&mut proxy, call(9 + run, json!({"code": "return 1;"})));
            assert_eq!(actions, [start(run, "return 1;")]);
        }
        proxy
    }

    fn tool_call(proxy: &mut Proxy, run: u64, name: &str) -> Vec<Action> {
        proxy.handle(Event::ToolCall {
            run,
            name: name.to_string(),
            args: json!({"run": run}),
        })
    }

    /// The own `tools/call` request for `echo` in a run.
    fn inner_call(n: u64, run: u64) -> Action {
        Action::ToChild(
            json!({"jsonrpc":"2.0","id":format!("mcp-sandbox:{n}"),"method":"tools/call",
                "params":{"name":"echo","arguments":{"run":run}}})
            .to_string(),
        )
    }

    fn inner_answer(n: u64, text: &str) -> Value {
        json!({"jsonrpc":"2.0","id":format!("mcp-sandbox:{n}"),"result":{"content":[{"type":"text","text":text}]}})
    }

    fn answered(run: u64, answer: ToolAnswer) -> Action {
        Action::AnswerToolCall { run, answer }
    }

    fn failure(kind: FailureKind, message: &str) -> ToolAnswer {
        Ok(Err(ToolFailure {
            kind,
            message: message.to_string(),
        }))
    }

    fn report(outcome: Outcome) -> RunReport {
        RunReport {
            outcome,
            value: (outcome == Outcome::Ok).then(|| "{\"a\":1}".to_string()),
            console: String::new(),
            error: None,
            duration: Duration::from_millis(5),
            compute: Duration::from_millis(1),
            tool_calls: Vec::new(),
        }
    }

    fn done(proxy: &mut Proxy, run: u64, report: &RunReport) -> Vec<Action> {
        proxy.handle(Event::RunDone {
            run,
            report: report.clone(),
        })
    }

    fn logged(run: u64, code: &str, report: &RunReport) -> Action {
        Action::Log {
            run,
            code: code.to_string(),
            report: report.clone(),
        }
    }

    fn cancel(proxy: &mut Proxy, id: u64) -> Vec<Action> {
        client(
            proxy,
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":id}}),
        )
    }

    /// The `requestId` of a cancel notification to the child.
    fn cancelled_at_child(action: &Action) -> String {
        let Action::ToChild(line) = action else {
            panic!("{action:?}");
        };
        let value: Value = serde_json::from_str(line).unwrap();
        assert_eq!(value["method"], "notifications/cancelled");
        value["params"]["requestId"].as_str().unwrap().to_string()
    }

    /// The JSON-RPC answer in the one action that goes to the client.
    fn reply(actions: &[Action]) -> Value {
        let lines: Vec<&String> = actions
            .iter()
            .filter_map(|action| match action {
                Action::ToClient(line) => Some(line),
                _ => None,
            })
            .collect();
        let [line] = lines.as_slice() else {
            panic!("expected one answer: {actions:?}");
        };
        serde_json::from_str(line).unwrap()
    }

    fn texts(reply: &Value) -> Vec<&str> {
        reply["result"]["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["text"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn a_run_starts_for_a_valid_call() {
        let mut proxy = ready("", &["echo"]);
        let actions = client(&mut proxy, call(10, json!({"code": "return 1;"})));
        assert_eq!(actions, [start(1, "return 1;")]);
    }

    #[test]
    fn a_call_with_bad_arguments_is_a_tool_error_and_starts_nothing() {
        let mut proxy = ready("", &["echo"]);
        let missing =
            json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"run_code"}})
                .to_string();
        for line in [
            call(10, json!({})),
            call(10, json!({"code": 5})),
            call(10, json!({"code": "return 1;", "language": "js"})),
            call(10, json!("return 1;")),
            missing,
        ] {
            let actions = client(&mut proxy, &line);
            assert_eq!(actions.len(), 1, "{actions:?}");
            let reply = reply(&actions);
            assert_eq!(reply["id"], 10);
            assert_eq!(reply["result"]["isError"], true, "{line}");
        }
        // The next good call is run 1.
        let actions = client(&mut proxy, call(11, json!({"code": "x"})));
        assert_eq!(actions, [start(1, "x")]);
    }

    #[test]
    fn runs_wait_for_the_tool_list() {
        let mut proxy = proxy();
        initialize(&mut proxy);
        assert_eq!(client(&mut proxy, call(10, json!({"code": "a"}))), []);
        assert_eq!(client(&mut proxy, call(11, json!({"code": "b"}))), []);
        assert_eq!(
            child(&mut proxy, list_answer("mcp-sandbox:1", &["echo"])),
            [start(1, "a"), start(2, "b")]
        );
    }

    #[test]
    fn a_waiting_call_passes_on_when_the_server_has_no_tools() {
        let mut proxy = proxy();
        let init = json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{}});
        client(&mut proxy, init);
        let line = call(10, json!({"code": "a"}));
        assert_eq!(client(&mut proxy, &line), []);
        let actions = child(
            &mut proxy,
            json!({"jsonrpc":"2.0","id":0,"result":{"capabilities":{}}}),
        );
        assert_eq!(actions.last(), Some(&Action::ToChild(line)));
    }

    #[test]
    fn runs_past_the_concurrency_limit_wait_in_order() {
        let mut proxy = ready("[limits]\nmax_concurrent_runs = 2", &["echo"]);
        for (id, code) in [(10, "a"), (11, "b")] {
            assert_eq!(client(&mut proxy, call(id, json!({"code": code}))).len(), 1);
        }
        assert_eq!(client(&mut proxy, call(12, json!({"code": "c"}))), []);
        assert_eq!(client(&mut proxy, call(13, json!({"code": "d"}))), []);
        let actions = done(&mut proxy, 2, &report(Outcome::Ok));
        assert_eq!(actions.last(), Some(&start(3, "c")));
        let actions = done(&mut proxy, 1, &report(Outcome::Ok));
        assert_eq!(actions.last(), Some(&start(4, "d")));
    }

    #[test]
    fn a_finished_run_frees_a_slot_for_a_waiting_one() {
        let mut proxy = ready("[limits]\nmax_concurrent_runs = 1", &["echo"]);
        client(&mut proxy, call(10, json!({"code": "a"})));
        assert_eq!(client(&mut proxy, call(11, json!({"code": "b"}))), []);
        // A cancelled run holds its slot until its thread ends.
        assert_eq!(cancel(&mut proxy, 10), [Action::CancelRun { run: 1 }]);
        let cancelled = report(Outcome::Cancelled);
        assert_eq!(
            done(&mut proxy, 1, &cancelled),
            [logged(1, "a", &cancelled), start(2, "b")]
        );
    }

    #[test]
    fn an_inner_call_goes_to_the_child_with_a_sandbox_id() {
        let mut proxy = running(1);
        assert_eq!(tool_call(&mut proxy, 1, "echo"), [inner_call(2, 1)]);
    }

    #[test]
    fn an_inner_answer_goes_to_the_run_and_not_to_the_client() {
        let mut proxy = running(1);
        tool_call(&mut proxy, 1, "echo");
        assert_eq!(
            child(&mut proxy, inner_answer(2, "hi")),
            [answered(1, Ok(Ok(json!("hi"))))]
        );
    }

    #[test]
    fn an_inner_tool_error_and_rpc_error_are_failures() {
        let mut proxy = running(1);
        tool_call(&mut proxy, 1, "echo");
        let tool_error = json!({"jsonrpc":"2.0","id":"mcp-sandbox:2","result":{"isError":true,"content":[{"type":"text","text":"bad input"}]}});
        assert_eq!(
            child(&mut proxy, tool_error),
            [answered(1, failure(FailureKind::ToolError, "bad input"))]
        );
        tool_call(&mut proxy, 1, "echo");
        let rpc_error =
            json!({"jsonrpc":"2.0","id":"mcp-sandbox:3","error":{"code":-32000,"message":"boom"}});
        assert_eq!(
            child(&mut proxy, rpc_error),
            [answered(1, failure(FailureKind::RpcError, "boom"))]
        );
    }

    #[test]
    fn a_call_to_an_unlisted_tool_sends_nothing() {
        let mut proxy = running(1);
        assert_eq!(
            tool_call(&mut proxy, 1, "nope"),
            [answered(
                1,
                failure(FailureKind::UnknownTool, "no tool named \"nope\"")
            )]
        );
    }

    #[test]
    fn a_script_cannot_call_run_code() {
        // Also not when the child lists a tool with that name.
        let mut proxy = proxy();
        initialize(&mut proxy);
        child(&mut proxy, list_answer("mcp-sandbox:1", &["run_code"]));
        client(&mut proxy, call(10, json!({"code": "x"})));
        assert_eq!(
            tool_call(&mut proxy, 1, "run_code"),
            [answered(
                1,
                failure(FailureKind::UnknownTool, "no tool named \"run_code\"")
            )]
        );
    }

    #[test]
    fn inner_answers_reach_the_right_run() {
        let mut proxy = running(2);
        assert_eq!(tool_call(&mut proxy, 1, "echo"), [inner_call(2, 1)]);
        assert_eq!(tool_call(&mut proxy, 2, "echo"), [inner_call(3, 2)]);
        assert_eq!(
            child(&mut proxy, inner_answer(3, "two")),
            [answered(2, Ok(Ok(json!("two"))))]
        );
        assert_eq!(
            child(&mut proxy, inner_answer(2, "one")),
            [answered(1, Ok(Ok(json!("one"))))]
        );
    }

    #[test]
    fn an_abandoned_call_is_cancelled_at_the_child() {
        let mut proxy = running(1);
        tool_call(&mut proxy, 1, "echo");
        let actions = proxy.handle(Event::ToolCallAbandoned { run: 1 });
        assert_eq!(actions.len(), 1);
        assert_eq!(cancelled_at_child(&actions[0]), "mcp-sandbox:2");
        // Nothing is in flight any more.
        assert_eq!(proxy.handle(Event::ToolCallAbandoned { run: 1 }), []);
    }

    #[test]
    fn a_late_inner_answer_is_dropped() {
        let mut proxy = running(1);
        tool_call(&mut proxy, 1, "echo");
        proxy.handle(Event::ToolCallAbandoned { run: 1 });
        assert_eq!(child(&mut proxy, inner_answer(2, "late")), []);
        assert_eq!(child(&mut proxy, inner_answer(99, "never asked")), []);
    }

    #[test]
    fn a_client_cancel_stops_the_run_and_its_inner_call() {
        let mut proxy = running(1);
        tool_call(&mut proxy, 1, "echo");
        let actions = cancel(&mut proxy, 10);
        assert_eq!(actions.len(), 3, "{actions:?}");
        assert_eq!(actions[0], Action::CancelRun { run: 1 });
        assert_eq!(cancelled_at_child(&actions[1]), "mcp-sandbox:2");
        assert_eq!(actions[2], answered(1, Err(Interrupted::Cancelled)));
        assert_eq!(child(&mut proxy, inner_answer(2, "late")), []);
        // A call that was on its way when the cancel came sends nothing.
        assert_eq!(
            tool_call(&mut proxy, 1, "echo"),
            [answered(1, Err(Interrupted::Cancelled))]
        );
    }

    #[test]
    fn a_client_cancel_of_a_waiting_run_removes_it() {
        let mut proxy = proxy();
        initialize(&mut proxy);
        client(&mut proxy, call(10, json!({"code": "a"})));
        client(&mut proxy, call(11, json!({"code": "b"})));
        assert_eq!(cancel(&mut proxy, 10), []);
        assert_eq!(
            child(&mut proxy, list_answer("mcp-sandbox:1", &["echo"])),
            [start(2, "b")]
        );
    }

    #[test]
    fn a_cancel_for_another_request_passes_through() {
        let mut proxy = running(1);
        let line = r#"{"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 77}}"#;
        assert_eq!(
            client(&mut proxy, line),
            [Action::ToChild(line.to_string())]
        );
        // The id "10" is not the id 10.
        let line = r#"{"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": "10"}}"#;
        assert_eq!(
            client(&mut proxy, line),
            [Action::ToChild(line.to_string())]
        );
    }

    #[test]
    fn a_cancelled_run_gets_no_reply_but_a_log_record() {
        let mut proxy = running(1);
        cancel(&mut proxy, 10);
        let report = report(Outcome::Cancelled);
        assert_eq!(
            done(&mut proxy, 1, &report),
            [logged(1, "return 1;", &report)]
        );
    }

    #[test]
    fn the_reply_holds_the_value_and_the_console() {
        let mut proxy = running(2);
        let mut ok = report(Outcome::Ok);
        let actions = done(&mut proxy, 1, &ok);
        assert!(actions.contains(&logged(1, "return 1;", &ok)));
        let answer = reply(&actions);
        assert_eq!(answer["id"], 10);
        assert_eq!(texts(&answer), ["{\"a\":1}"]);
        assert_ne!(answer["result"]["isError"], true);

        ok.console = "one\ntwo\n".to_string();
        let answer = reply(&done(&mut proxy, 2, &ok));
        assert_eq!(texts(&answer), ["{\"a\":1}", "console:\none\ntwo\n"]);
    }

    #[test]
    fn the_reply_for_a_script_error_names_it_and_its_position() {
        let mut proxy = running(2);
        let mut failed = report(Outcome::ScriptError);
        failed.console = "before\n".to_string();
        failed.error = Some(ScriptError {
            name: "TypeError".to_string(),
            message: "boom".to_string(),
            line: Some(3),
            column: Some(7),
        });
        let answer = reply(&done(&mut proxy, 1, &failed));
        assert_eq!(answer["result"]["isError"], true);
        assert_eq!(
            texts(&answer),
            ["TypeError: boom (line 3, column 7)", "console:\nbefore\n"]
        );

        failed.console.clear();
        failed.error = Some(ScriptError {
            name: "NeverSettled".to_string(),
            message: "waits".to_string(),
            line: None,
            column: None,
        });
        let answer = reply(&done(&mut proxy, 2, &failed));
        assert_eq!(texts(&answer), ["NeverSettled: waits"]);
    }

    #[test]
    fn the_reply_for_a_limit_names_the_limit() {
        let mut proxy = running(4);
        let mut limit = report(Outcome::LimitCompute);
        limit.console = "x\n".to_string();
        let answer = reply(&done(&mut proxy, 1, &limit));
        assert_eq!(answer["result"]["isError"], true);
        assert_eq!(
            texts(&answer),
            ["The run stopped: limit_compute.", "console:\nx\n"]
        );
        let answer = reply(&done(&mut proxy, 2, &report(Outcome::LimitMemory)));
        assert_eq!(texts(&answer), ["The run stopped: limit_memory."]);
        let answer = reply(&done(&mut proxy, 3, &report(Outcome::InternalError)));
        assert_eq!(answer["result"]["isError"], true);
        assert_eq!(texts(&answer), ["The sandbox failed to run the script."]);
    }

    #[test]
    fn child_exit_ends_runs_and_answers_open_calls() {
        let mut proxy = ready("[limits]\nmax_concurrent_runs = 1", &["echo"]);
        client(&mut proxy, call(10, json!({"code": "a"})));
        client(&mut proxy, call(11, json!({"code": "b"})));
        tool_call(&mut proxy, 1, "echo");
        let actions = proxy.handle(Event::ChildClosed);
        assert!(
            actions.contains(&Action::CancelRun { run: 1 }),
            "{actions:?}"
        );
        assert!(
            actions.contains(&answered(1, Err(Interrupted::Cancelled))),
            "{actions:?}"
        );
        let mut errors: Vec<(u64, i64)> = actions
            .iter()
            .filter_map(|action| match action {
                Action::ToClient(line) => {
                    let value: Value = serde_json::from_str(line).unwrap();
                    Some((
                        value["id"].as_u64().unwrap(),
                        value["error"]["code"].as_i64().unwrap(),
                    ))
                }
                _ => None,
            })
            .collect();
        errors.sort();
        assert_eq!(errors, [(10, -32000), (11, -32000)]);
        // Nothing goes to a child that is gone, and nothing starts.
        assert!(!actions.iter().any(|a| matches!(a, Action::ToChild(_))));
        let report = report(Outcome::Cancelled);
        assert_eq!(done(&mut proxy, 1, &report), [logged(1, "a", &report)]);
    }

    #[test]
    fn child_exit_answers_a_listing_that_waits() {
        for toml in ["", "[tools]\nhide_others = true"] {
            let mut proxy = proxy_with(toml);
            initialize(&mut proxy);
            client(&mut proxy, client_list(5));
            if toml.is_empty() {
                child(&mut proxy, list_answer(5, &["echo"]));
            }
            let answer = reply(&proxy.handle(Event::ChildClosed));
            assert_eq!(answer["id"], 5);
            assert_eq!(answer["error"]["code"], -32000);
        }
    }

    #[test]
    fn a_client_that_leaves_ends_its_runs() {
        let mut proxy = ready("[limits]\nmax_concurrent_runs = 1", &["echo"]);
        client(&mut proxy, call(10, json!({"code": "a"})));
        client(&mut proxy, call(11, json!({"code": "b"})));
        tool_call(&mut proxy, 1, "echo");
        let actions = proxy.handle(Event::ClientClosed);
        assert_eq!(actions[0], Action::CancelRun { run: 1 });
        assert!(actions.contains(&answered(1, Err(Interrupted::Cancelled))));
        // The waiting run does not start, and nobody gets a reply.
        let report = report(Outcome::Cancelled);
        assert_eq!(done(&mut proxy, 1, &report), [logged(1, "a", &report)]);
    }

    // ---- Answers that cannot be parsed ----

    /// JSON that is valid, but nested deeper than the parser goes.
    fn deep() -> String {
        format!("{}1{}", "[".repeat(200), "]".repeat(200))
    }

    #[test]
    fn an_inner_answer_nested_too_deep_fails_the_call() {
        let mut proxy = running(1);
        tool_call(&mut proxy, 1, "echo");
        let line = format!(
            r#"{{"jsonrpc":"2.0","id":"mcp-sandbox:2","result":{{"structuredContent":{{"v":{}}}}}}}"#,
            deep()
        );
        let actions = child(&mut proxy, line);
        let [
            Action::AnswerToolCall {
                run: 1,
                answer: Ok(Err(failure)),
            },
        ] = actions.as_slice()
        else {
            panic!("{actions:?}");
        };
        assert_eq!(failure.kind, FailureKind::RpcError);
    }

    #[test]
    fn a_listing_nested_too_deep_gives_an_empty_list() {
        let mut proxy = proxy();
        initialize(&mut proxy);
        let line = format!(
            r#"{{"result":{{"tools":[{{"name":"a","inputSchema":{}}}]}},"id":"mcp-sandbox:1"}}"#,
            deep()
        );
        let actions = child(&mut proxy, line);
        assert_eq!(actions.len(), 1, "{actions:?}");
        assert!(is_warning(&actions[0]));
    }

    #[test]
    fn a_deep_answer_to_the_client_passes_byte_for_byte() {
        let mut proxy = ready("", &["echo"]);
        let line = format!(r#"{{"jsonrpc":"2.0","id":7,"result":{}}}"#, deep());
        assert_eq!(child(&mut proxy, &line), [Action::ToClient(line)]);
    }

    #[test]
    fn the_log_names_only_tools_of_the_list() {
        // A call that was cancelled on its way was never checked against the list.
        let mut proxy = running(1);
        let mut report = report(Outcome::Cancelled);
        report.tool_calls = ["echo", "text from a tool"]
            .map(|tool| ToolCallRecord {
                tool: tool.to_string(),
                outcome: CallOutcome::Cancelled,
                duration: Duration::ZERO,
            })
            .to_vec();
        let actions = done(&mut proxy, 1, &report);
        let Some(Action::Log { report, .. }) = actions.last() else {
            panic!("{actions:?}");
        };
        let names: Vec<_> = report.tool_calls.iter().map(|call| &call.tool).collect();
        assert_eq!(names, ["echo", "(unknown)"]);
    }
}
