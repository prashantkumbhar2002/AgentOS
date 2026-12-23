# Code Mode Sandbox Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build `mcp-sandbox`, an MCP server that gives a model one tool, `run_code`, and runs the model's JavaScript inside WebAssembly with limits, where the only way out is a tool call to the MCP server below.

**Architecture:** A new workspace crate `sandbox/` holds a library and the `mcp-sandbox` binary. The library has an engine (wasmtime host that runs a QuickJS guest component, one fresh instance per run) and a server (a pure state machine that proxies MCP over stdio, plus a tokio runtime around it). The guest is a second crate, `sandbox/guest/`, compiled to `wasm32-wasip2` by the host crate's build script and embedded with `include_bytes!`.

**Tech Stack:** Rust 1.100 (edition 2024), wasmtime 52 and wasmtime-wasi 52 (sync API, component model), wit-bindgen 0.64 and rquickjs 0.15 in the guest, tokio, serde_json, clap, toml, sha2, chrono, the `mcp-gateway` library (framing and message code), the `scanner` library.

**Spec:** `docs/superpowers/specs/2026-12-24-code-mode-sandbox-design.md`

## Global Constraints

- Rust stable 1.100, edition 2024. macOS and Linux.
- The host crate has `#![forbid(unsafe_code)]`. The guest crate has `#![deny(unsafe_code)]`.
- wasmtime runs with its sync API. `Config::async_support` stays off.
- Two downloads need the repository owner's approval before Task 1 runs: `rustup target add wasm32-wasip2`, and the WASI SDK 24.0 archive that the `rquickjs-sys` build script fetches from `github.com/WebAssembly/wasi-sdk/releases`. No other tool is installed.
- Stdout of `mcp-sandbox` in serve mode carries protocol messages only. Log lines go to stderr. Use `#![deny(clippy::print_stdout)]` in the library.
- The run log holds names, outcome codes, numbers, the code hash, and the redacted code. It never holds a tool argument value outside the code, a tool result, or the message text of an error.
- The `run_code` answer may hold tool data.
- Every message that the sandbox does not own passes through byte for byte.
- Ids of requests that the sandbox sends to the child are the strings `mcp-sandbox:<n>`, with `n` counting from 1.
- `serde_json` has `arbitrary_precision` on in this build, through the gateway library. No `preserve_order` in any crate.
- No complete token literal in the repository. Tests build such values at run time, for example `format!("ghp_{}", "A".repeat(36))`.
- Text in code, tests, and docs is generic: no personal names and no employer details.
- Commits use the repository's existing identity. No co-author trailer. No push and no merge.
- Gate before each commit, all green with no warnings:
  - `cargo fmt --all --check`
  - `cargo fmt --manifest-path sandbox/guest/Cargo.toml --check`
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo clippy --manifest-path sandbox/guest/Cargo.toml --target wasm32-wasip2 -- -D warnings`
  - `cargo test --workspace`
  - `cargo test -p scanner`

## Review Focus

Inputs the spec implies and that are easy to miss. Each has a test in the task named.

1. A tool name or a property name that holds a quote, a backslash, or a line break. The typed API stays valid TypeScript and the name stays one property. (Task 6)
2. A script that wraps a limit in `try`/`catch` or `finally`. A limit, a cancel, and a timeout are not catchable. (Task 4)
3. A child that answers an inner call after its run ended. The late answer is dropped and never reaches the client. (Task 9)
4. A `run_code` call with no `code`, a `code` that is not a string, or extra arguments. The answer is a tool error and no run starts. (Task 9)
5. A tool result larger than the memory cap. The run ends with `limit_memory` and the process lives. (Task 4)

## File Structure

```
Cargo.toml                      modify: member "sandbox", exclude "sandbox/guest", two profile overrides
sandbox/Cargo.toml              host crate: lib + bin `mcp-sandbox`
sandbox/build.rs                builds the guest, sets SANDBOX_GUEST_WASM
sandbox/wit/sandbox.wit         the world that host and guest share
sandbox/guest/Cargo.toml        guest crate, its own workspace root and lock file
sandbox/guest/src/lib.rs        guest: QuickJS setup, runs one script
sandbox/guest/src/prelude.js    guest: `tools`, `ToolError`, `console`
sandbox/src/lib.rs              module list and re-exports
sandbox/src/engine.rs           Engine, RunRequest, RunReport, ToolHost, CancelToken
sandbox/src/watch.rs            the clock of one run: compute time, total time, cancel
sandbox/src/config.rs           sandbox.toml
sandbox/src/api.rs              typed API from the tool list
sandbox/src/log.rs              run log
sandbox/src/tools.rs            Tool, ToolList, MCP result to script value
sandbox/src/server.rs           the proxy state machine
sandbox/src/runtime.rs          tokio wiring: child process, stdio, run threads
sandbox/src/client.rs           a small MCP client for `run -- <server>` and `api`
sandbox/src/main.rs             command line
sandbox/tests/common/mod.rs     test helpers
sandbox/tests/engine.rs         script surface, tool calls
sandbox/tests/limits.rs         limits, isolation, escape
sandbox/tests/cli.rs            `run` and `api`
sandbox/tests/server.rs         serve mode against the fake MCP server
sandbox/tests/gateway.rs        end to end with the real gateway
sandbox/README.md
```

The WIT world, fixed for all tasks:

```wit
package agentos:sandbox@0.1.0;

