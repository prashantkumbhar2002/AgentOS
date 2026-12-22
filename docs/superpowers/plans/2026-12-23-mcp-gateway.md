# MCP Gateway Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build a stdio proxy between an MCP client and an MCP server that audits tool calls, applies policy, and adds timeouts, retries, and a result cache.

**Architecture:** `proxy::Core` is a state machine with no I/O: one event in, a list of actions out. `runtime` owns the child process, the reader and writer tasks, and the timers; it feeds events to `Core` and performs its actions. Messages that `Core` does not act on are forwarded as the original line.

**Tech Stack:** Rust stable, edition 2024. Crates: `tokio`, `serde`, `serde_json`, `toml`, `regex`, `clap`, `anyhow`, `chrono`. Dev: `tempfile`.

**Spec:** `docs/superpowers/specs/2026-12-23-mcp-gateway-design.md`

## Global Constraints

- Rust stable. Tokio for async. Add crates with `cargo add` so the latest versions resolve.
- Stdio transport only. macOS and Linux only.
- The gateway writes only protocol messages to stdout. Put `#![deny(clippy::print_stdout)]` at the top of `src/lib.rs` and `src/main.rs`. All logs use `eprintln!("mcp-gateway: ...")`.
- The gateway never drops or reorders a message it does not own. It owns `tools/call` exchanges and `tools/list` results.
- No abstraction without a second use. Modules stay small and names stay plain.
- Do not enable the `preserve_order` feature of `serde_json`. Sorted object keys make cache keys canonical.
- Tests compare gateway-built JSON as parsed `serde_json::Value`, never as strings. Forwarded lines are compared as strings.
- Every commit passes `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test`.
- Commits use the git identity already set in the repo. Do not change git config. No co-author trailer. Never push.

## Review Focus

1. A server prints a non-JSON line on stdout. The gateway forwards it unchanged and keeps running. Test in Task 4.
2. The gateway receives SIGTERM. It stops the child, leaves no orphan process, and exits. Test in Task 5.
3. The server command does not exist. The gateway prints a clear error on stderr, writes nothing to stdout, and exits with code 1. Test in Task 5.
4. A tool returns a 5 MB result. The gateway forwards the line intact and does not deadlock. Test in Task 5.
5. The client cancels a tool call that is in flight. The gateway forwards the cancel, stops its timer and retries, and sends no reply of its own. Tests in Tasks 8 and 9.

## File Structure

| File | Responsibility |
|---|---|
| `src/lib.rs` | Module declarations |
| `src/message.rs` | `Id`, `Kind`, `Message`, builders for gateway-made messages |
| `src/framing.rs` | `LineReader`, `LineWriter` |
| `src/config.rs` | `gateway.toml` schema, defaults, lookups |
| `src/audit.rs` | `AuditRecord`, `Outcome`, writer task |
| `src/proxy.rs` | `Event`, `Action`, `Core` |
| `src/policy.rs` | `Policy`, `Decision`, pattern and path helpers |
| `src/cache.rs` | `Cache`, `cache_key` |
| `src/runtime.rs` | `run`: process, tasks, timers, shutdown |
| `src/main.rs` | CLI |
| `src/bin/fake_mcp_server.rs` | Test fixture server |
| `tests/common/mod.rs` | `Session` test harness |
| `tests/fake_server.rs`, `tests/gateway.rs` | End-to-end tests |

---

### Task 1: Scaffold, `message`, `framing`

**Precondition:** the session owner has run `git init` in `mcp-gateway/` and set the git identity.

**Files:**
- Create: `Cargo.toml`, `.gitignore`, `src/lib.rs`, `src/main.rs` (empty `fn main`), `src/message.rs`, `src/framing.rs`

**Interfaces:**
- Produces, in `message`:

```rust
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Id { Num(serde_json::Number), Str(String) }

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    Request { id: Id, method: String },
    Notification { method: String },
    Response { id: Id },
    Batch,
    Other,
}

pub struct Message { pub raw: String, pub value: serde_json::Value, pub kind: Kind }

impl Message {
    pub fn parse(line: String) -> Message;
    /// For a `tools/call` request: tool name and arguments. A missing `arguments` gives `{}`.
    pub fn tool_call(&self) -> Option<(String, serde_json::Value)>;
}

pub const INVALID_REQUEST: i64 = -32600;
pub const SERVER_EXITED: i64 = -32000;

pub fn result_reply(id: &Id, result: &Value) -> String;
pub fn tool_error_reply(id: &Id, text: &str) -> String;      // result: {"content":[{"type":"text","text":text}],"isError":true}
pub fn rpc_error_reply(id: Option<&Id>, code: i64, message: &str) -> String;  // None gives "id": null
pub fn cancelled_notification(request_id: &Id, reason: &str) -> String;      // method "notifications/cancelled", params {requestId, reason}
pub fn with_id(value: &Value, id: &Id) -> String;            // same message, `id` replaced
```

- Classification rules for `parse`: a JSON array is `Batch`. An object with a string `method` and a number or string `id` is `Request`. An object with a string `method` and no `id` member is `Notification`. An object with no `method`, a number or string `id`, and a `result` or `error` member is `Response`. Everything else, including text that is not JSON, is `Other` with `value` set to `Null`.
- Produces, in `framing`:

```rust
pub struct LineReader<R> { /* wraps tokio::io::BufReader<R> */ }
impl<R: AsyncRead + Unpin> LineReader<R> {
    pub fn new(inner: R) -> Self;
    /// Next non-empty line without its line ending. `Ok(None)` at end of input.
    pub async fn next_line(&mut self) -> std::io::Result<Option<String>>;
}
pub struct LineWriter<W> { /* ... */ }
impl<W: AsyncWrite + Unpin> LineWriter<W> {
    pub fn new(inner: W) -> Self;
    /// Writes the line, a `\n`, and flushes.
    pub async fn write_line(&mut self, line: &str) -> std::io::Result<()>;
}
```

