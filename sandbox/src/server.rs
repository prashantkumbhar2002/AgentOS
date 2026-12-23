//! The proxy core: events in, actions out.
//!
//! It sits between an MCP client and an MCP server (the child). It adds the
//! `run_code` tool and passes every other message through. The core does no
//! I/O and starts no thread. `runtime` does both.

use std::collections::{HashMap, HashSet};

use mcp_gateway::message::{INVALID_REQUEST, Id, Kind, Message, result_reply, rpc_error_reply};
use serde_json::{Value, json};

use crate::api::typescript_api;
use crate::config::SandboxConfig;
use crate::engine::{RunReport, ToolAnswer};
use crate::tools::{Tool, ToolList};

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

/// Ids of the requests that the sandbox itself sends to the child.
const OWN_IDS: &str = "mcp-sandbox:";

/// A child that never ends its list must not fill the memory.
const MAX_PAGES: usize = 1000;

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
    tools: Vec<Tool>,
    cursors: HashSet<String>,
}

/// A client's `tools/list` that the child has not answered yet.
struct ClientList {
    first_page: bool,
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
        }
    }

    pub fn handle(&mut self, event: Event) -> Vec<Action> {
        let mut out = Vec::new();
        match event {
            Event::FromClient(line) => self.on_client(Message::parse(line), &mut out),
            Event::FromChild(line) => self.on_child(Message::parse(line), &mut out),
            Event::ClientClosed
            | Event::ChildClosed
            | Event::ToolCall { .. }
            | Event::ToolCallAbandoned { .. }
            | Event::RunDone { .. } => {}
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
                _ => {}
            },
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
            tools: Vec::new(),
            cursors: HashSet::new(),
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
            self.own_page(message, out);
        }
        // Anything else is late: nobody waits for it.
    }

    fn own_page(&mut self, message: &Message, out: &mut Vec<Action>) {
        let Some(mut listing) = self.listing.take() else {
            return;
        };
        let Some(page) = message
            .value
            .pointer("/result/tools")
            .and_then(Value::as_array)
        else {
            out.push(Action::Warn(
                "the server gave no usable tool list, so scripts have no tools".to_string(),
            ));
            return self.finish_listing(Vec::new(), out);
        };
        listing
            .tools
            .extend(page.iter().filter_map(Tool::from_listing));

        let next = message.value.pointer("/result/nextCursor");
        let Some(next) = next.and_then(Value::as_str) else {
            return self.finish_listing(listing.tools, out);
        };
        let new = listing.cursors.insert(next.to_string());
        if !new || listing.cursors.len() >= MAX_PAGES {
            out.push(Action::Warn(
                "the server's tool list does not end, so scripts have only its first pages"
                    .to_string(),
            ));
            return self.finish_listing(listing.tools, out);
        }
        listing.id = self.own_id();
        out.push(Action::ToChild(list_request(&listing.id, Some(next))));
        self.listing = Some(listing);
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

fn is_own(id: &Id) -> bool {
    matches!(id, Id::Str(text) if text.starts_with(OWN_IDS))
}

fn list_request(id: &Id, cursor: Option<&str>) -> String {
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
    use super::*;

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
}
