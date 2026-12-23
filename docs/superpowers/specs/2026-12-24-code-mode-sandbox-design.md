# Code mode sandbox: design

Date: 2026-12-24. Status: draft, waits for approval.

## Intent

The sandbox lets a model call MCP tools from a script it writes during a run.
The model gets one tool, `run_code`. It sends JavaScript. The sandbox runs the script inside WebAssembly, with limits, and returns the result.
The script can do one thing outside itself: call a tool.

Today an agent calls tools one at a time. Each result goes through the model, also when the model only passes it to the next tool.
A script does that work in one step, and the intermediate data never enters the model's context.

Running model-written code is a risk. The code can be wrong, and a prompt injection can steer it.
AgentOS has policy, a scanner, and an audit log, but nothing limits what code does once it runs.
The sandbox adds that limit: the script has no files, no network, and no process rights. Its tool calls go through the MCP gateway, so each one meets policy, the scanner, and the audit log.

## Goals

- Run a model-written JavaScript script with caps on memory, compute time, total time, tool calls, and output size.
- Give the script no way out except tool calls.
- Send each tool call of a script to the MCP server below as a normal `tools/call`, so a gateway below treats it like any other call.
- Describe the tools to the model as a typed API, generated from the tool list.
- Keep the sandbox alive whatever a script does.
- Write one log record per run.
- Work in front of the gateway, and in front of any MCP server with no gateway.

## Non-goals (this design)

- Languages other than JavaScript.
- Packages, modules, or `import` in a script.
- Files, network, or state that a script keeps between runs.
- Tool calls that run in parallel inside one script.
- A search tool for very large tool sets.
- Timers. A script has no `setTimeout` and no sleep.
- `run_code` in front of a server that offers no tools.
- The sandbox inside the gateway process.
- A link between a run and the gateway's audit records for its calls.
- Use from the governance SDK.
- Protection against a bug in the WebAssembly runtime itself.

## Anti-goals

The build fails, even with green tests, if one of these holds:

- A script reads or changes anything on the host by a path other than a tool call.
- A script calls a tool that the tool list does not hold.
- A script makes the sandbox hang, crash, or use memory past its cap.
- One run sees data from another run.
- A tool description changes the generated API beyond its own comment.
- The run log holds the text of a tool result, or of an error message that a tool or a script produced.

## Approaches

Three kinds of agent sandbox exist today.

| Kind | Trade-off |
|---|---|
| Remote microVM (a full Linux machine per run) | Runs any package. Starts in about a second. Needs Linux KVM or a hosted service. |
| Plain code runner on WebAssembly | Starts in milliseconds. The script only computes. |
| Code mode on WebAssembly | Same runtime. The script also calls tools, which is where the token savings are. |

Choice: code mode. It includes the plain runner, since a script with no tool calls is a plain run.

Two places for the sandbox.

| Place | Trade-off |
|---|---|
| A: its own MCP server in front of the gateway | No gateway change. Works with any MCP server. One more process. `run_code` lands in a separate log. |
| B: a library inside the gateway | One process and one log. A large change to the gateway's single-threaded core. wasmtime in the gateway binary. |

Choice: A. The sandbox core is a library in both cases, so B stays possible later.

The sandbox lives in the AgentOS repository as its own crate. Its value comes from governed tool calls, and that code is the gateway.

## Parts

```
client  →  mcp-sandbox  →  mcp-gateway  →  MCP server
              │
              └─ per run: WebAssembly instance → QuickJS → script
```

- `sandbox/`: a new workspace crate. A library and the `mcp-sandbox` binary.
- `sandbox/guest/`: a Rust crate that compiles to WebAssembly. It holds the QuickJS engine and the glue that runs one script. It is not a workspace member.
- The host runs the guest with wasmtime.

The library has two layers:

1. The engine. It runs one script with limits. It calls tools through a trait, so it knows nothing about MCP.
2. The server. It speaks MCP over stdio to the client, starts the command after `--` as its child, and speaks MCP to it.

## What the model sees

One tool. Its name is `run_code` unless the config changes it. Its input is `{ "code": string }`.

The code is the body of an async function. `return` gives the result.

```js
const issues = await tools.list_issues({ repo: "acme/app", state: "open" });
const stale = issues.filter(i => i.age_days > 30);
for (const i of stale) {
  await tools.add_label({ repo: "acme/app", number: i.number, label: "stale" });
}
return { labelled: stale.length };
```

The tool description holds the typed API:

```ts
declare const tools: {
  /** List the issues of a repository. */
  list_issues(args: { repo: string; state?: "open" | "closed" }): Promise<unknown>;
  /** Add a label to an issue. */
  add_label(args: { repo: string; number: number; label: string }): Promise<unknown>;
};
```

