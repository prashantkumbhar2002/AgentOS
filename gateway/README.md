# mcp-gateway

A stdio proxy between an MCP client and an MCP server.

Every message passes through the gateway. It records each tool call, applies policy to it, and protects the client from slow or failing tools.
It also scans each call for secrets and personal data: they stay out of the audit log and, by default, out of tool results.
It acts only on `tools/call` and `tools/list`. All other messages pass through, so it works with any MCP server and any protocol version.

```
MCP client  <-- stdio -->  mcp-gateway  <-- stdio -->  MCP server
                                |
                         audit log (JSON lines)
```

## Build

```bash
cargo build --release -p mcp-gateway
```

The gateway is a member of the Cargo workspace at the repository root.
The command works from any folder in the repository.
The binary is `target/release/mcp-gateway` under the repository root.

## Run

Put the gateway in front of the server command:

```bash
mcp-gateway --config gateway.toml -- npx -y @modelcontextprotocol/server-filesystem /tmp
```

The client starts the gateway as if it were the server. The gateway starts the real server as a child process.
`--config` is optional. Without it the gateway only audits.

## Audit log

Each `tools/call` adds one line to `mcp-gateway-audit.jsonl`. An answer that arrives after a timeout or a cancel adds a second line.
With a config file, the log is written next to it. Without one, it is written to the working directory.

```json
{"ts":"2026-12-23T10:15:30.123Z","tool":"read_file","arguments":{"path":"/tmp/a.txt"},"outcome":"ok","duration_ms":12,"attempts":1}
```

The gateway does not start if it cannot open the audit file.
Tool calls never wait for the log. If the log cannot keep up, records are dropped and counted on stderr.

The log never holds a secret or personal data that the scanner finds. The value becomes a marker, and `findings` counts the matches per rule:

```json
{"ts":"2026-12-23T10:15:31.007Z","tool":"send_mail","arguments":{"to":"[REDACTED:email]","token":"[REDACTED:github_token]"},"outcome":"ok","duration_ms":48,"attempts":1,"findings":[{"where":"arguments","rule":"email","count":1},{"where":"arguments","rule":"github_token","count":1}]}
```

- This changes the log only. The server gets the arguments as the client sent them.
- `detail` is redacted in the same way.
- `findings` is left out when there are none.
- With `log_arguments = false`, the arguments are left out and `findings` stays.

| Outcome | Meaning |
|---|---|
| `ok` | The tool answered. |
| `tool_error` | The tool answered with `isError: true`. |
| `rpc_error` | The server answered with a JSON-RPC error. `detail` holds its message. |
| `denied` | Policy blocked the call. `detail` holds the reason. |
| `timeout` | No answer arrived in time. |
| `cache_hit` | The gateway answered from its cache. |
| `cancelled` | The client cancelled the call. |
| `child_exited` | The server exited before it answered. |
| `late_response` | The server answered after a timeout or a cancel. The answer was dropped. |
| `dropped_no_id` | A `tools/call` without a usable id. It was not forwarded. |
| `result_blocked` | The scan found sensitive data in the tool result, and `scan.results` says `block`. `detail` names the rules. |

`attempts` counts how often the call went to the server. It is 0 for `denied` and `cache_hit`.

## Policy

Policy decides which tool calls reach the server. The checks run in this order. The first one that decides wins.

1. Deny list. A match blocks the call.
2. Argument rules. A regex match blocks the call.
3. Allow list. A match lets the call pass.
4. The default.

In tool name patterns, `*` matches any run of characters. No other character is special.
An argument that is not a string is matched on its JSON text.

A blocked call never reaches the server. The client gets a tool result with `isError: true` and the reason, so the model can adapt.
Tools that the deny list or the default blocks are also removed from `tools/list` results.

## Scanning

The gateway scans tool calls for secrets and personal data, with the rules of the [`scanner`](../scanner/README.md) crate.
A finding is replaced by a marker that names the rule, like `[REDACTED:github_token]`.
Each of the targets below has its own rule groups: `secret`, `generic`, `pii`.