- `next_line` reads bytes with `read_until(b'\n')`. It strips `\n` and `\r\n`. It skips empty lines. It converts invalid UTF-8 with `String::from_utf8_lossy` and never returns an error for it.

- [ ] **Step 1: Create the package.** `cargo init --name mcp-gateway`, edition 2024, `default-run = "mcp-gateway"` in `[package]`. Add all crates from the Tech Stack. Tokio features: `rt`, `macros`, `io-util`, `io-std`, `process`, `sync`, `time`, `fs`, `signal`. Serde feature: `derive`. Clap feature: `derive`. Chrono: `default-features = false`, feature `clock`.

- [ ] **Step 2: Write the failing tests** in `src/message.rs` and `src/framing.rs`.

```rust
// message
#[test] fn classifies_request()      { assert_eq!(Message::parse(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#.into()).kind, Kind::Request { id: Id::Num(1.into()), method: "ping".into() }); }
#[test] fn classifies_string_id()    { /* "id":"a" gives Id::Str("a") */ }
#[test] fn accepts_fractional_id()   { /* {"id":1.5,"method":"x"} is a Request with Id::Num(1.5) */ }
#[test] fn classifies_notification() { /* no id member gives Kind::Notification { method: "notifications/initialized" } */ }
#[test] fn classifies_response()     { /* {"id":1,"result":{}} and {"id":1,"error":{...}} give Kind::Response { id: 1 } */ }
#[test] fn classifies_batch()        { /* "[...]" gives Kind::Batch */ }
#[test] fn classifies_other()        { /* "not json", "42", {"id":null,"error":{}}, {"id":true,"method":"x"} all give Kind::Other with value Null or the parsed value */ }
#[test] fn keeps_raw_line()          { /* message.raw == input, byte for byte */ }
#[test] fn tool_call_reads_name_and_arguments() { /* params {"name":"echo","arguments":{"text":"hi"}} gives ("echo", {"text":"hi"}) */ }
#[test] fn tool_call_defaults_arguments_to_empty_object() {}
#[test] fn tool_call_is_none_without_string_name() {}
#[test] fn tool_error_reply_has_is_error() { /* parsed: id == 3, result.isError == true, result.content[0].text == "x" */ }
#[test] fn rpc_error_reply_with_no_id_has_null_id() {}
#[test] fn cancelled_notification_names_request() { /* params.requestId == 5, params.reason == "gateway timeout" */ }
#[test] fn with_id_replaces_only_the_id() {}

// framing (use tokio::io::duplex or a &[u8] reader)
#[tokio::test] async fn reads_lines_and_strips_endings() { /* b"a\nb\r\n" gives "a", "b", None */ }
#[tokio::test] async fn skips_empty_lines() { /* b"a\n\n\nb\n" gives "a", "b" */ }
#[tokio::test] async fn returns_last_line_without_newline() { /* b"a" gives "a", None */ }
#[tokio::test] async fn replaces_invalid_utf8() { /* b"a\xffb\n" gives "a\u{fffd}b" */ }
#[tokio::test] async fn writes_line_with_newline() { /* write_line("x") produces b"x\n" */ }
```

- [ ] **Step 3: Run** `cargo test`. Expected: compile errors for the missing items.
- [ ] **Step 4: Implement** `message` and `framing` to the interfaces above.
- [ ] **Step 5: Run** `cargo test`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check`. Expected: all pass.
- [ ] **Step 6: Commit.** `git add -A && git commit -m "feat: add message classification and line framing"`

---

### Task 2: Fake MCP server and test harness

**Files:**
- Create: `src/bin/fake_mcp_server.rs`, `tests/common/mod.rs`, `tests/fake_server.rs`

**Interfaces:**
- Consumes: `framing`, `message`.
- Produces: binary `fake-mcp-server`, reachable in tests as `env!("CARGO_BIN_EXE_fake-mcp-server")`.
- Fake server behaviour:
  - At start it prints `fake-mcp-server started pid=<pid>` on stderr.
  - It handles each request in its own task, so a slow tool does not block other messages.
  - `initialize` returns `{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"fake-mcp-server","version":"0.0.0"}}`.
  - `ping` returns `{}`. `tools/list` returns every tool below with `inputSchema: {"type":"object"}`.
  - Any other request returns error `-32601`.
  - On `notifications/cancelled` it prints `cancelled <requestId as JSON>` on stderr.
  - On end of stdin it exits with code 0.

| Tool | Behaviour |
|---|---|
| `echo {text}` | Result text is `text` |
| `slow {ms}` | Sleeps `ms`, then result text `done` |
| `fail` | JSON-RPC error `-32000`, message `boom` |
| `tool_error` | Result with `isError: true`, text `bad input` |
| `flaky {fail_times}` | JSON-RPC error `-32000` `flaky` for the first `fail_times` calls of the process, then text `recovered` |
| `counter` | Text is the call count of this tool, starting at `1` |
| `crash` | The process exits with code 3 and sends no reply |
| `emit_batch` | Writes one array line of two `notifications/message` objects, then result text `sent` |
| `noise` | Writes the line `not json`, then result text `ok` |

- Produces, in `tests/common/mod.rs`:

```rust
pub struct Session { /* child, stdin, stdout reader, temp dir */ }
impl Session {
    pub async fn fake_server() -> Session;                       // the fake server alone
    pub async fn gateway(config_toml: &str) -> Session;          // gateway --config <tmp>/gateway.toml -- <fake server>
    pub async fn gateway_with_command(config_toml: &str, command: &[&str]) -> Session;
    pub fn pid(&self) -> u32;
    pub async fn send(&mut self, message: serde_json::Value);
    pub async fn send_raw(&mut self, line: &str);
    pub async fn recv(&mut self) -> serde_json::Value;           // next stdout line as JSON; panics after 5 s
    pub async fn recv_raw(&mut self) -> String;
    pub async fn call(&mut self, id: i64, tool: &str, arguments: serde_json::Value) -> serde_json::Value; // sends tools/call, returns the response with that id
    pub async fn finish(self) -> Finished;                       // closes stdin, waits up to 10 s
    pub async fn wait(self) -> Finished;                         // waits up to 10 s, does not close stdin
}
pub struct Finished { pub code: Option<i32>, pub stdout_rest: String, pub stderr: String, pub audit: Vec<serde_json::Value> }
```

- `Session::gateway` writes `config_toml` to a temp dir. `Finished.audit` reads `mcp-gateway-audit.jsonl` from that dir, or is empty when the file is absent.

- [ ] **Step 1: Write the failing tests** in `tests/fake_server.rs`, each on `Session::fake_server()`.

```rust
#[tokio::test] async fn initialize_names_the_server() { /* result.serverInfo.name == "fake-mcp-server" */ }
#[tokio::test] async fn echo_returns_text()           { /* call(1,"echo",{"text":"hi"}).result.content[0].text == "hi" */ }
#[tokio::test] async fn fail_returns_rpc_error()      { /* error.code == -32000, error.message == "boom" */ }
#[tokio::test] async fn flaky_recovers_after_failures() { /* fail_times 2: error, error, then "recovered" */ }
#[tokio::test] async fn counter_counts_calls()        { /* "1" then "2" */ }
#[tokio::test] async fn slow_does_not_block_echo()    { /* send slow {ms:500} id 1, echo id 2; the first response received has id 2 */ }
#[tokio::test] async fn crash_exits_with_code_3()     { /* wait().code == Some(3) */ }
#[tokio::test] async fn exits_zero_on_stdin_close()   { /* finish().code == Some(0); stderr contains "fake-mcp-server started pid=" */ }
```

- [ ] **Step 2: Run** `cargo test --test fake_server`. Expected: compile errors.
- [ ] **Step 3: Implement** the fake server and the harness.
- [ ] **Step 4: Run** the full gate. Expected: all pass.
- [ ] **Step 5: Commit.** `git commit -m "test: add fake MCP server and session harness"`

---

### Task 3: `config` and `audit`

**Files:**
- Create: `src/config.rs`, `src/audit.rs`. Modify: `src/lib.rs`.

**Interfaces:**
- Produces, in `config`. Every struct derives `Deserialize` with `#[serde(default, deny_unknown_fields)]`.

