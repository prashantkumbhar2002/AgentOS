# mcp-gateway

A stdio proxy between an MCP client and an MCP server.

Every message passes through the gateway. It records each tool call in an audit log.
Messages it does not act on are forwarded as the original line, so it works with any MCP server and any protocol version.

```
MCP client  <-- stdio -->  mcp-gateway  <-- stdio -->  MCP server
                                |
                         audit log (JSON lines)
```

## Build

```bash
cargo build --release
```

The binary is `target/release/mcp-gateway`.

## Run

Put the gateway in front of the server command:

```bash
mcp-gateway --config gateway.toml -- npx -y @modelcontextprotocol/server-filesystem /tmp
```

The client starts the gateway as if it were the server. The gateway starts the real server as a child process.
`--config` is optional. Without it the gateway only audits.

## Audit log

Each `tools/call` adds one line to `mcp-gateway-audit.jsonl`.
With a config file, the log is written next to it. Without one, it is written to the working directory.

```json
{"ts":"2026-12-23T10:15:30.123Z","tool":"read_file","arguments":{"path":"/tmp/a.txt"},"outcome":"ok","duration_ms":12,"attempts":1}
```

The gateway does not start if it cannot open the audit file.

```toml
[audit]
path = "mcp-gateway-audit.jsonl"   # relative to the config file
log_arguments = true               # false leaves tool arguments out of the log
```

## Policy

Policy decides which tool calls reach the server.

```toml
[policy]
default = "allow"             # what happens to a tool that nothing below matches
allow = ["read_*"]            # passes when default = "deny"
deny = ["delete_*"]           # always blocked

[[policy.argument_rules]]     # blocks a call when an argument matches a regex
tool = "write_file"           # tool name pattern
path = "path"                 # dot path into the arguments, like "options.target"
pattern = "^/etc/"
```

The checks run in this order. The first one that decides wins.

1. Deny list. A match blocks the call.
2. Argument rules. A regex match blocks the call.
3. Allow list. A match lets the call pass.
4. The default.

In tool name patterns, `*` matches any run of characters. No other character is special.
An argument that is not a string is matched on its JSON text.

A blocked call never reaches the server. The client gets a tool result with `isError: true` and the reason, so the model can adapt.
Tools that the deny list or the default blocks are also removed from `tools/list` results.

## Behaviour

- Stdout carries protocol messages only. Gateway logs go to stderr. Server stderr passes through.
- When the client closes stdin, the gateway closes the server's stdin and exits with the server's exit code.
- A server that does not exit within `shutdown.grace_ms` (default 2000) is killed.
- When the server exits mid-session, every pending request gets a JSON-RPC error, and the gateway exits with the server's code.
- A JSON-RPC batch from the client is rejected with an "invalid request" error.

## Test

```bash
cargo test
```

The integration tests run the gateway in front of `fake-mcp-server`, a test fixture in `src/bin/`.