- The API comes from each tool's `inputSchema`. The return type comes from `outputSchema` when the tool has one. It is `unknown` otherwise.
- The generator handles objects, required and optional properties, the basic types, arrays, `enum`, `const`, and `anyOf`/`oneOf`. Any other schema part becomes `unknown`.
- A tool name that is not a JavaScript identifier is reached as `tools["the-name"]`.
- The description of a tool and of each property goes into a comment. Both are untrusted text, and neither can end its comment.
- When the API is larger than `api_max_bytes`, each tool gets a short form: its name, `args: object`, and the first line of its description. A warning goes to stderr.
- The other tools stay in the tool list. `hide_others = true` removes them, so the model has only `run_code`.

## Script behaviour

- `await tools.name(args)` sends one `tools/call` to the child and waits for the answer. Calls run one at a time.
- The call returns `structuredContent` when the result has it. Otherwise it returns the text of the result's text items, joined with line breaks. Items that are not text do not reach the script.
- A result with `isError: true`, a JSON-RPC error, and a call to a tool that is not in the list each throw a `ToolError`. The script can catch it.
- A `ToolError` has the tool name, a `kind` (`tool_error`, `rpc_error`, `unknown_tool`), and the message text that the child sent. A gateway denial is a `tool_error` whose message starts with the gateway's own words, so a script can tell it from a tool failure.
- A call to an unknown tool sends nothing to the child. A gateway below hides the tools that its policy denies by name, so such a tool is unknown to the script. The run log records the attempt.
- Arguments must be plain JSON data. Anything else throws before a call is sent.
- `console.log` and its siblings write to a capture buffer.
- The script has the JavaScript language and its built-in objects only: no `require`, no `import`, no `fetch`, no `setTimeout`, no file or process object. The `run_code` description says so.
- `Date.now()` and `Math.random()` work.
- Numbers are JavaScript numbers. An integer above 2^53 loses precision when it passes through a script.

## Result of `run_code`

- Success: a text item with the returned value as JSON. Console output, if any, follows as a second text item.
- The script throws: `isError: true`, with the error name, the message, and the line and column in the script.
- A limit is hit: `isError: true`, with the name of the limit. Console output up to that point is included.
- The client cancels the request: the run stops within 100 ms. An inner tool call in flight is cancelled at the child.

The answer to `run_code` goes to the client that could also call the tools directly. It may hold tool data: the returned value is made from it, and an error message can quote it. The run log is stricter (see "Run log").

## Limits

| Limit | Default | Meaning |
|---|---|---|
| `memory_mb` | 64 | Memory of one run. |
| `compute_ms` | 2000 | Time the script itself runs. Waits for tools do not count. |
| `timeout_ms` | 60000 | Total time of one run, waits included. |
| `max_tool_calls` | 50 | Tool calls in one run. |
| `max_output_bytes` | 1048576 | Returned value plus console output. |
| `max_code_bytes` | 262144 | Size of the script. |
| `max_concurrent_runs` | 4 | Runs at the same time. More runs wait. |

- A script in an endless loop ends within `compute_ms` plus 100 ms.
- Deep recursion and a memory bomb end the run with an error. They do not end the process.
- A script whose promise never settles ends with an error when nothing is left to run.
- Each run gets a fresh instance. Nothing carries over.

## Proxy behaviour

- Every message other than the ones below passes through unchanged, byte for byte, in both directions.
- `tools/list` answers gain the `run_code` entry. With `hide_others`, they hold only that entry.
- `tools/call` for `run_code` is handled by the sandbox. Every other `tools/call` passes through.
- `initialize` passes through unchanged. When the server below has no `tools` capability, the sandbox offers no `run_code`, passes everything through, and writes a warning to stderr.
- The sandbox fetches the full tool list itself, also across pages, once the session is initialized. It fetches again after `notifications/tools/list_changed`. A `run_code` call that arrives before the list is ready waits for it.
- Requests that the sandbox sends to the child use ids that cannot collide with a client's ids.
- A tool below that has the sandbox's tool name is hidden. A warning goes to stderr. `tools.name` in the config renames the sandbox's tool.
- When the child exits, the sandbox ends open runs and exits, as the gateway does.
- Stdout carries protocol messages only. Log lines go to stderr.

## Run log

One JSON line per run, in the file `log.path`.

```json
{"ts":"2026-12-24T10:15:02.114Z","run":"r-000017","outcome":"ok","duration_ms":412,"compute_ms":9,"code_sha256":"9f2c…","code":"const issues = await tools.list_issues(…","tool_calls":[{"tool":"list_issues","outcome":"ok","duration_ms":180},{"tool":"add_label","outcome":"tool_error","duration_ms":95}]}
```