```rust
pub struct Config { pub audit: AuditConfig, pub policy: PolicyConfig, pub timeouts: TimeoutConfig,
                    pub retry: RetryConfig, pub shutdown: ShutdownConfig, pub tools: HashMap<String, ToolConfig> }
pub struct AuditConfig    { pub path: PathBuf /* "mcp-gateway-audit.jsonl" */, pub log_arguments: bool /* true */ }
pub struct PolicyConfig   { pub default: DefaultAction /* Allow */, pub allow: Vec<String>, pub deny: Vec<String>, pub argument_rules: Vec<ArgumentRule> }
pub enum   DefaultAction  { Allow, Deny }                       // TOML values "allow", "deny"
pub struct ArgumentRule   { pub tool: String, pub path: String, pub pattern: String }  // no defaults: all three required
pub struct TimeoutConfig  { pub default_ms: Option<u64> }
pub struct RetryConfig    { pub max_attempts: u32 /* 3 */, pub backoff_ms: u64 /* 200 */ }
pub struct ShutdownConfig { pub grace_ms: u64 /* 2000 */ }
pub struct ToolConfig     { pub timeout_ms: Option<u64>, pub retry: bool /* false */, pub cache_ttl_ms: Option<u64> }

impl Config {
    pub fn from_toml(text: &str) -> anyhow::Result<Config>;       // rejects retry.max_attempts == 0
    pub fn load(path: Option<&Path>) -> anyhow::Result<Config>;   // None gives defaults
    pub fn timeout_for(&self, tool: &str) -> Option<Duration>;    // the tool's timeout_ms, else timeouts.default_ms
    pub fn retry_enabled(&self, tool: &str) -> bool;
    pub fn cache_ttl(&self, tool: &str) -> Option<Duration>;
}
```

- `load` resolves a relative `audit.path` against the directory of the config file. With no config file the path stays relative to the working directory.
- `[tools.<name>]` keys are exact tool names.
- Produces, in `audit`:

```rust
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AuditRecord {
    pub tool: String,
    #[serde(skip_serializing_if = "Option::is_none")] pub arguments: Option<Value>,
    pub outcome: Outcome,
    pub duration_ms: u64,
    pub attempts: u32,
    #[serde(skip_serializing_if = "Option::is_none")] pub detail: Option<String>,
}
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome { Ok, ToolError, RpcError, Denied, Timeout, CacheHit, Cancelled, ChildExited, DroppedNoId, LateResponse }

pub const CHANNEL_CAPACITY: usize = 1024;
#[derive(Clone)] pub struct AuditHandle { /* mpsc::Sender<AuditRecord>, Arc<AtomicU64> */ }
impl AuditHandle {
    pub fn record(&self, record: AuditRecord);   // try_send; on failure: count the drop, warn on stderr
    pub fn dropped(&self) -> u64;
}
/// Opens the file for append, creating it. Fails if the file cannot open.
pub async fn start(path: &Path, capacity: usize) -> anyhow::Result<(AuditHandle, tokio::task::JoinHandle<()>)>;
```

- The writer task writes one JSON object per line and flushes after each record. It adds `ts` first: RFC 3339 UTC with milliseconds, like `2026-12-23T10:15:30.123Z`. A failed write counts as a drop and warns on stderr. The task ends when every `AuditHandle` is dropped.

- [ ] **Step 1: Write the failing tests.**

