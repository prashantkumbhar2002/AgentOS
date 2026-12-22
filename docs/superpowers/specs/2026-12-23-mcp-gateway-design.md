# MCP Gateway: design

Date: 2026-12-23. Status: draft, waits for approval.

## Intent

MCP Gateway is a proxy between an MCP client (Claude Code, Cursor) and an MCP server.
Every message passes through it.
The gateway records tool calls, applies policy to them, and hardens them with timeouts, retries, and a cache.
It gives one place to control and observe what an agent does with its tools.

## Goals

- Work in front of any stdio MCP server with no change to the client or the server.
- Record every tool call in an audit log.
- Block tool calls that break a policy, and tell the model why.
- Protect the client from slow or failing tools.

## Non-goals (this design)

- HTTP or SSE transport. Stdio only.
- OAuth or any sign-in.
- A UI.
- Windows support. macOS and Linux only.

## Anti-goals

- The gateway never writes anything except protocol messages to stdout. Logs go to stderr.
- The gateway never drops or reorders a message it does not own.
- The gateway adds no delay that a user can notice.
- No abstraction without a second use. Modules stay small and names stay plain.

## Approaches

1. Transparent JSON-RPC proxy (picked). The gateway reads newline-delimited JSON, inspects each message, and forwards it. It understands only the methods it acts on. It works with every MCP protocol version and every server feature.
2. Official `rmcp` SDK on both sides. The gateway is a full MCP server and a full MCP client. Every MCP method needs a handler, and each new protocol feature breaks pass-through until the gateway adds it.
3. Hybrid: SDK types, own transport. This adds a dependency and saves little code.

Approach 1 is picked because it stays correct when the protocol changes.

## How it runs

```
mcp-gateway --config gateway.toml -- npx -y @modelcontextprotocol/server-filesystem /tmp
```

The client starts the gateway as if it were the server. The gateway starts the real server as a child process.

```
client stdin  -> [reader] -> [inspect] -> child stdin
client stdout <- [inspect] <- [reader] <- child stdout
                     |
               audit writer -> audit.jsonl
```

## Parts

- `framing`: reads and writes one JSON message per line.
- `message`: classifies a message as request, response, or notification. Keeps the raw line.
- `proxy`: a state machine with no I/O. It takes one event and returns the actions to perform. It owns the pending map that links each response to its request by id. Timeouts and retries live here.
- `audit`: a task that receives records over a channel and appends JSON lines.
- `config`: loads `gateway.toml`.
- `policy`: decides allow or deny for a `tools/call`.
- `cache`: result cache with a TTL.
- `runtime`: child process start, one reader task and one writer task per side, timers, shutdown. It feeds events to `proxy` and performs its actions.
- `main`: CLI.

## Milestones

Each milestone ends with passing tests and a manual check from a real MCP client.

1. Pass-through and audit. Forward all messages. Record each `tools/call`: time, tool, arguments, outcome, duration. Child stderr passes through. When the client closes stdin, the gateway closes the child and exits with its code.
2. Policy. Allow and deny lists by tool name pattern. Argument rules by field and regex. A denied call gets a tool result with `isError: true` and the reason, so the model can adapt. Denied tools are removed from `tools/list` results.
3. Hardening. Per-tool timeout: the gateway answers with an error and sends `notifications/cancelled` to the server. Retries and result cache apply only to tools that the config marks as safe. Cache key: tool name plus canonical arguments, with a TTL.

Later, each with its own short design:

4. Many servers behind one gateway, with namespaced tool names.
5. Control plane link: pull policy from a remote control plane, send audit events to it.

## Behaviour rules

Policy (milestone 2):
- Order of checks: deny list, then argument rules, then allow list, then the default.
- The default is a config value. It ships as `allow`, so an empty config blocks nothing.
- Deny wins when a tool matches both lists.
- An argument rule names a tool pattern, a dot path into the arguments, and a regex. A match denies the call.
- The dot path reaches nested fields. A non-string value is matched on its JSON text.

Timeouts and retries (milestone 3):
- No timeout applies unless the config sets one, globally or per tool.
- A timeout reply is a tool result with `isError: true`, the same shape as a denial.
- Progress notifications do not reset the timer.
- A late response from the server is dropped and noted in the audit log.
- Retries apply only to tools that the config marks `retry = true`. The config author asserts that those tools are idempotent.
- A retry follows a timeout or a JSON-RPC error. An `isError` result is a valid answer and never retries.
- The config sets the attempt limit and the wait between attempts.

Client messages (added after the branch review):
- The server receives the gateway's own serialization of each client message. So the server reads exactly what policy judged. Numbers keep their original digits.
- A client line that is not one JSON-RPC message gets a JSON-RPC error and is not forwarded.
- A `tools/call` without a tool name gets a JSON-RPC error and is not forwarded.
- A member name that differs from a JSON-RPC name only in letter case, like `Method`, gets a JSON-RPC error.
- Server messages are different. They reach the client byte for byte, unless the gateway owns the exchange.

Child process:
- The child runs in its own process group. A forced stop kills the whole group, so a server behind a wrapper command leaves no orphan.
- On a forced stop, each call in flight gets a JSON-RPC error and an audit record.
- The gateway never restarts the child.
- If the child exits mid-session, the gateway answers each pending client request with a JSON-RPC error. Then it exits with the child's code.

Batches (JSON arrays, allowed only in old MCP versions):
- A batch from the client gets one JSON-RPC "invalid request" error. This stops a batch from skipping policy.
- A batch from the server is forwarded unchanged.

Audit failures:
- If the audit file cannot open at start, the gateway exits with a clear error. The child does not start.
- The audit channel is bounded. If it is full or a write fails, the gateway drops the record, counts the drop, and warns on stderr.
- Forwarding never waits for the audit writer.

## Testing

- Unit tests for framing, message classification, policy decisions, cache keys.
- Integration tests run the gateway against a small fake MCP server binary in the repo.
- Manual check per milestone with a real MCP server and a real MCP client.

## Constraints

- Rust stable. Tokio for async.

## Left to the builder

- Crate choices and versions beyond tokio, serde, and serde_json.
- Exact `gateway.toml` field names.
- Audit record field names, and whether arguments are stored in full or redacted by a config flag.
- Grace period before the child is killed on shutdown.