world script-runner {
  enum failure-kind { tool-error, rpc-error, unknown-tool }
  record tool-failure { kind: failure-kind, message: string }
  record script-failure { name: string, message: string, line: option<u32>, column: option<u32> }

  /// One tool call. `args` and the ok value are JSON text.
  import call-tool: func(name: string, args: string) -> result<string, tool-failure>;
  /// One console line. `level` is log, info, warn, error, or debug.
  import console: func(level: string, text: string);
  /// Runs the body of an async function. The ok value is JSON text.
  export run: func(code: string) -> result<string, script-failure>;
}
```

---

### Task 1: Guest proof and crate scaffold

This task proves that QuickJS compiles to WebAssembly and runs a script on this machine. Every later task depends on it.

**Files:**
- Modify: `Cargo.toml`
- Create: `sandbox/Cargo.toml`, `sandbox/build.rs`, `sandbox/wit/sandbox.wit`, `sandbox/guest/Cargo.toml`, `sandbox/guest/src/lib.rs`, `sandbox/src/lib.rs`, `sandbox/src/engine.rs`
- Test: `sandbox/tests/engine.rs`, `sandbox/tests/common/mod.rs`

**Interfaces:**
- Produces:
  - `pub struct Engine` (cheap to clone), `Engine::new() -> Result<Engine, EngineError>`, `Engine::run(&self, request: RunRequest<'_>, tools: &mut dyn ToolHost) -> RunReport`
  - `pub struct RunRequest<'a> { pub code: &'a str, pub limits: &'a Limits, pub cancel: CancelToken }`
  - `pub struct RunReport { pub outcome: Outcome, pub value: Option<String>, pub console: String, pub error: Option<ScriptError>, pub duration: Duration, pub compute: Duration, pub tool_calls: Vec<ToolCallRecord> }`. `value` is JSON text.
  - `pub enum Outcome { Ok, ScriptError, LimitMemory, LimitCompute, LimitTime, LimitCalls, LimitOutput, Cancelled, InternalError }` with `Outcome::code(&self) -> &'static str` giving the spec's names (`ok`, `script_error`, `limit_memory`, ...).
  - `pub struct ScriptError { pub name: String, pub message: String, pub line: Option<u32>, pub column: Option<u32> }`
  - `pub struct Limits { pub memory_mb: u64, pub compute_ms: u64, pub timeout_ms: u64, pub max_tool_calls: u32, pub max_output_bytes: usize, pub max_code_bytes: usize, pub max_concurrent_runs: usize }` with `Default` giving 64, 2000, 60000, 50, 1048576, 262144, 4.
  - `pub struct CancelToken` (`Clone`, `Default`), `cancel(&self)`, `is_cancelled(&self) -> bool`
  - `pub trait ToolHost` with the signature shown in Task 3, its types (`ToolFailure`, `FailureKind`, `Interrupted`, `ToolCallRecord`, `CallOutcome`), `pub struct RunClock` with `remaining(&self) -> Duration` and `cancel(&self) -> &CancelToken`, and `pub struct NoTools`. In this task the host answers every `call-tool` with `unknown-tool` and never calls the `ToolHost`.
  - Test helper `common::engine() -> &'static Engine` (one engine per test binary, in a `OnceLock`) and `common::run(code: &str) -> RunReport` with default limits and `NoTools`.

- [ ] **Step 1: Confirm the two downloads are approved, then add the target**

Run: `rustup target add wasm32-wasip2`
Expected: the target is listed by `rustup target list --installed`.

- [ ] **Step 2: Write the failing test** in `sandbox/tests/engine.rs`

```rust
#[test]
fn runs_a_script_and_returns_its_value() {
    let report = common::run("return 1 + 1;");
    assert_eq!(report.outcome, Outcome::Ok);
    assert_eq!(report.value.as_deref(), Some("2"));
}
```

- [ ] **Step 3: Create the crates so the test compiles and fails**

Root `Cargo.toml`: `members = ["gateway", "scanner", "sandbox"]`, `exclude = ["sandbox/guest"]`, and `[profile.dev.package.cranelift-codegen] opt-level = 3`, `[profile.dev.package.regalloc2] opt-level = 3` (a debug-built compiler takes many seconds per test binary).

`sandbox/guest/Cargo.toml`: its own `[workspace]` table, `crate-type = ["cdylib"]`, dependencies `rquickjs = "0.15.0"` and `wit-bindgen = "0.64.1"`, release profile with `opt-level = "s"`, `lto = true`, `panic = "abort"`. Commit its `Cargo.lock`.

`sandbox/build.rs`: runs `cargo build --release --target wasm32-wasip2 --manifest-path guest/Cargo.toml --target-dir $OUT_DIR/guest`, with `RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`, and `CARGO_TARGET_DIR` removed from the child's environment. It prints `cargo:rustc-env=SANDBOX_GUEST_WASM=<path to the .wasm>` and `cargo:rerun-if-changed` for `guest/src`, `guest/Cargo.toml`, `guest/Cargo.lock`, and `wit`. On failure it prints the child's stderr and the two setup commands from the README.

Run: `cargo test -p sandbox --test engine`
Expected: FAIL. The test compiles and `Engine::run` returns `Outcome::InternalError` from a stub.

- [ ] **Step 4: Implement the guest `run` and the host `Engine`**

Guest: create a QuickJS runtime and a context with the language built-ins only, wrap the code as `(async () => {\n<code>\n})()`, drive the job queue until it is empty, and return `JSON.stringify` of the settled value.
Host: `Engine::new` builds a wasmtime `Engine` and compiles `include_bytes!(env!("SANDBOX_GUEST_WASM"))` once. `Engine::run` makes a new `Store`, links WASI with an empty context (no arguments, no environment, no preopened folder, no inherited stdio, no network), instantiates, and calls `run`.

- [ ] **Step 5: Run the test**

Run: `cargo test -p sandbox --test engine`
Expected: PASS, 1 test.

- [ ] **Step 6: If the guest cannot be built, stop**

Try in this order: the component on `wasm32-wasip2` as above; then a core module on `wasm32-wasip1` with a hand-written interface that carries the same three functions. A switch to the second form is a ruling in the ledger. If both fail, stop the plan and report the errors and the options to the owner.

- [ ] **Step 7: Run the gate and commit**

```bash
git add Cargo.toml Cargo.lock sandbox
git commit -m "feat(sandbox): run a script in QuickJS on WebAssembly"
```

---

### Task 2: Script surface

**Files:**
- Create: `sandbox/guest/src/prelude.js`
- Modify: `sandbox/guest/src/lib.rs`, `sandbox/src/engine.rs`
- Test: `sandbox/tests/engine.rs`, `sandbox/tests/limits.rs`

**Interfaces:**
- Consumes: Task 1.
- Produces: `RunReport.console` holds one line per console call, as `<text>\n`, with `warn`, `error`, and `debug` lines prefixed `[warn] `, `[error] `, `[debug] `. `RunReport.error` is set for `Outcome::ScriptError`.

- [ ] **Step 1: Write the failing tests**

In `engine.rs`:

| Test | Script | Assert |
|---|---|---|
| `await_works_in_the_body` | `const x = await Promise.resolve(20); return x + 1;` | value `21` |
| `no_return_gives_null` | `const a = 1;` | value `null` |
| `returns_objects_as_json` | `return { a: [1, "x", null] };` | value parses to `{"a":[1,"x",null]}` |
| `console_is_captured` | `console.log("a", 1, {b:2}); console.warn("w"); return 0;` | console `a 1 {"b":2}\n[warn] w\n` |
| `a_thrown_error_reports_name_message_and_line` | `const a = 1;\nconst b = 2;\nthrow new TypeError("boom");` | `ScriptError`, name `TypeError`, message `boom`, line `Some(3)`, column `is_some()` |
| `a_syntax_error_reports_its_line` | `const a = 1;\nconst = ;` | `ScriptError`, name `SyntaxError`, line `Some(2)` |
| `a_thrown_value_that_is_not_an_error` | `throw "plain";` | `ScriptError`, name `Error`, message `plain` |
| `a_promise_that_never_settles_is_an_error` | `await new Promise(() => {});` | `ScriptError`, name `NeverSettled` |
| `a_result_that_is_not_json_is_an_error` | `return 10n;` and `const a = {}; a.a = a; return a;` | `ScriptError`, name `ResultNotJson` |
| `date_and_random_work` | `return [typeof Date.now(), Math.random() < 1];` | value `["number",true]` |
| `text_outside_ascii_round_trips` | `console.log("héllo 日本"); return "→";` | console `héllo 日本\n`, value `"→"` |

In `limits.rs`, one test `the_script_has_no_way_out`. Each script returns `typeof` or catches the error, and the test asserts the value:

- `typeof require`, `typeof process`, `typeof fetch`, `typeof setTimeout`, `typeof setInterval`, `typeof std`, `typeof os`, `typeof WebAssembly`: each is `"undefined"`.
- `return Object.getOwnPropertyNames(globalThis).filter(n => n.startsWith("_"));` gives `[]`. The prelude leaves no helper behind.
- `try { await import("fs"); return "loaded"; } catch (e) { return "refused"; }` gives `"refused"`.
- `return Object.keys(globalThis).sort();` gives exactly `["console"]`. Task 3 changes the expected list to `["ToolError","console","tools"]`.

- [ ] **Step 2: Run to see them fail**

Run: `cargo test -p sandbox --test engine --test limits`
Expected: FAIL in each new test.

- [ ] **Step 3: Implement**

`prelude.js` runs before the script and defines `console` (five methods; a string argument is printed as it is, any other value through `JSON.stringify`, with `String(value)` as the fallback; arguments joined by one space), then deletes its own helper globals. The host import `console` appends to the report. The guest maps an exception to `script-failure`: `name` and `message` from the error object, the line and column of the first stack frame that lies in the script, with the wrapper's one line subtracted.

- [ ] **Step 4: Run the tests**

Run: `cargo test -p sandbox --test engine --test limits`
Expected: PASS.

- [ ] **Step 5: Run the gate and commit**

```bash
git commit -am "feat(sandbox): define what a script can see and return"
```

---

### Task 3: Tool calls

**Files:**
- Modify: `sandbox/guest/src/prelude.js`, `sandbox/guest/src/lib.rs`, `sandbox/src/engine.rs`
- Test: `sandbox/tests/engine.rs`, `sandbox/tests/common/mod.rs`

**Interfaces:**
- Consumes: Tasks 1 and 2.
- Produces the behaviour of:
  ```rust
  pub trait ToolHost: Send {
      /// Blocks until the tool answers, the run's total time ends, or the run is cancelled.
      fn call_tool(&mut self, name: &str, args: &serde_json::Value, until: &RunClock)
          -> Result<Result<serde_json::Value, ToolFailure>, Interrupted>;
  }
  pub struct ToolFailure { pub kind: FailureKind, pub message: String }
  pub enum FailureKind { ToolError, RpcError, UnknownTool }   // code(): "tool_error", "rpc_error", "unknown_tool"
  pub enum Interrupted { Cancelled, TimedOut }
  pub struct ToolCallRecord { pub tool: String, pub outcome: CallOutcome, pub duration: Duration }
  pub enum CallOutcome { Ok, ToolError, RpcError, UnknownTool, Cancelled }   // code() as in the spec
  pub struct NoTools;   // every call fails with UnknownTool
  ```
  Task 1 declared these types. This task gives them their behaviour. `RunClock::remaining` returns `timeout_ms` minus the time since the run began.
- Test helper `common::FakeTools`: a `ToolHost` built from closures by name, which records every call it receives as `(name, args)`.

- [ ] **Step 1: Write the failing tests** in `engine.rs`

| Test | Setup and script | Assert |
|---|---|---|
| `a_tool_call_returns_the_tools_value` | tool `add` returns `{"sum": 3}`; `const r = await tools.add({a:1,b:2}); return r.sum;` | value `3`; the fake got `("add", {"a":1,"b":2})`; one record `add`, `Ok` |
| `calls_run_in_order` | `await tools.a({}); await tools.b({}); return 0;` | the fake's call list is `a`, `b` |
| `a_name_that_is_not_an_identifier_works` | `return await tools["get-item"]({id: 1});` | the fake got `get-item` |
| `no_arguments_means_an_empty_object` | `return await tools.ping();` | the fake got `("ping", {})` |
| `a_tool_error_throws_a_tool_error` | tool fails with `ToolError`, message `Blocked by gateway policy: no`; script catches and returns `[e instanceof ToolError, e.name, e.tool, e.kind, e.message]` | `[true,"ToolError","x","tool_error","Blocked by gateway policy: no"]` |
| `an_rpc_error_and_an_unknown_tool_throw_too` | two calls, each caught, returning `e.kind` | `["rpc_error","unknown_tool"]`; records `RpcError`, `UnknownTool` |
| `an_uncaught_tool_error_ends_the_run` | tool fails, no `catch` | `ScriptError`, name `ToolError`, message as sent |
| `arguments_must_be_plain_json` | for each of `10n`, `() => 1`, `new Map()`, `undefined` inside an object, a cycle, `NaN`: `try { await tools.x({v: VALUE}); return "sent"; } catch (e) { return e.name; }` | `"TypeError"` each time; the fake got no call |
| `the_tools_object_is_not_a_promise` | `return typeof tools.then;` | `"undefined"` |

Also change the expected list in `the_script_has_no_way_out` (Task 2) to `["ToolError","console","tools"]`.

- [ ] **Step 2: Run to see them fail**

Run: `cargo test -p sandbox --test engine`
Expected: FAIL in each new test.

- [ ] **Step 3: Implement**

`prelude.js`: `class ToolError extends Error` with `tool` and `kind`; `tools` is a `Proxy` whose `get` returns an async function for every string key except `then`. The function checks the arguments (null, booleans, finite numbers, strings, arrays, and objects whose prototype is `Object.prototype` or `null`, all the way down), sends them as JSON text through the host import, and parses the answer or throws.
Host: the `call-tool` import calls the `ToolHost`, times the call, and pushes a `ToolCallRecord`. `Err(Interrupted)` stops the run (Task 4 wires the outcome).

- [ ] **Step 4: Run the tests**

Run: `cargo test -p sandbox --test engine`
Expected: PASS.

- [ ] **Step 5: Run the gate and commit**

```bash
git commit -am "feat(sandbox): let a script call tools through the host"
```

---

### Task 4: Limits, cancel, and isolation

**Files:**
- Create: `sandbox/src/watch.rs`
- Modify: `sandbox/src/engine.rs`, `sandbox/guest/src/lib.rs`
- Test: `sandbox/tests/limits.rs`

**Interfaces:**
- Produces: `pub struct RunClock` with `remaining(&self) -> Duration` (total time left), `cancel(&self) -> &CancelToken`, `compute_used(&self) -> Duration`. `Engine::run` fills `RunReport.duration` and `RunReport.compute`.

The algorithm, since tests do not fix it:

- The engine owns one ticker thread that calls `increment_epoch()` every 10 ms. It ends when the last `Engine` clone drops.
- Each run sets an epoch deadline of 2 ticks and an `epoch_deadline_callback`. The callback reads the clock: cancelled gives `Cancelled`; total time over `timeout_ms` gives `LimitTime`; compute time over `compute_ms` gives `LimitCompute`; otherwise the run goes on for 2 more ticks. Compute time is the total time minus the time spent inside `call-tool`.
- A stop is a trap. The host stores the reason in the store's state before it traps, and `Engine::run` reads it afterwards. A script cannot catch a trap.
- `call-tool` stops the run with `LimitCalls` on call `max_tool_calls + 1`, before the host is asked. It maps `Interrupted::Cancelled` to `Cancelled` and `Interrupted::TimedOut` to `LimitTime`.
- The `console` import and the returned value count against `max_output_bytes`. Past it, the run stops with `LimitOutput`.
- Memory: a `ResourceLimiter` caps linear memory at `memory_mb` and records a refusal. A run with a recorded refusal has the outcome `LimitMemory`, whatever the script did next.
- A script over `max_code_bytes` does not start. The outcome is `ScriptError` with the name `CodeTooLarge`.
- A trap with no stored reason and no memory refusal is `ScriptError` with the name `Trap` and the trap's kind as the message. `InternalError` is for a host fault such as a failed instantiation.
- Console output up to a stop stays in the report.

- [ ] **Step 1: Write the failing tests** in `limits.rs`

Each test uses small limits so it is fast: `compute_ms = 200`, `timeout_ms = 1000`, `memory_mb = 16` unless stated.

| Test | Script or setup | Assert |
|---|---|---|
| `an_endless_loop_ends_at_the_compute_limit` | `while (true) {}` | `LimitCompute`; `duration` under 300 ms (`compute_ms` + 100) |
| `a_limit_cannot_be_caught` | `try { while (true) {} } catch (e) {} finally { while (true) {} }` and `for (;;) { try { await tools.x({}); } catch (e) {} }` with `max_tool_calls = 3` | `LimitCompute`; `LimitCalls` with exactly 3 records |
| `a_slow_regular_expression_counts_as_compute` | `/(a+)+$/.test("a".repeat(40) + "b")` | `LimitCompute` |
| `waiting_for_a_tool_is_not_compute` | tool sleeps 400 ms; `await tools.slow({}); return 1;` | `Ok`; `compute` under 200 ms; `duration` at least 400 ms |
| `the_total_time_limit_ends_a_waiting_run` | tool waits on `until.remaining()` then returns `Err(Interrupted::TimedOut)` | `LimitTime`; record `Cancelled` |
| `a_memory_bomb_ends_at_the_memory_limit` | `const a = []; for (;;) a.push(new Array(100000).fill("x"));` | `LimitMemory` |
| `a_tool_result_larger_than_memory_ends_the_run` | tool returns a 32 MB string | `LimitMemory` |
| `deep_recursion_ends_with_an_error` | `const f = () => f(); f();` | outcome is `ScriptError` |
| `too_much_console_output_stops_the_run` | `max_output_bytes = 1000`; `for (;;) console.log("x".repeat(100));` | `LimitOutput`; `console.len() <= 1000` |
| `a_return_value_that_is_too_large` | `max_output_bytes = 1000`; `return "x".repeat(5000);` | `LimitOutput`; `value` is `None` |
| `a_script_that_is_too_large_does_not_start` | `max_code_bytes = 10`; a longer script | `ScriptError`, name `CodeTooLarge` |
| `cancel_stops_a_running_script` | another thread cancels after 50 ms; `while (true) {}` with `compute_ms = 5000` | `Cancelled`; `duration` under 150 ms |
| `console_output_before_a_stop_is_kept` | `console.log("before"); while (true) {}` | console `before\n` |
| `runs_do_not_share_state` | run 1: `globalThis.leak = 42; Object.prototype.bad = 1; return 0;` run 2: `return [typeof leak, ({}).bad === undefined];` | run 2 value `["undefined",true]` |
| `runs_at_the_same_time_do_not_meet` | 4 threads, each `globalThis.id = N; await tools.wait({}); return id;` | each returns its own `N` |
| `the_engine_survives_every_stop` | run each stopping script above, then `return 7;` on the same engine | `Ok`, value `7` |

A release-only speed test, ignored in debug runs:

```rust
#[test]
#[ignore = "run with --release"]
fn a_small_run_takes_under_50_ms() {
    let engine = common::engine();
    common::run("return 0;");                       // warm up
    let started = Instant::now();
    for _ in 0..20 { assert_eq!(common::run("return 1 + 1;").outcome, Outcome::Ok); }
    assert!(started.elapsed() / 20 < Duration::from_millis(50));
}
```

- [ ] **Step 2: Run to see them fail**

Run: `cargo test -p sandbox --test limits`
Expected: FAIL. The loop tests must be watched with a timeout: `timeout 120 cargo test ...`.

- [ ] **Step 3: Implement** the algorithm above.

- [ ] **Step 4: Run the tests**

Run: `cargo test -p sandbox --test limits` and `cargo test -p sandbox --release --test limits -- --ignored`
Expected: PASS for both.

- [ ] **Step 5: Run the gate and commit**

```bash
git commit -am "feat(sandbox): cap memory, time, calls, and output of a run"
```

---

### Task 5: Config and the `run` command

**Files:**
- Create: `sandbox/src/config.rs`, `sandbox/src/main.rs`, `sandbox/README.md`
- Test: `sandbox/tests/cli.rs`, unit tests in `config.rs`

**Interfaces:**
- Produces:
  ```rust
  pub struct SandboxConfig { pub limits: Limits, pub tools: ToolsSection, pub log: LogSection, pub scan: ScanSection }
  pub struct ToolsSection { pub name: String, pub hide_others: bool, pub api_max_bytes: usize }   // "run_code", false, 32768
  pub struct LogSection { pub path: PathBuf, pub code: bool }                                     // "sandbox-runs.jsonl", true
  pub struct ScanSection { pub disable: Vec<String>, pub allow: Vec<String>, pub rules: Vec<scanner::CustomRule> }
  impl SandboxConfig { pub fn load(path: Option<&Path>) -> anyhow::Result<SandboxConfig> }
  ```
  Every table rejects unknown keys. A relative `log.path` is resolved against the folder of the config file, as the gateway does for its audit path. `tools.name` must match `[a-zA-Z_][a-zA-Z0-9_]*`. Each limit must be above zero.
- Command line: `mcp-sandbox run [--config FILE] SCRIPT`. The value goes to stdout as one line of JSON. Console output and errors go to stderr. Exit codes: 0 success, 1 a script error or a limit, 2 a usage or start error.

- [ ] **Step 1: Write the failing tests**

`config.rs`: `defaults_match_the_spec` (every default value from the spec's config block), `reads_every_key`, `rejects_an_unknown_key` (one case per table), `rejects_a_zero_limit`, `rejects_a_tool_name_that_is_not_an_identifier`, `a_relative_log_path_is_relative_to_the_config_file`.

`cli.rs`:

| Test | Assert |
|---|---|
| `run_prints_the_value` | script `return {a: 1};` gives stdout `{"a":1}\n`, exit 0 |
| `run_sends_console_output_to_stderr` | stderr holds `hello`, stdout holds the value only |
| `run_exits_1_on_a_script_error` | stderr holds `TypeError: boom (line 1, column `; stdout empty; exit 1 |
| `run_exits_1_on_a_limit` | config with `compute_ms = 100`; stderr holds `limit_compute`; exit 1 |
| `run_exits_2_for_a_missing_file_and_a_bad_config` | exit 2 both times; stderr starts with `mcp-sandbox: ` |
| `a_tool_call_without_a_server_is_unknown` | `try { await tools.x({}) } catch (e) { return e.kind }` gives `"unknown_tool"` |

- [ ] **Step 2: Run to see them fail**

Run: `cargo test -p sandbox`
Expected: FAIL to compile, since `config` and the binary are missing.

- [ ] **Step 3: Implement** `config.rs` and the `run` subcommand with clap.

- [ ] **Step 4: Run the tests**

Run: `cargo test -p sandbox`
Expected: PASS.

- [ ] **Step 5: Write `sandbox/README.md`**: what the sandbox is, the one-time setup (`rustup target add wasm32-wasip2`; the first build downloads the WASI SDK), the `run` command, the script rules, the limits table.

- [ ] **Step 6: Run the gate and commit**

```bash
git add sandbox && git commit -m "feat(sandbox): add the config file and the run command"
```

Milestone 1 ends here.

---

### Task 6: Typed API

**Files:**
- Create: `sandbox/src/tools.rs`, `sandbox/src/api.rs`
- Test: unit tests in both files

**Interfaces:**
- Produces:
  ```rust
  pub struct Tool { pub name: String, pub description: Option<String>, pub input_schema: Value, pub output_schema: Option<Value> }
  impl Tool { pub fn from_listing(entry: &Value) -> Option<Tool> }      // an entry of a `tools/list` result
  pub struct ToolList { /* ordered, unique by name */ }
  impl ToolList { pub fn new(tools: Vec<Tool>) -> ToolList; pub fn contains(&self, name: &str) -> bool; pub fn iter(&self) -> impl Iterator<Item = &Tool> }
  /// What a script gets from a tool result: `structuredContent`, or the text items joined by "\n".
  pub fn script_value(result: &Value) -> Result<Value, ToolFailure>;    // `isError: true` gives ToolError with that text
  pub struct Api { pub text: String, pub shortened: bool }
  pub fn typescript_api(tools: &ToolList, max_bytes: usize) -> Api;
  ```

Rules for the generator:
- Output form: `declare const tools: {` + one member per tool + `};`. A member is a doc comment, then `name(args: <type>): Promise<<type>>;`.
- A name that matches `[A-Za-z_$][A-Za-z0-9_$]*` is written bare. Any other name is written as a JSON string literal. The same rule holds for property names.
- Schema to type: `string`, `number` (also for `integer`), `boolean`, `null`; `array` gives `<items>[]` with brackets around a union; `object` with `properties` gives `{ a: T; b?: U }` by `required`; `enum` and `const` give JSON literals joined by ` | `; `anyOf` and `oneOf` give a union; a `type` array gives a union. Anything else, a `$ref` included, gives `unknown`. A schema nested deeper than 8 levels gives `unknown`.
- `args` of a tool with no properties is `{}`. The return type is from `output_schema`, else `unknown`.
- A description becomes a `/** ... */` comment. In it, `*/` is written `*\/`, each line break starts a new ` * ` line, and other control characters are removed. A property description is a comment on the line above the property.
- Short form, used for all tools when the full text is over `max_bytes`: `/** <first line of the description> */ name(args: object): Promise<unknown>;`, and `shortened` is true.

- [ ] **Step 1: Write the failing tests**

`api.rs`: one test per rule above, each comparing the exact generated text for one small tool. Named: `basic_types`, `required_and_optional_properties`, `arrays_and_unions`, `enum_and_const`, `nested_objects`, `unknown_schema_parts`, `a_schema_nested_too_deep`, `return_type_from_the_output_schema`, `a_tool_with_no_properties`, `the_short_form_past_the_size_limit`.

Three security tests:

```rust
#[test]
fn a_description_cannot_end_its_comment() {
    let api = api_for(tool("t", "ok */ evil(): void; /* x", json!({"type": "object"})));
    assert!(!api.text.contains("*/ evil"));
    assert_eq!(api.text.matches("*/").count(), 1);          // only the real end of the comment
}
#[test]
fn a_property_description_cannot_end_its_comment() { /* same check, on a property */ }
#[test]
fn a_name_with_quotes_backslashes_or_line_breaks_stays_one_member() {
    for name in ["a\"b", "a\\b", "a\nb(): void; evil", "a-b", "1abc", "класс"] {
        let api = api_for(tool(name, "d", json!({"type":"object","properties":{name:{"type":"string"}}})));
        assert_eq!(api.text.lines().filter(|l| l.contains("Promise<")).count(), 1, "{name:?}");
        assert!(api.text.contains(&serde_json::to_string(name).unwrap()), "{name:?}");
    }
}
```

`tools.rs`: `script_value_prefers_structured_content`, `script_value_joins_text_items`, `script_value_drops_items_that_are_not_text`, `script_value_of_an_error_result_is_a_tool_error` (message is the text), `a_listing_entry_without_a_name_is_skipped`, `a_tool_list_keeps_the_first_of_two_equal_names`.

- [ ] **Step 2: Run to see them fail**

Run: `cargo test -p sandbox --lib`
Expected: FAIL to compile.

- [ ] **Step 3: Implement** `tools.rs` and `api.rs`.

- [ ] **Step 4: Run the tests**

Run: `cargo test -p sandbox --lib`
Expected: PASS.

- [ ] **Step 5: Run the gate and commit**

```bash
git add sandbox && git commit -m "feat(sandbox): generate a typed API from the tool list"
```

---

### Task 7: Run log

**Files:**
- Create: `sandbox/src/log.rs`
- Test: unit tests in `log.rs`

**Interfaces:**
- Consumes: `RunReport`, `Outcome::code`, `CallOutcome::code`, `LogSection`, `ScanSection`.
- Produces:
  ```rust
  pub struct RunLog { /* file handle, scanner, settings */ }
  impl RunLog {
      pub fn open(log: &LogSection, scan: &ScanSection) -> anyhow::Result<RunLog>;   // a bad scan rule fails here
      /// The JSON line for one run, without the line break.
      pub fn line(&self, run: u64, code: &str, report: &RunReport, now: DateTime<Utc>) -> String;
      pub fn append(&mut self, line: &str) -> std::io::Result<()>;
  }
  ```
  Keys in this order: `ts` (UTC, milliseconds, `Z`), `run` (`r-` + six digits), `outcome`, `duration_ms`, `compute_ms`, `code_sha256` (hex, of the code as received), `code` (absent when `log.code` is false), `tool_calls` (array of `{tool, outcome, duration_ms}`).

- [ ] **Step 1: Write the failing tests**

- `a_record_has_the_spec_fields`: a fixed report and time give the exact line from the spec's example shape.
- `the_code_is_redacted_but_the_hash_is_of_the_original`: code holds a token built at run time; the line holds `[REDACTED:github_token]`, not the token; `code_sha256` equals the hash of the original code.
- `the_code_is_left_out_when_the_config_says_so`.
- `a_custom_scan_rule_applies`, `an_allowed_value_is_kept`, `a_bad_scan_rule_fails_open`.
- `no_error_text_and_no_tool_data_reach_the_record`: the report has an error with the message `MARKER-ERROR`, console text `MARKER-CONSOLE`, and a value `MARKER-VALUE`; the code does not hold them; the line holds none of the three.
- `append_writes_one_line_per_record`.

- [ ] **Step 2: Run to see them fail**

Run: `cargo test -p sandbox --lib log`
Expected: FAIL to compile.

- [ ] **Step 3: Implement** with `sha2`, `chrono`, and a `scanner::Scanner` over all three groups.

- [ ] **Step 4: Run the tests**

Run: `cargo test -p sandbox --lib log`
Expected: PASS.

- [ ] **Step 5: Run the gate and commit**

```bash
git add sandbox && git commit -m "feat(sandbox): write one log record per run"
```

---

### Task 8: Proxy core, part 1: pass-through and the tool list

**Files:**
- Create: `sandbox/src/server.rs`
- Test: unit tests in `server.rs`

**Interfaces:**
- Consumes: `mcp_gateway::message::{Message, Kind, Id, result_reply, tool_error_reply, rpc_error_reply, cancelled_notification, with_id, INVALID_REQUEST, SERVER_EXITED}`, `ToolList`, `typescript_api`, `SandboxConfig`.
- Produces:
  ```rust
  pub enum Event {
      FromClient(String), ClientClosed, FromChild(String), ChildClosed,
      ToolCall { run: u64, name: String, args: Value },     // from a run thread
      ToolCallAbandoned { run: u64 },                        // the run stopped waiting
      RunDone { run: u64, report: RunReport },
  }
  pub enum Action {
      ToClient(String), ToChild(String), Warn(String),
      StartRun { run: u64, code: String },
      AnswerToolCall { run: u64, answer: Result<Result<Value, ToolFailure>, Interrupted> },
      CancelRun { run: u64 },
      Log { run: u64, code: String, report: RunReport },
  }
  pub struct Proxy { /* state */ }
  impl Proxy { pub fn new(config: &SandboxConfig) -> Proxy; pub fn handle(&mut self, event: Event) -> Vec<Action> }
  ```
  The core does no I/O and starts no thread, like the gateway's `Core`.

Behaviour in this task:
- Any line that is not named below passes through: `FromClient` gives `ToChild(raw)`, `FromChild` gives `ToClient(raw)`. Lines that are not JSON pass too.
- A client request whose id is a string that starts with `mcp-sandbox:` is refused with `INVALID_REQUEST` and does not reach the child.
- The core watches the client's `initialize` request and the child's answer. `capabilities.tools` absent means the sandbox is off for the session: one `Warn`, and everything passes through from then on.
- After the client's `notifications/initialized` passes, the core sends `tools/list` with the id `mcp-sandbox:1`, follows `nextCursor` with further ids, and builds the `ToolList`. A tool with the sandbox's tool name is left out, with one `Warn`.
- The child's `notifications/tools/list_changed` passes to the client and starts a new listing. The list is "not ready" until it ends.
- A client `tools/list`:
  - with `hide_others`: the core answers it itself with the one `run_code` entry, once the list is ready. Nothing goes to the child.
  - otherwise: it goes to the child. The answer is held until the list is ready, then changed: the entry with the sandbox's tool name is removed from every page, and the `run_code` entry is put first on the page whose request had no `cursor`. A page that needs no change passes byte for byte.
- The `run_code` entry: `name` from the config, `inputSchema` `{"type":"object","properties":{"code":{"type":"string"}},"required":["code"],"additionalProperties":false}`, and a description made of a fixed text plus the typed API. The fixed text says: the code is the body of an async function; `return` gives the result; call tools with `await tools.name(args)`; a failed call throws a `ToolError` with `kind` and `message`; calls run one at a time; there is no `import`, `require`, `fetch`, or `setTimeout`.
- An error answer or a malformed answer to the sandbox's own `tools/list` gives an empty list and one `Warn`.

- [ ] **Step 1: Write the failing tests** (events in, actions out; helpers `proxy()`, `proxy_with(toml)`, `initialize(&mut proxy)` that plays the handshake with a tools capability, and `list_answer(id, names)`)

`passes_other_messages_both_ways_byte_for_byte` (a request, a response, a notification, a server request, a batch, a line that is not JSON, with odd spacing kept), `refuses_a_client_id_in_the_sandbox_namespace`, `lists_tools_after_initialized` (action `ToChild` with id `mcp-sandbox:1`), `follows_the_cursor_across_pages`, `adds_run_code_to_the_first_page_only`, `a_page_with_nothing_to_change_passes_byte_for_byte`, `hides_a_tool_with_the_sandbox_name_and_warns`, `hide_others_answers_without_the_child`, `holds_a_client_listing_until_the_list_is_ready`, `the_description_holds_the_typed_api`, `the_tool_name_comes_from_the_config`, `relists_after_a_list_change`, `stays_off_without_a_tools_capability` (no own `tools/list`, client listing unchanged, one `Warn`), `an_error_to_the_own_listing_gives_an_empty_list`, `the_own_listing_answer_does_not_reach_the_client`.

- [ ] **Step 2: Run to see them fail**

Run: `cargo test -p sandbox --lib server`
Expected: FAIL to compile.

- [ ] **Step 3: Implement** `Proxy::new` and the behaviour above. `Event::ToolCall`, `ToolCallAbandoned`, and `RunDone` return no actions yet.

- [ ] **Step 4: Run the tests**

Run: `cargo test -p sandbox --lib server`
Expected: PASS.

- [ ] **Step 5: Run the gate and commit**

```bash
git add sandbox && git commit -m "feat(sandbox): proxy MCP and add run_code to the tool list"
```

---

### Task 9: Proxy core, part 2: runs

**Files:**
- Modify: `sandbox/src/server.rs`
- Test: unit tests in `server.rs`

**Interfaces:**
- Consumes: Task 8, `script_value`, `RunReport`.
- Produces: the full behaviour of `Proxy::handle`.

Behaviour:
- A client `tools/call` with the sandbox's tool name is owned by the core. Its arguments must be an object with exactly one member, `code`, a string. Otherwise the answer is a tool error (`isError: true`) and no run starts.
- A valid call gets the next run number (from 1). It starts when the list is ready and fewer than `max_concurrent_runs` runs are active. Until then it waits in arrival order. Start is `StartRun { run, code }`.
- `Event::ToolCall`: a name that is not in the list, or is the sandbox's own tool name, is answered at once with `Ok(Err(UnknownTool))`, message `no tool named "<name>"`. Otherwise the core sends `tools/call` to the child with a fresh `mcp-sandbox:<n>` id and remembers which run waits.
- The child's answer to that id: a JSON-RPC error gives `Ok(Err(RpcError))` with the error's `message`; a result goes through `script_value`. The answer never goes to the client.
- `Event::ToolCallAbandoned`: the core sends `notifications/cancelled` for the inner id to the child and forgets the id.
- An answer from the child with an `mcp-sandbox:` id that nobody waits for is dropped.
- A client `notifications/cancelled` whose `requestId` belongs to a waiting or active run does not go to the child. A waiting run is removed. An active run gets `CancelRun`, and its inner call in flight, if any, gets `notifications/cancelled` at the child and `AnswerToolCall` with `Err(Interrupted::Cancelled)`. Every other cancel notification passes through.
- `Event::RunDone`: one `Log` action always. A reply to the client unless the run was cancelled by the client:
  - `Ok`: `content` is one text item with the value, then one text item `console:\n<console>` when the console is not empty.
  - `ScriptError`: `isError: true`, text `<name>: <message> (line L, column C)`; the position part is left out when the engine gave none. Console item as above.
  - a limit: `isError: true`, text `The run stopped: <outcome code>.` Console item as above.
  - `InternalError`: `isError: true`, text `The sandbox failed to run the script.`
- `ChildClosed`: every active run gets `CancelRun`, every inner call in flight gets `Err(Interrupted::Cancelled)`, and every `run_code` request without an answer gets a JSON-RPC error with `SERVER_EXITED`.
- `ClientClosed`: every active run gets `CancelRun`.

- [ ] **Step 1: Write the failing tests**

`a_run_starts_for_a_valid_call`, `a_call_with_bad_arguments_is_a_tool_error_and_starts_nothing` (no `code`; `code` is a number; an extra member; arguments missing), `runs_wait_for_the_tool_list`, `runs_past_the_concurrency_limit_wait_in_order`, `an_inner_call_goes_to_the_child_with_a_sandbox_id`, `an_inner_answer_goes_to_the_run_and_not_to_the_client`, `an_inner_tool_error_and_rpc_error_are_failures`, `a_call_to_an_unlisted_tool_sends_nothing`, `a_script_cannot_call_run_code`, `inner_answers_reach_the_right_run` (two runs, answers in reverse order), `a_late_inner_answer_is_dropped`, `an_abandoned_call_is_cancelled_at_the_child`, `a_client_cancel_stops_the_run_and_its_inner_call`, `a_client_cancel_of_a_waiting_run_removes_it`, `a_cancel_for_another_request_passes_through`, `a_cancelled_run_gets_no_reply_but_a_log_record`, `the_reply_holds_the_value_and_the_console`, `the_reply_for_a_script_error_names_it_and_its_position`, `the_reply_for_a_limit_names_the_limit`, `child_exit_ends_runs_and_answers_open_calls`, `a_finished_run_frees_a_slot_for_a_waiting_one`.

- [ ] **Step 2: Run to see them fail**

Run: `cargo test -p sandbox --lib server`
Expected: FAIL in each new test.

- [ ] **Step 3: Implement.**

- [ ] **Step 4: Run the tests**

Run: `cargo test -p sandbox --lib server`
Expected: PASS.

- [ ] **Step 5: Run the gate and commit**

```bash
git commit -am "feat(sandbox): run scripts and route their tool calls"
```

---

### Task 10: Runtime and the serve command

**Files:**
- Create: `sandbox/src/runtime.rs`
- Modify: `sandbox/src/main.rs`, `sandbox/tests/common/mod.rs`
- Test: `sandbox/tests/server.rs`

**Interfaces:**
- Consumes: `Proxy`, `Engine`, `RunLog`, `mcp_gateway::framing::{LineReader, LineWriter}`.
- Produces: `pub async fn serve(config: SandboxConfig, command: Vec<String>) -> anyhow::Result<i32>` and the command line form `mcp-sandbox [--config FILE] -- <server command>`.
- Test helper `common::Session`: starts `mcp-sandbox` in front of a command, with `send(&Value)`, `recv() -> Value`, `request(method, params) -> Value`, `initialize()`, `call_run_code(code) -> Value`, and `finish() -> Finished { status, stderr, log_lines }`. `common::fake_server() -> PathBuf` and `common::gateway() -> PathBuf` build the gateway package's binaries once with `cargo build -p mcp-gateway --bins` and return their paths next to the test binary's target folder.

Wiring:
- One tokio task per stream reads lines into an event channel. One task writes to each of stdout and the child's stdin.
- Each `StartRun` gets its own OS thread that calls `Engine::run`. Its `ToolHost` sends `Event::ToolCall`, then blocks on a `std::sync::mpsc` receiver with `recv_timeout(until.remaining())`. A timeout sends `Event::ToolCallAbandoned` and returns `Err(Interrupted::TimedOut)`.
- `AnswerToolCall` sends into that run's channel. `CancelRun` calls the run's `CancelToken`.
- `Log` builds the line with `RunLog::line` and appends it. A write error is a line on stderr, and the run's reply still goes out.
- Shutdown follows the gateway's runtime: when the client closes, close the child's stdin and wait for it with the same grace period; when the child exits, drain, then exit with the child's code. `SIGTERM` and `SIGINT` go to the child.
- The engine is built once, before the child starts. A failure is a start error with exit code 2.

- [ ] **Step 1: Write the failing tests** in `tests/server.rs`, with the gateway's `fake-mcp-server` as the child

| Test | Assert |
|---|---|
| `the_tool_list_gains_run_code` | 11 tools, `run_code` first, description holds `echo(args:` |
| `a_direct_tool_call_still_works` | `echo` with `hi` answers `hi` |
| `a_script_calls_a_tool` | `return await tools.echo({text: "hi"});` answers `"hi"` |
| `a_script_sees_tool_and_rpc_errors` | calls `tool_error` and `fail`, returns the two kinds and messages: `tool_error`/`bad input`, `rpc_error`/`boom` |
| `a_script_keeps_state_between_calls_of_one_run_only` | `counter` called 3 times in one script returns the server's counts; a global set in run 1 is absent in run 2 |
| `structured_content_reaches_the_script` | `raw` with `{"structuredContent": {"n": 5}, "content": []}`; script returns `r.n`; answer `5` |
| `a_limit_gives_an_error_result_and_the_server_goes_on` | config `compute_ms = 100`; `while(true){}` gives `isError` and `limit_compute`; the next call works |
| `cancel_stops_a_run_that_waits_for_a_slow_tool` | script awaits `slow`; the client cancels; no reply for that id; the log record says `cancelled`; a later call works |
| `the_run_log_has_one_record_per_run` | two runs give two lines with `r-000001`, `r-000002`, and tool call entries |
| `hide_others_leaves_one_tool` | config `hide_others = true`; list has only `run_code`; a script can still call `echo` |
| `child_exit_during_a_run_ends_the_sandbox` | script calls `crash`; the open request gets a JSON-RPC error; exit code is the child's (3) |
| `client_close_ends_the_child` | closing stdin ends both processes within 2 s |
| `stdout_holds_protocol_lines_only` | every stdout line parses as JSON-RPC in all tests above (checked in `finish`) |

- [ ] **Step 2: Run to see them fail**

Run: `cargo test -p sandbox --test server`
Expected: FAIL. The binary has no serve mode.

- [ ] **Step 3: Implement** `runtime.rs` and the serve path in `main.rs`.

- [ ] **Step 4: Run the tests**

Run: `cargo test -p sandbox --test server`
Expected: PASS.

- [ ] **Step 5: Run the gate and commit**

```bash
git add sandbox && git commit -m "feat(sandbox): serve run_code in front of an MCP server"
```

---

### Task 11: `run` with a server, and `api`

**Files:**
- Create: `sandbox/src/client.rs`
- Modify: `sandbox/src/main.rs`
- Test: `sandbox/tests/cli.rs`

**Interfaces:**
- Produces:
  ```rust
  pub struct ChildSession { /* process and pipes */ }
  impl ChildSession {
      /// Starts the command, sends `initialize` and `notifications/initialized`, and lists all tools.
      pub fn start(command: &[String], tool_name: &str) -> anyhow::Result<ChildSession>;
      pub fn tools(&self) -> &ToolList;
      pub fn close(self) -> anyhow::Result<()>;
  }
  impl ToolHost for ChildSession { /* one blocking `tools/call` per call; unknown names answered locally */ }
  ```
  It uses blocking std I/O. `clientInfo.name` is `mcp-sandbox`. It answers `ping` requests from the server and ignores other server requests and notifications while it waits.
- Command line: `mcp-sandbox run [--config FILE] SCRIPT -- <server command>` and `mcp-sandbox api [--config FILE] -- <server command>` (prints the typed API to stdout, exit 0).

- [ ] **Step 1: Write the failing tests** in `cli.rs`

`run_with_a_server_calls_its_tools` (script echoes through `fake-mcp-server`; stdout `"hi"\n`; exit 0), `run_with_a_server_reports_a_tool_error` (exit 1; stderr holds `ToolError: bad input`), `api_prints_the_typed_api` (stdout starts with `declare const tools: {` and holds `echo(args:`), `api_warns_when_the_short_form_is_used` (config `api_max_bytes = 50`; stderr holds a warning), `a_server_command_that_does_not_start_exits_2`, `a_server_with_no_tools_capability_gives_an_empty_api`.

- [ ] **Step 2: Run to see them fail**

Run: `cargo test -p sandbox --test cli`
Expected: FAIL in each new test.

- [ ] **Step 3: Implement** `client.rs` and the two command forms.

- [ ] **Step 4: Run the tests**

Run: `cargo test -p sandbox --test cli`
Expected: PASS.

- [ ] **Step 5: Run the gate and commit**

```bash
git add sandbox && git commit -m "feat(sandbox): run a script against a server and print the API"
```

---

### Task 12: End to end with the gateway, and docs

**Files:**
- Create: `sandbox/tests/gateway.rs`
- Modify: `sandbox/README.md`, `README.md`, `gateway/README.md`

**Interfaces:**
- Consumes: `common::Session`, `common::gateway()`, `common::fake_server()`.

- [ ] **Step 1: Write the test** in `tests/gateway.rs`

The chain is `mcp-sandbox -- mcp-gateway --config gateway.toml -- fake-mcp-server`. The gateway config denies the tool `crash` by name and has an argument rule that blocks `echo` when `text` matches `^forbidden`.

```rust
#[test]
fn a_script_runs_under_gateway_policy() {
    let script = r#"
        const out = [];
        out.push(await tools.echo({ text: "hello" }));
        try { await tools.echo({ text: "forbidden word" }); } catch (e) { out.push([e.kind, e.message.startsWith("Blocked by gateway policy")]); }
        try { await tools.crash({}); } catch (e) { out.push(e.kind); }
        return out;
    "#;
    // the reply: ["hello", ["tool_error", true], "unknown_tool"]
    // gateway audit log: exactly two records, tool "echo", outcomes "ok" and "denied"; no record for "crash"
    // sandbox run log: one record, tool_calls outcomes ["ok", "tool_error", "unknown_tool"]
    // the tool list the client sees has no "crash"
}
#[test]
fn a_secret_in_a_script_argument_meets_the_gateway_scanner() {
    // gateway config: [scan.arguments] action = "redact". The script sends a token built at run time to `echo` and returns the answer.
    // the reply holds "[REDACTED:github_token]" and not the token
    // the sandbox run log's `code` holds "[REDACTED:github_token]" and not the token
}
```

- [ ] **Step 2: Run it**

Run: `cargo test -p sandbox --test gateway`
Expected: PASS. A failure here is a defect in an earlier task: find the cause with superpowers:systematic-debugging, add a failing unit test where the defect lives, and fix it there.

- [ ] **Step 3: Finish the docs**

- `sandbox/README.md`: the serve command, the chain with the gateway, what the model sees (with the example from the spec), script rules, limits, the result forms, the run log, the config reference, `run` and `api`, "What the sandbox does not do" (the spec's non-goals and the number precision limit), and a code map.
- `README.md`: a section "14. Code Mode Sandbox (`sandbox/`)" after the scanner section, a tech-stack row, the project tree, the docs table row, and a roadmap line under "Shipped".
- `gateway/README.md`: three lines on putting the sandbox in front of the gateway, with a link.

- [ ] **Step 4: Run the gate and the release checks**

Run: the gate, then `cargo test -p sandbox --release --test limits -- --ignored`, then one run by hand:
`printf 'return 6 * 7;' > "$TMPDIR/x.js" && cargo run -q -p sandbox -- run "$TMPDIR/x.js"`
Expected: gate green; speed test passes; the command prints `42`.

- [ ] **Step 5: Commit**

```bash
git add sandbox README.md gateway/README.md && git commit -m "test(sandbox): prove the chain with the gateway, and document it"
```