```rust
// config
#[test] fn empty_text_gives_defaults() { /* default Allow, audit.path "mcp-gateway-audit.jsonl", log_arguments true, max_attempts 3, backoff_ms 200, grace_ms 2000 */ }
#[test] fn reads_every_section() { /* a full TOML sample round-trips into the fields */ }
#[test] fn rejects_unknown_field() { /* "[policy]\ndefualt = \"deny\"" is an error */ }
#[test] fn rejects_zero_max_attempts() {}
#[test] fn tool_timeout_overrides_default() { /* default_ms 1000, tools.slow.timeout_ms 50: timeout_for("slow") == 50 ms, timeout_for("echo") == 1000 ms */ }
#[test] fn no_timeout_unless_configured() { /* defaults: timeout_for("echo") == None */ }
#[test] fn load_resolves_audit_path_against_config_dir() {}

// audit
#[tokio::test] async fn writes_one_json_line_per_record() { /* two records, drop handle, await join; file has 2 lines; line 1: tool "echo", outcome "ok", duration_ms 12, attempts 1, ts ends with "Z"; no "detail" key */ }
#[tokio::test] async fn start_fails_when_directory_is_missing() {}
#[tokio::test] async fn counts_drops_when_channel_is_full() { /* capacity 1, writer not polled, record 3 times: dropped() >= 1 */ }
```

- [ ] **Step 2: Run** `cargo test`. Expected: compile errors.
- [ ] **Step 3: Implement** `config` and `audit`.
- [ ] **Step 4: Run** the full gate. Expected: all pass.
- [ ] **Step 5: Commit.** `git commit -m "feat: add config schema and audit writer"`

---

### Task 4: `proxy::Core` pass-through with audit

**Files:**
- Create: `src/proxy.rs`. Modify: `src/lib.rs`.

**Interfaces:**
- Consumes: `Message`, `Kind`, `Id`, reply builders, `Config`, `AuditRecord`, `Outcome`.
- Produces:

```rust
#[derive(Debug)]
pub enum Event {
    FromClient(String), ClientClosed,
    FromServer(String), ServerClosed,
    Timeout { call: u64, attempt: u32 },
    RetryDue { call: u64 },
    Shutdown,                                  // SIGINT or SIGTERM
}
#[derive(Debug, PartialEq)]
pub enum Action {
    ToClient(String), ToServer(String), Audit(AuditRecord), Warn(String),
    StartTimer { call: u64, attempt: u32, after: Duration },
    StartRetry { call: u64, after: Duration },
}
pub struct Core { /* private */ }
impl Core {
    pub fn new(config: &Config) -> anyhow::Result<Core>;
    pub fn handle(&mut self, event: Event, now: Instant) -> Vec<Action>;
}
```

- `Core` is synchronous and does no I/O. `ClientClosed` and `Shutdown` return no actions.
- Rules for this task:
  - Client `tools/call` request with a tool name: give it the next call number, starting at 1. Remember client id, tool, arguments, raw line, start time. Forward the raw line.
  - Server response whose id matches a tracked call: forward the raw line. Emit one `Audit`: `RpcError` with `detail` = `error.message` when the response has `error`; `ToolError` when `result.isError` is `true`; else `Ok`. `duration_ms` is `now` minus the start time. `attempts` is 1.
  - `arguments` in the record is `None` when `audit.log_arguments` is `false`.
  - Every other client request: remember its id as pending, forward the raw line. The matching server response removes it.
  - Client `Batch`: reply `rpc_error_reply(None, INVALID_REQUEST, "batch requests are not supported by mcp-gateway")`. Do not forward.
  - Client message that is not a `Request` and has `"method": "tools/call"`: do not forward. Emit `Audit` with `DroppedNoId`, `attempts` 0, `duration_ms` 0, and a `Warn`.
  - `ServerClosed`: for every pending client request, tool call or not, emit `ToClient(rpc_error_reply(Some(id), SERVER_EXITED, "MCP server exited before it answered"))`. For each tool call also emit `Audit` with `ChildExited`.
  - Everything else is forwarded unchanged to the other side: notifications, server requests, client responses, server batches, `Other`.

- [ ] **Step 1: Write the failing tests** in `src/proxy.rs`. `t0` is one `Instant`.

```rust
#[test] fn forwards_unknown_request_unchanged() { /* FromClient(resources/list id 1) gives [ToServer(same line)] */ }
#[test] fn forwards_server_request_and_client_response_unchanged() {}
#[test] fn audits_successful_tool_call() {
    // FromClient(tools/call id 7 echo {"text":"hi"}) at t0 gives [ToServer(line)]
    // FromServer({"jsonrpc":"2.0","id":7,"result":{"content":[{"type":"text","text":"hi"}]}}) at t0 + 40 ms gives
    // [ToClient(line), Audit(AuditRecord { tool: "echo", arguments: Some(json!({"text":"hi"})), outcome: Outcome::Ok, duration_ms: 40, attempts: 1, detail: None })]
}
#[test] fn audits_rpc_error_with_message() { /* error.message "boom": outcome RpcError, detail Some("boom") */ }
#[test] fn audits_tool_error() { /* result.isError true: outcome ToolError */ }
#[test] fn omits_arguments_when_logging_is_off() {}
#[test] fn rejects_client_batch() { /* one ToClient: id null, error.code -32600, message "batch requests are not supported by mcp-gateway"; no ToServer */ }
#[test] fn forwards_server_batch_unchanged() {}
#[test] fn forwards_non_json_lines_unchanged() { /* FromServer("not json") gives [ToClient("not json")]; FromClient("not json") gives [ToServer("not json")] */ }
#[test] fn drops_tool_call_without_id() { /* [Audit(DroppedNoId ...), Warn(_)]; no ToServer */ }
#[test] fn forwards_tool_call_without_name_untracked() { /* forwarded; its response produces no Audit */ }
#[test] fn answers_pending_requests_when_server_closes() {
    // pending: resources/list id 1, tools/call echo id 2. ServerClosed gives
    // ToClient error -32000 "MCP server exited before it answered" for ids 1 and 2, and Audit(ChildExited) for echo.
}
```