**Audit log.** Always on, with all three groups. See [Audit log](#audit-log). `groups = []` turns it off.

**Tool arguments**, on their way to the server. Off by default, because many tools need a token in their arguments to work.

| `action` | What happens to a call with a finding |
|---|---|
| `off` | Nothing. The arguments are not scanned. |
| `redact` | The server gets the arguments with markers in place of the findings. |
| `block` | The call never reaches the server. The client gets an `isError` result that names the argument and the rule. The audit outcome is `denied`. |

- Policy runs first, on the arguments as the client sent them. The scan runs next, before the cache.
- With `redact`, a retry sends the same redacted arguments, and the cache key is made from them.

**Tool results**, on their way to the client. The default is `redact` with the `secret` group, so a key that a tool reads from a file or a log never reaches the model.

| `action` | What happens to a result with a finding |
|---|---|
| `off` | Nothing. Results are not scanned. |
| `redact` | The client gets the result with markers in place of the findings. The audit outcome stays `ok` or `tool_error`. |
| `block` | The client gets an `isError` result that names the rules. The audit outcome is `result_blocked`. |

- Every string in the result is scanned: text items, `structuredContent`, and results with `isError`.
- Two places are skipped, because they hold base64 payloads: `content[*].data` (images and audio) and `content[*].resource.blob`.
- Only string content changes. Keys, numbers, and the shape of the result stay as they are.
- A result with no finding reaches the client byte for byte. A redacted one is the gateway's own serialization.
- The cache stores the result as the client got it. A blocked result is not cached.
- `findings` in the audit record lists result findings with `"where": "result"`.

A scan of 1 MB of text with no findings takes about 2 ms. Text with many findings takes longer. The gateway runs on one thread, so a scan of a very large result delays other calls and timers for that long.

Some server lines are not an answer the gateway can match to a call. The results target still applies to them, because a client may read a tool result in them:

- A line that is not one JSON-RPC message: text that is not JSON, JSON that the gateway's parser refuses, or a batch. The line is scanned as plain text.
- A response whose id matches no request, such as a second answer to a call.

With `redact`, the client gets such a line with markers. With `block`, the line is dropped. Both cases write a warning to stderr that names the rules. There is no audit record, since no call matches.

### What is not scanned

- Results of `resources/read` and `prompts/get`, and of every request other than `tools/call`.
- Notifications and requests from the server, such as log, progress, and sampling messages.
- The message of a JSON-RPC error on its way to the client. The audit log redacts it in `detail`.
- Object keys, in arguments and in results. Only string values change.
- The tool name, and `params._meta` of a call.
- Secrets in encoded form, such as base64 text or an image.

## Timeouts, retries, and cache

All three are off until the config turns them on.

- **Timeout.** When a call takes too long, the gateway sends `notifications/cancelled` to the server and answers the client with an `isError` result. A late answer from the server is dropped. Progress notifications do not extend the timeout.
- **Retry.** Only for tools marked `retry = true`. That mark says the tool is idempotent. The gateway retries after a JSON-RPC error or a timeout. It never retries an `isError` result, because that is the tool's answer.
- **Cache.** Only for tools with a `cache_ttl_ms`. A repeated call with the same arguments is answered from the cache. Only successful results are cached. The cache holds 1024 results and lives in memory.

## Config reference

Every section and field is optional. The values shown are the defaults, except where a comment says otherwise.
An unknown field is an error, so a typo cannot silently turn a rule off.

```toml
[audit]
path = "mcp-gateway-audit.jsonl"   # relative to the config file
log_arguments = true               # false leaves tool arguments out of the log

[policy]
default = "allow"                  # or "deny"
allow = []                         # example: ["read_*"]
deny = []                          # example: ["delete_*"]

[[policy.argument_rules]]          # no default; add as many as needed
tool = "write_file"                # tool name pattern
path = "path"                      # dot path into the arguments, like "options.target"
pattern = "^/etc/"                 # regex; a match blocks the call

[timeouts]
# default_ms = 30000               # no default: without it, tools have no timeout

[retry]
max_attempts = 3                   # total attempts per call, the first one included
backoff_ms = 200                   # wait between two attempts

[shutdown]
grace_ms = 2000                    # time the server gets to exit before it is killed

[tools.search]                     # per-tool settings; the key is the exact tool name
timeout_ms = 5000                  # no default
retry = false
cache_ttl_ms = 60000               # no default: without it, results are not cached

[scan]
disable = []                       # rule ids to turn off, example: ["phone_number"]
allow = []                         # exact values that are never findings

[[scan.rules]]                     # no default; a custom rule, as many as needed
id = "employee_id"
group = "pii"                      # "secret", "generic", or "pii"
pattern = 'EMP-\d{6}'

[scan.audit]
groups = ["secret", "generic", "pii"]   # [] logs arguments as sent

[scan.arguments]
action = "off"                     # or "redact", "block"
groups = ["secret"]

[scan.results]
action = "redact"                  # or "off", "block"
groups = ["secret"]
```

An invalid `[scan]` section stops the gateway at start, like an invalid policy pattern.

## Behaviour

- Stdout carries protocol messages only. Gateway logs go to stderr. Server stderr passes through.
- When the client closes stdin, or the gateway gets SIGINT or SIGTERM, it closes the server's stdin and exits with the server's exit code.
- A server that does not exit within `shutdown.grace_ms` is killed, together with every process it started. The gateway then exits with code 0. Calls in flight get a JSON-RPC error and an audit record.
- When the server exits mid-session, every pending request gets a JSON-RPC error, and the gateway exits with the server's code.
- A JSON-RPC batch from the client is rejected with an "invalid request" error. Otherwise a batch could skip policy.

## With the code mode sandbox

[`mcp-sandbox`](../sandbox/README.md) runs in front of the gateway: `mcp-sandbox -- mcp-gateway --config gateway.toml -- <server command>`.
It lets the model call many tools from one script.
Each of those calls reaches the gateway as a normal `tools/call`, so policy, scanning, and the audit log apply to it.

## What the server receives

The server must read exactly what policy judged. So the gateway is strict with the client and plain with the server.

- The server gets the gateway's own serialization of each client message: one line, one JSON object, no duplicate keys. Key order and spacing can differ from what the client sent. Numbers keep their original digits.
- A client line that is not one JSON-RPC message is refused with a JSON-RPC error. So is a `tools/call` without a tool name.
- A member name that differs from a JSON-RPC name only in letter case, like `Method`, is refused. Some JSON libraries would read it as `method`.
- Server messages reach the client byte for byte, unless the gateway owns the exchange: a `tools/call` answer or a `tools/list` result.

## Test

```bash
cargo test
```

The integration tests run the gateway in front of `fake-mcp-server`, a test fixture in `src/bin/`.

## Code map

| File | Job |
|---|---|
| `src/main.rs` | CLI |
| `src/runtime.rs` | Server process, reader and writer tasks, timers, shutdown |
| `src/proxy.rs` | The proxy rules, as a state machine with no I/O |
| `src/policy.rs` | Allow and deny decisions |
| `src/cache.rs` | Result cache |
| `src/audit.rs` | Audit records and the writer task |
| `src/scan.rs` | The scan targets: audit log, tool arguments, tool results |
| `src/config.rs` | `gateway.toml` schema and defaults |
| `src/message.rs` | JSON-RPC message classification and builders |
| `src/framing.rs` | One JSON message per line |
