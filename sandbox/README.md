# mcp-sandbox

A code mode sandbox for MCP tools.

The model writes one JavaScript program that calls many tools. The sandbox runs it inside WebAssembly and returns only the result.
Without it, the model calls tools one by one, and every intermediate result goes through its context.

```
MCP client  <-- stdio -->  mcp-sandbox  <-- stdio -->  mcp-gateway  <-- stdio -->  MCP server
                             |      \                       |
                          run log    QuickJS             audit log
                                     in WebAssembly
```

The sandbox works in front of any stdio MCP server. In front of [`mcp-gateway`](../gateway/README.md), each tool call of a script passes the gateway's policy, scan, and audit.

## Build

The build needs the `wasm32-wasip2` target of Rust:

```bash
rustup target add wasm32-wasip2
```

```bash
cargo build --release -p sandbox
```

The first build downloads the WASI SDK from GitHub, to compile QuickJS. The binary is `target/release/mcp-sandbox` under the repository root.

## Run

In front of a server:

```bash
mcp-sandbox --config sandbox.toml -- npx -y @modelcontextprotocol/server-filesystem /tmp
```

In front of the gateway:

```bash
mcp-sandbox --config sandbox.toml -- mcp-gateway --config gateway.toml -- npx -y @modelcontextprotocol/server-filesystem /tmp
```

Without `--config`, every setting has its default.

## What the model sees

The tool list gains one tool, `run_code`, with one argument: `code`, a string. Its description holds the rules for a script and a typed API of the other tools:

```ts
declare const tools: {
  /** List the issues of a repository. */
  list_issues(args: { repo: string; state?: "open" | "closed" }): Promise<unknown>;
  /** Add a label to an issue. */
  add_label(args: { label: string; number: number; repo: string }): Promise<unknown>;
};
```

The code is the body of an async function. `return` gives the result:

```js
const issues = JSON.parse(await tools.list_issues({ repo: "acme/app", state: "open" }));
const stale = issues.filter(i => i.age_days > 30);
for (const i of stale) {
  await tools.add_label({ repo: "acme/app", number: i.number, label: "stale" });
}
return { labelled: stale.length };
```

- The argument types come from each tool's `inputSchema`, with properties in alphabetical order. The return type comes from `outputSchema`, else it is `unknown`. `args: object` means that the generator cannot read the schema: the description has to say what the tool takes.
- When the API is larger than `api_max_bytes`, each tool gets a short form: its name, `args: object`, and the first line of its description.
- The other tools stay in the list. `hide_others = true` removes them from the list. A client that knows a name can still call it: use the gateway's policy to block a tool.
- A tool of the server that has the sandbox's tool name is hidden. `tools.name` renames the sandbox's tool.
- When the server has no tools, the sandbox adds nothing and passes every message through.

## Script rules

- `await tools.name(args)` calls a tool. A name that is not an identifier works as `tools["the-name"]`. Calls run one at a time.
- A call returns the tool's `structuredContent`, or else its text items joined by line breaks. Images and other items do not reach the script.
- A failed call throws a `ToolError` with `tool`, `kind`, and `message`:

| `kind` | Meaning |
|---|---|
| `tool_error` | The tool answered with an error. A denial by the gateway is one too: its message starts with `Blocked by gateway`. |
| `rpc_error` | The server answered with a JSON-RPC error. |
| `unknown_tool` | The tool is not in the server's list. Nothing was sent. |

- Arguments must be plain JSON data, at most 100 levels deep. A function, `undefined`, `NaN`, a `Date`, or a `Map` throws a `TypeError`, and nothing is sent.
- `console.log`, `info`, `warn`, `error`, and `debug` go into the answer.
- A script has the JavaScript language and nothing else: no files, no network, no processes, no `import`, `require`, `fetch`, or `setTimeout`.
- Each run gets a fresh WebAssembly instance. Nothing carries over to the next run.

## The answer

| Run | Answer |
|---|---|
| Success | The returned value as JSON text. |
| The script throws | `isError: true`, and `TypeError: boom (line 3, column 7)`. |
| A limit stops it | `isError: true`, and `The run stopped: limit_compute.` |
| The client cancels | No answer. The run and its open tool call stop. |

Console output follows as a second text item.

## Limits