- [ ] **Step 2: Run** `cargo test proxy`. Expected: compile errors.
- [ ] **Step 3: Implement** `Core`.
- [ ] **Step 4: Run** the full gate. Expected: all pass.
- [ ] **Step 5: Commit.** `git commit -m "feat: add proxy core with pass-through and audit"`

---

### Task 5: `runtime`, `main`, and milestone 1 end to end

**Files:**
- Create: `src/runtime.rs`, `tests/gateway.rs`, `README.md`. Modify: `src/main.rs`, `src/lib.rs`.

**Interfaces:**
- Consumes: `Core`, `Event`, `Action`, `LineReader`, `LineWriter`, `audit::start`, `Config`.
- Produces: `pub async fn run(config: Config, command: Vec<String>) -> anyhow::Result<i32>` (the exit code).
- CLI: `mcp-gateway [--config <path>] -- <command> [args...]`. The command is required. Use `#[arg(last = true, required = true)]`.
- `main` uses `#[tokio::main(flavor = "current_thread")]`. On `Err` it prints `mcp-gateway: {err:#}` on stderr and uses code 1. It ends with `std::process::exit(code)`. Without that call the process hangs, because tokio's stdin read blocks runtime shutdown.
- `run` decisions:
  - Call `audit::start` first. On failure return the error. The child must not start.
  - Start the child with piped stdin and stdout, inherited stderr, and `kill_on_drop(true)`. A spawn error names the command in its message.
  - One reader task per side sends `Event`s into `mpsc::channel::<Event>(256)`. Each sends `ClientClosed` or `ServerClosed` at end of input.
  - One writer task per side receives lines from an unbounded channel. The event loop never awaits a write. This prevents a pipe deadlock on large messages.
  - `StartTimer` and `StartRetry` each spawn a task that sleeps and then sends `Timeout` or `RetryDue`.
  - A task listens for SIGINT and SIGTERM and sends `Event::Shutdown`.
  - `ClientClosed`, `Shutdown`, or a failed write to client stdout: close the child's stdin. Keep handling events until `ServerClosed` or `shutdown.grace_ms` passes. If the child exited by itself, return its code. If the gateway had to kill it, return 0.
  - `ServerClosed` at any other time: perform the actions from `Core`, wait for the child, return `status.code().unwrap_or(1)`.
  - Before returning: let the client writer drain, drop the `AuditHandle`, and await the audit task.
  - A failed write to the child's stdin is ignored. `ServerClosed` follows.

- [ ] **Step 1: Write the failing tests** in `tests/gateway.rs`, each on `Session::gateway("")` unless noted.

```rust
#[tokio::test] async fn passes_initialize_and_tool_call_through() { /* serverInfo.name == "fake-mcp-server"; echo "hi" returns "hi" */ }
#[tokio::test] async fn writes_one_audit_record_per_tool_call() { /* echo, fail, tool_error: audit outcomes ["ok","rpc_error","tool_error"]; record 0: tool "echo", arguments {"text":"hi"}, attempts 1 */ }
#[tokio::test] async fn forwards_child_stderr() { /* stderr contains "fake-mcp-server started" */ }
#[tokio::test] async fn forwards_stray_server_output() { /* call noise: recv_raw() == "not json", then the result "ok" */ }
#[tokio::test] async fn forwards_server_batch() { /* call emit_batch: first recv() is an array of length 2 */ }
#[tokio::test] async fn rejects_client_batch() { /* send_raw("[{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}]"): error.code == -32600, id == null */ }
#[tokio::test] async fn answers_pending_call_and_exits_with_child_code() { /* call crash id 9: error.code == -32000; wait().code == Some(3); audit outcome "child_exited" */ }
#[tokio::test] async fn exits_zero_when_client_closes_stdin() { /* finish().code == Some(0) */ }
#[tokio::test] async fn refuses_to_start_when_audit_file_cannot_open() { /* config: [audit] path = "/no/such/dir/a.jsonl": code Some(1), stdout_rest empty, stderr lacks "fake-mcp-server started" */ }
#[tokio::test] async fn reports_missing_server_command() { /* gateway_with_command("", &["/no/such/binary"]): code Some(1), stderr contains "/no/such/binary", stdout_rest empty */ }
#[tokio::test] async fn stops_child_on_sigterm() { /* after initialize, run `kill -TERM <gateway pid>`; wait() returns within 5 s; read the server pid from the "pid=" line in Finished.stderr; `kill -0 <server pid>` then fails */ }
#[tokio::test] async fn forwards_five_megabyte_line_intact() { /* echo text of 5_000_000 "a": result text length == 5_000_000 */ }
```

- [ ] **Step 2: Run** `cargo test --test gateway`. Expected: failures, the gateway binary does nothing yet.
- [ ] **Step 3: Implement** `runtime::run` and `main`.
- [ ] **Step 4: Run** the full gate. Expected: all pass.
- [ ] **Step 5: Write `README.md`:** what the gateway does, the run command from the spec, where the audit file goes, one sample audit line.
- [ ] **Step 6: Manual check.** Needs the user's go-ahead, because it changes their MCP client config. Run `cargo build --release`. Register `target/release/mcp-gateway -- npx -y @modelcontextprotocol/server-filesystem /tmp` as an MCP server in Claude Code. Call one tool. Expected: the tool works and `mcp-gateway-audit.jsonl` has one record.
- [ ] **Step 7: Commit.** `git commit -m "feat: add runtime and CLI, complete pass-through milestone"`

---

### Task 6: `policy`

**Files:**
- Create: `src/policy.rs`. Modify: `src/lib.rs`.