- Outcomes: `ok`, `script_error`, `limit_memory`, `limit_compute`, `limit_time`, `limit_calls`, `limit_output`, `cancelled`, `internal_error`.
- Outcomes of a tool call: `ok`, `tool_error`, `rpc_error`, `unknown_tool`, `cancelled`.
- The code is logged after the scanner redacts it, with all three scanner groups. `log.code = false` leaves it out. The hash is always there, and it is the hash of the code as received.
- The code can hold argument values that the model wrote as literals. That is the reason for the scanner pass. The `[scan]` table of the config takes the same `disable`, `allow`, and `rules` keys as the gateway's, so both logs can use one rule set.
- Beyond the code, the record holds names, outcome codes, and numbers only: no tool arguments, no tool results, and no message text of an error. The gateway's audit log has the arguments and results.

## Configuration

`sandbox.toml`, all keys optional. Unknown keys are an error.

```toml
[limits]
memory_mb = 64
compute_ms = 2000
timeout_ms = 60000
max_tool_calls = 50
max_output_bytes = 1048576
max_code_bytes = 262144
max_concurrent_runs = 4

[tools]
name = "run_code"
hide_others = false
api_max_bytes = 32768

[log]
path = "sandbox-runs.jsonl"
code = true

[scan]
disable = []
allow = []
# [[scan.rules]] as in gateway.toml
```

## Command line

```
mcp-sandbox [--config FILE] -- <server command>          serve
mcp-sandbox run [--config FILE] SCRIPT [-- <server command>]   run one script, print the result
mcp-sandbox api [--config FILE] -- <server command>      print the typed API
```

- `run` with no server command runs the script with an empty tool list.
- Exit codes of `run`: 0 for success, 1 for a script error or a limit, 2 for a usage or start error.

In front of the gateway:

```
mcp-sandbox --config sandbox.toml -- mcp-gateway --config gateway.toml -- <server command>
```

## Milestones

1. Engine. The guest, the engine library with all limits, tools behind a trait, and `mcp-sandbox run`.
2. Server. The MCP proxy, `run_code`, the typed API, the run log, and `mcp-sandbox api`.

Later, outside this design: parallel tool calls, a faster start from a snapshot, the sandbox inside the gateway, a run id in the gateway's audit records, a tool search for large tool sets, and Python.

## Testing

- Escape tests: scripts that try each way out (`require`, `import`, `fetch`, process and file objects, WASI calls) and get nothing.
- Limit tests: an endless loop, an endless loop inside `finally`, a memory bomb, deep recursion, a huge return value, a huge console output, a slow regular expression, a promise that never settles, one call more than `max_tool_calls`.
- Isolation tests: a global that one run sets is absent in the next. Runs at the same time do not see each other.
- API tests: each schema form, a tool name that is not an identifier, a description that tries to close its comment, the short form past `api_max_bytes`.
- Proxy tests: pass-through byte for byte, the changed `tools/list`, a list in pages, a list change, a name clash, cancellation, child exit during a run.
- Log tests: a run whose tool result and error message hold a marker text leaves no trace of that text in the run log.
- One end-to-end test with the real gateway and a fake MCP server: a script calls an allowed tool, a tool that an argument rule denies, and a tool that the gateway hides. The gateway's audit log holds the first two calls. The script catches both failures, and the run log shows `ok`, `tool_error`, and `unknown_tool`.
- Speed: in a release build, a run of `return 1 + 1` takes under 50 ms after start.

## Constraints

- Rust stable 1.100, edition 2024. macOS and Linux.
- wasmtime 52 on the host. The host crate has `#![forbid(unsafe_code)]`.
- The guest engine is QuickJS. It is C code, so the guest build needs the WASI toolchain and a Rust WebAssembly target. Both are downloads, and each needs the repository owner's approval before it runs.
- The first build task proves that the guest compiles and runs a script on this machine. If it cannot, the work stops and returns to the owner with the options.
- `cargo test --workspace` works on a fresh clone after a one-time setup that the README states.
- The sandbox uses the gateway library's framing and message code, and the scanner library with `default-features = false`.
- No `preserve_order` in `serde_json`.
- No complete token literal in the repository. Tests build such values at run time.

## Left to the builder

- The interface between host and guest. The component model with a WIT file is preferred.
- How the guest artifact reaches the host build: built by a build script, or by a documented command.
- How compute time is measured: fuel, epochs, or both.
- The Rust crate that embeds QuickJS in the guest.
- How end-to-end tests find the gateway binary.
- Module layout, error types, and the wording of messages.
- The exact text of the `run_code` description around the typed API.