| Limit | Default | Meaning | Outcome |
|---|---|---|---|
| `memory_mb` | 64 | Memory of one run. | `limit_memory` |
| `compute_ms` | 2000 | Time the script itself runs. Waits for tools do not count. | `limit_compute` |
| `timeout_ms` | 60000 | Total time of one run, waits included. | `limit_time` |
| `max_tool_calls` | 50 | Tool calls in one run. | `limit_calls` |
| `max_output_bytes` | 1048576 | Returned value or error text, plus console output. | `limit_output` |
| `max_code_bytes` | 262144 | Size of the script. | `script_error` |
| `max_concurrent_runs` | 4 | Runs at the same time. More runs wait. | |

A script cannot catch a limit. An endless loop ends within `compute_ms` plus 100 ms, also inside `finally`.

## Run log

Each run adds one JSON line to `log.path`:

```json
{"ts":"2026-12-24T10:15:02.114Z","run":"r-000017","outcome":"ok","duration_ms":412,"compute_ms":9,"code_sha256":"9f2c...","code":"const issues = ...","tool_calls":[{"tool":"list_issues","outcome":"ok","duration_ms":180}]}
```

- Outcomes: `ok`, `script_error`, `cancelled`, `internal_error`, and the limits above.
- Outcomes of a tool call: `ok`, `tool_error`, `rpc_error`, `unknown_tool`, `cancelled`.
- The [scanner](../scanner/README.md) redacts the code first, with all three rule groups. `log.code = false` leaves the code out. The hash is of the code as received.
- The log holds no tool arguments, no tool results, and no error text. The gateway's audit log has the arguments.
- A call to a tool that is not in the list has the name `(unknown)`, because a script can put any text there.
- Run numbers start at 1 in each session.

## Config reference

Every key is optional. The values shown are the defaults. An unknown key is an error.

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
name = "run_code"            # the name of the sandbox's tool
hide_others = false          # true leaves only that tool in the list
api_max_bytes = 32768        # past this size, the API uses its short form

[log]
path = "sandbox-runs.jsonl"  # relative to the config file
code = true                  # false leaves the code out of the log

[scan]                       # the same keys as [scan] in gateway.toml
disable = []                 # rule ids to turn off
allow = []                   # exact values that are never findings

[[scan.rules]]               # no default; a custom rule, as many as needed
id = "employee_id"
group = "pii"
pattern = 'EMP-\d{6}'
```

## Run one script

```bash
mcp-sandbox run script.js
```

```bash
mcp-sandbox run script.js -- mcp-gateway --config gateway.toml -- npx -y @modelcontextprotocol/server-filesystem /tmp
```

The value goes to stdout. Console output and errors go to stderr. Exit code 0 means success, 1 means a script error or a limit, 2 means a usage or start error.

To see the typed API of a server:

```bash
mcp-sandbox api -- npx -y @modelcontextprotocol/server-filesystem /tmp
```

`run` and `api` take `--config` too. They write no run log.

## What the sandbox does not do

- It does not decide which tools a script may call. The gateway's policy does.
- It does not filter the answer. A script can return anything its tools gave it.
- It runs JavaScript only, with no packages and no parallel tool calls.
- Numbers are JavaScript numbers. An integer above 2^53 loses precision in a script.
- An `isError` answer from a tool loses everything but its text.

## Behaviour

- Messages that do not concern `run_code` or the tool list pass through byte for byte. Stdout carries protocol messages only.
- Request ids that start with `mcp-sandbox:` are reserved. A client request with such an id is refused.
- When the client closes stdin, or on SIGINT or SIGTERM, the sandbox stops its runs and closes the server's stdin. A server that does not exit within 5 s is killed.
- When the server exits, open runs stop, their requests get a JSON-RPC error, and the sandbox exits with the server's code.

## Test

```bash
cargo test -p sandbox
```

The speed test needs a release build:

```bash
cargo test -p sandbox --release --test limits -- --ignored
```

## Code map

| File | Job |
|---|---|
| `wit/sandbox.wit` | The interface between host and guest: `run`, `call-tool`, `console` |
| `guest/` | The WebAssembly guest: QuickJS and the script's globals (`prelude.js`) |
| `build.rs` | Builds the guest, which the binary embeds |
| `src/engine.rs` | Runs one script, with memory, call, and output limits |
| `src/watch.rs` | The clock of a run: compute time, total time, cancel |
| `src/server.rs` | The proxy rules, as a state machine with no I/O |
| `src/runtime.rs` | Server process, pipes, script threads, shutdown |
| `src/api.rs` | The typed API |
| `src/tools.rs` | The tool list, and what a script gets from a tool result |
| `src/client.rs` | The small MCP client of `run` and `api` |
| `src/log.rs` | The run log |
| `src/config.rs` | `sandbox.toml` |
