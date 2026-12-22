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