**Interfaces:**
- Consumes: `PolicyConfig`, `DefaultAction`, `ArgumentRule`.
- Produces:

```rust
#[derive(Debug, PartialEq)]
pub enum Decision { Allow, Deny(String) }        // the String is the reason
pub struct Policy { /* patterns and compiled regexes */ }
impl Policy {
    pub fn from_config(config: &PolicyConfig) -> anyhow::Result<Policy>;   // fails on an invalid regex
    pub fn check_call(&self, tool: &str, arguments: &Value) -> Decision;
    pub fn tool_visible(&self, tool: &str) -> bool;                        // name checks only: deny list, allow list, default
}
pub fn wildcard_match(pattern: &str, text: &str) -> bool;   // `*` matches any run of characters, also empty. No other special characters.
pub fn lookup_path<'a>(arguments: &'a Value, dot_path: &str) -> Option<&'a Value>;  // a numeric segment indexes an array
```

- `check_call` order: deny list, argument rules, allow list, default.
- Reasons, exact text:
  - `tool "{tool}" is on the deny list`
  - `argument "{path}" of tool "{tool}" matches a blocked pattern`
  - `tool "{tool}" is not allowed by default`
- An argument rule applies when `wildcard_match(rule.tool, tool)`. A string value is matched as is. Any other value is matched on its JSON text. A missing path never matches.

- [ ] **Step 1: Write the failing tests** in `src/policy.rs`.

```rust
#[test] fn wildcard_matches() { /* ("delete_*","delete_file") true; ("*","x") true; ("a*c","abc") true; ("a*c","ac") true; ("read","read_file") false; ("a.c","abc") false */ }
#[test] fn lookup_reaches_nested_fields_and_arrays() { /* {"a":{"b":[10,20]}}: "a.b.1" gives 20; "a.x" gives None */ }
#[test] fn empty_policy_allows_everything() {}
#[test] fn deny_list_blocks() { /* deny ["delete_*"]: Deny("tool \"delete_file\" is on the deny list") */ }
#[test] fn deny_wins_over_allow() { /* allow ["delete_file"], deny ["delete_*"]: Deny */ }
#[test] fn allow_list_passes_when_default_is_deny() { /* default deny, allow ["read_*"]: read_file Allow; write_file Deny("tool \"write_file\" is not allowed by default") */ }
#[test] fn argument_rule_blocks_on_match() { /* rule write_file / path / ^/etc/: {"path":"/etc/passwd"} gives Deny("argument \"path\" of tool \"write_file\" matches a blocked pattern"); {"path":"/tmp/a"} gives Allow */ }
#[test] fn argument_rule_beats_allow_list() {}
#[test] fn argument_rule_matches_non_string_on_json_text() { /* rule path "count", pattern "^5$": {"count":5} gives Deny */ }
#[test] fn invalid_regex_is_an_error() {}
#[test] fn tool_visible_ignores_argument_rules() {}
```

- [ ] **Step 2: Run** `cargo test policy`. Expected: compile errors.
- [ ] **Step 3: Implement** `policy`.
- [ ] **Step 4: Run** the full gate. Expected: all pass.
- [ ] **Step 5: Commit.** `git commit -m "feat: add policy decisions"`

---

### Task 7: Policy in `Core`, milestone 2 end to end

**Files:**
- Modify: `src/proxy.rs`, `tests/gateway.rs`, `README.md`.

**Interfaces:**
- Consumes: `Policy`, `Decision`, `tool_error_reply`.
- `Core::new` builds the `Policy` from `config.policy` and returns its error.
- Rules:
  - A tracked `tools/call` is checked before it is forwarded. On `Deny(reason)`: do not forward. Emit `ToClient(tool_error_reply(id, "Blocked by gateway policy: {reason}"))` and `Audit` with `Denied`, `detail` = reason, `duration_ms` 0, `attempts` 0.
  - `Core` remembers which pending client requests are `tools/list`. In their response it removes each entry of `result.tools` whose `name` fails `tool_visible`. If nothing was removed it forwards the raw line. Otherwise it forwards the re-serialized message with every other field kept.

- [ ] **Step 1: Write the failing tests.**

```rust
// src/proxy.rs
#[test] fn denied_call_is_answered_by_gateway() { /* deny ["delete_*"], call id 3 delete_file: [ToClient(id 3, result.isError true, text "Blocked by gateway policy: tool \"delete_file\" is on the deny list"), Audit(Denied, detail Some(reason), duration_ms 0, attempts 0)]; no ToServer */ }
#[test] fn tools_list_response_hides_denied_tools() { /* tools [read_file, delete_file], nextCursor "abc": ToClient has tools ["read_file"] and nextCursor "abc" */ }
#[test] fn tools_list_response_untouched_when_nothing_hidden() { /* ToClient(line) equals the raw line */ }
#[test] fn new_fails_on_invalid_policy_regex() {}

// tests/gateway.rs
#[tokio::test] async fn denies_tool_by_name() { /* deny = ["crash"]: call crash gives isError true; echo still works after; audit has outcome "denied" */ }
#[tokio::test] async fn hides_denied_tool_in_list() { /* deny = ["crash"]: tools/list names lack "crash" and contain "echo" */ }
#[tokio::test] async fn denies_by_argument_rule() { /* rule echo / text / ^secret: {"text":"secret plan"} denied; {"text":"hello"} returns "hello" */ }
```

- [ ] **Step 2: Run** `cargo test`. Expected: the new tests fail.
- [ ] **Step 3: Implement** the rules in `Core`.
- [ ] **Step 4: Run** the full gate. Expected: all pass.
- [ ] **Step 5: Add a policy section to `README.md`** with a sample `[policy]` block and the order of checks.
- [ ] **Step 6: Manual check.** Needs the user's go-ahead. Add `deny = ["write_file"]` to a `gateway.toml`, restart the MCP server in Claude Code, ask for a file write. Expected: the model reports the block and the audit file has a `denied` record.
- [ ] **Step 7: Commit.** `git commit -m "feat: apply policy to tool calls and tool lists"`

---

### Task 8: Timeouts and client cancel

**Files:**
- Modify: `src/proxy.rs`, `tests/gateway.rs`.

**Interfaces:**
- Consumes: `Config::timeout_for`, `cancelled_notification`, `tool_error_reply`.
- Rules:
  - When a tracked call is sent and `timeout_for(tool)` is `Some(d)`, also emit `StartTimer { call, attempt: 1, after: d }`.
  - `Timeout { call, attempt }` for a call that is still in flight on that attempt: emit `ToServer(cancelled_notification(server_id, "gateway timeout"))`, `ToClient(tool_error_reply(client_id, "Tool \"{tool}\" timed out after {ms} ms"))`, and `Audit` with `Timeout`. Remember the server id as abandoned, with its tool name. Remove the call. The server id is the id that the request carried to the server. In this task it equals the client id; Task 9 makes them differ.
  - A `Timeout` for a finished call or another attempt returns no actions.
  - A server response whose id is abandoned: do not forward. Emit `Audit` with `LateResponse`, `attempts` 0, `duration_ms` 0. Forget the id.
  - Client `notifications/cancelled` whose `params.requestId` is a call in flight: forward it, emit `Audit` with `Cancelled`, mark the server id abandoned, remove the call. Any other cancel is forwarded unchanged.
  - Progress notifications are forwarded and do not touch timers.

- [ ] **Step 1: Write the failing tests.** Config for the unit tests: `tools.slow.timeout_ms = 50`.

```rust
// src/proxy.rs
#[test] fn starts_timer_for_tool_with_timeout() { /* call id 5 slow: [ToServer(line), StartTimer { call: 1, attempt: 1, after: 50 ms }] */ }
#[test] fn no_timer_without_timeout() { /* call echo: [ToServer(line)] only */ }
#[test] fn default_timeout_applies() { /* timeouts.default_ms = 1000: echo gets StartTimer after 1000 ms */ }
#[test] fn timeout_cancels_replies_and_audits() {
    // Timeout { call: 1, attempt: 1 } at t0 + 50 ms gives
    // [ToServer(method notifications/cancelled, params.requestId 5, params.reason "gateway timeout"),
    //  ToClient(id 5, result.isError true, text "Tool \"slow\" timed out after 50 ms"),
    //  Audit(tool "slow", outcome Timeout, duration_ms 50, attempts 1)]
}
#[test] fn late_response_is_dropped_and_audited() { /* then FromServer(response id 5) gives [Audit(LateResponse, tool "slow")] */ }
#[test] fn timer_for_finished_call_is_ignored() { /* response first, then Timeout gives [] */ }
#[test] fn progress_does_not_reset_timer() { /* FromServer(notifications/progress) gives [ToClient(line)]; Timeout still gives the timeout reply */ }
#[test] fn client_cancel_stops_tracking() { /* FromClient(cancelled requestId 5) gives [ToServer(line), Audit(Cancelled)]; then Timeout gives []; then the response gives [Audit(LateResponse)] */ }
#[test] fn cancel_for_unknown_request_is_forwarded() {}

// tests/gateway.rs, config: [tools.slow] timeout_ms = 100
#[tokio::test] async fn times_out_slow_tool() { /* call(1,"slow",{"ms":2000}) returns within 1 s: isError true, text contains "timed out after 100 ms"; echo works after; finish(): stderr contains "cancelled 1", audit outcomes contain "timeout" */ }
```

- [ ] **Step 2: Run** `cargo test`. Expected: the new tests fail.
- [ ] **Step 3: Implement** the rules in `Core`. `runtime` already performs `StartTimer`.
- [ ] **Step 4: Run** the full gate. Expected: all pass.
- [ ] **Step 5: Commit.** `git commit -m "feat: add tool call timeouts and cancel handling"`

---

### Task 9: Retries

**Files:**
- Modify: `src/proxy.rs`, `tests/gateway.rs`.

**Interfaces:**
- Consumes: `Config::retry_enabled`, `config.retry`, `with_id`.
- Rules:
  - A retry happens only when `retry_enabled(tool)` and the attempt number is below `retry.max_attempts`.
  - Triggers: a JSON-RPC error response, or a `Timeout`. A result with `isError: true` never retries.
  - On a trigger with attempts left: emit `StartRetry { call, after: backoff_ms }` and send nothing to the client. After a timeout, the cancel notification to the server and the abandoned id still apply.
  - `RetryDue { call }`: add 1 to the attempt. Send the request again with server id `Id::Str("gw-{call}-{attempt}")`, built with `with_id`. Emit `StartTimer` for the new attempt when a timeout is set.
  - The first attempt always forwards the original line with the client's id.
  - The final response goes to the client with the client's id. When the server id differs, rebuild the message with `with_id`.
  - With no attempts left: an error response is forwarded; a timeout gives the timeout reply. `attempts` in the audit record is the number of attempts made.
  - A client cancel for a retried call is forwarded with `params.requestId` set to the current server id. A client cancel while the gateway waits for `RetryDue` removes the call; the later `RetryDue` returns no actions.
  - `ServerClosed` while a call waits for `RetryDue` gives that call the server-exited error.

- [ ] **Step 1: Write the failing tests.** Unit config: `tools.flaky.retry = true`, `retry.max_attempts = 3`, `retry.backoff_ms = 200`.

```rust
// src/proxy.rs
#[test] fn rpc_error_schedules_retry() { /* call id 6 flaky; FromServer(error id 6) gives [StartRetry { call: 1, after: 200 ms }] */ }
#[test] fn retry_resends_with_gateway_id() { /* RetryDue { call: 1 } gives [ToServer(id "gw-1-2", method "tools/call", same params)] */ }
#[test] fn retried_success_returns_client_id() { /* FromServer(result id "gw-1-2") gives [ToClient(id 6, same result), Audit(Ok, attempts 2)] */ }
#[test] fn gives_up_after_max_attempts() { /* errors on attempts 1, 2, 3: the third gives [ToClient(id 6, error.message kept), Audit(RpcError, attempts 3)] */ }
#[test] fn tool_error_result_never_retries() { /* isError result: forwarded at once, attempts 1 */ }
#[test] fn unmarked_tool_never_retries() {}
#[test] fn timeout_schedules_retry_when_enabled() { /* with tools.flaky.timeout_ms = 50: Timeout { 1, 1 } gives [ToServer(cancelled requestId 6), StartRetry { .. }]; no ToClient */ }
#[test] fn final_timeout_replies_with_attempt_count() { /* third timeout: timeout reply, Audit(Timeout, attempts 3) */ }
#[test] fn client_cancel_during_retry_rewrites_request_id() { /* attempt 2 in flight: ToServer has params.requestId "gw-1-2" */ }
#[test] fn client_cancel_while_waiting_drops_the_retry() { /* cancel, then RetryDue gives [] */ }
#[test] fn server_close_while_waiting_answers_the_call() {}

// tests/gateway.rs
#[tokio::test] async fn retries_flaky_tool() { /* [tools.flaky] retry = true, [retry] backoff_ms = 10: call flaky {"fail_times":2} returns text "recovered"; audit has one record, outcome "ok", attempts 3 */ }
#[tokio::test] async fn does_not_retry_unmarked_tool() { /* empty config: call flaky {"fail_times":2} returns error.message "flaky" */ }
```

- [ ] **Step 2: Run** `cargo test`. Expected: the new tests fail.
- [ ] **Step 3: Implement** the rules in `Core`. `runtime` already performs `StartRetry`.
- [ ] **Step 4: Run** the full gate. Expected: all pass.
- [ ] **Step 5: Commit.** `git commit -m "feat: retry tool calls marked safe"`

---

### Task 10: Result cache, milestone 3 end to end

**Files:**
- Create: `src/cache.rs`. Modify: `src/lib.rs`, `src/proxy.rs`, `tests/gateway.rs`, `README.md`.

**Interfaces:**
- Consumes: `Config::cache_ttl`, `result_reply`.
- Produces:

```rust
pub const MAX_ENTRIES: usize = 1024;
pub fn cache_key(tool: &str, arguments: &Value) -> String;   // "{tool}\n{serde_json::to_string(arguments)}"
#[derive(Default)] pub struct Cache { /* HashMap<String, (Instant /* expires */, Value)> */ }
impl Cache {
    pub fn get(&mut self, key: &str, now: Instant) -> Option<Value>;   // removes the entry when it has expired
    pub fn put(&mut self, key: String, result: Value, ttl: Duration, now: Instant);
    pub fn len(&self) -> usize;
}
```

- `put` at `MAX_ENTRIES`: remove expired entries first. If the cache is still full, clear it.
- An entry is live while `now < expires`.
- Rules in `Core`:
  - Policy runs first. Then, when `cache_ttl(tool)` is set, look up the key. On a hit: do not forward. Emit `ToClient(result_reply(id, cached))` and `Audit` with `CacheHit`, `duration_ms` 0, `attempts` 0.
  - On a final response with outcome `Ok` for a tool with a TTL, store its `result`. `ToolError` and `RpcError` are never stored.

- [ ] **Step 1: Write the failing tests.**

```rust
// src/cache.rs
#[test] fn key_ignores_argument_order() { /* {"a":1,"b":2} and {"b":2,"a":1} give the same key */ }
#[test] fn key_differs_by_tool_and_arguments() {}
#[test] fn entry_expires_at_ttl() { /* put at t0, ttl 100 ms: get at t0 + 99 ms is Some; get at t0 + 100 ms is None */ }
#[test] fn clears_when_full_of_live_entries() { /* 1024 live entries, then one put: len() == 1 */ }
#[test] fn drops_expired_entries_when_full() { /* 1024 expired entries, then one put: len() == 1 */ }

// src/proxy.rs, config: tools.counter.cache_ttl_ms = 60000
#[test] fn second_identical_call_is_served_from_cache() { /* call id 1, response result R; call id 2 same arguments gives [ToClient(id 2, result R), Audit(CacheHit, duration_ms 0, attempts 0)]; no ToServer */ }
#[test] fn different_arguments_miss_the_cache() {}
#[test] fn error_results_are_not_cached() { /* isError result, then the same call: forwarded again. Same for a JSON-RPC error. */ }
#[test] fn expired_entry_goes_to_server() { /* second call at t0 + 60000 ms is forwarded */ }
#[test] fn tool_without_ttl_is_never_cached() {}

// tests/gateway.rs, config: [tools.counter] cache_ttl_ms = 60000
#[tokio::test] async fn serves_repeat_call_from_cache() { /* counter {} gives "1"; counter {} gives "1"; counter {"x":1} gives "2"; audit outcomes ["ok","cache_hit","ok"] */ }
```

- [ ] **Step 2: Run** `cargo test`. Expected: the new tests fail.
- [ ] **Step 3: Implement** `cache` and the rules in `Core`.
- [ ] **Step 4: Run** the full gate. Expected: all pass.
- [ ] **Step 5: Finish `README.md`:** a full `gateway.toml` reference with every field and default from Task 3, and a table of audit outcomes.
- [ ] **Step 6: Manual check.** Needs the user's go-ahead. Set a `timeout_ms` and a `cache_ttl_ms` for one read-only tool of a real server. Call it twice from Claude Code. Expected: the audit file shows `ok` then `cache_hit`.
- [ ] **Step 7: Commit.** `git commit -m "feat: add result cache, complete hardening milestone"`
