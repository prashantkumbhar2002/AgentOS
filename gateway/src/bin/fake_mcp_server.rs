//! A small MCP server for tests. It is a fixture, not part of the gateway.
//!
//! Each tool has one fixed behaviour that a gateway test needs:
//! a slow tool, a failing tool, a tool that crashes the process, and so on.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use mcp_gateway::framing::{LineReader, LineWriter};
use mcp_gateway::message::{Id, Kind, Message, result_reply, rpc_error_reply, tool_error_reply};
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

const TOOLS: [&str; 10] = [
    "echo",
    "slow",
    "fail",
    "tool_error",
    "flaky",
    "counter",
    "crash",
    "emit_batch",
    "noise",
    "raw",
];

/// Call counts that outlive one request.
#[derive(Default)]
struct Counters {
    flaky: AtomicU64,
    counter: AtomicU64,
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    eprintln!("fake-mcp-server started pid={}", std::process::id());

    // Every request task sends its output lines here. One task owns stdout.
    let (output, mut lines) = unbounded_channel::<String>();
    let writer = tokio::spawn(async move {
        let mut stdout = LineWriter::new(tokio::io::stdout());
        while let Some(line) = lines.recv().await {
            if stdout.write_line(&line).await.is_err() {
                break;
            }
        }
    });

    let counters = Arc::new(Counters::default());
    let mut stdin = LineReader::new(tokio::io::stdin());
    while let Ok(Some(line)) = stdin.next_line().await {
        // One task per message, so a slow tool does not block the next message.
        tokio::spawn(handle(
            Message::parse(line),
            counters.clone(),
            output.clone(),
        ));
    }

    // Stdin closed. Give queued output a moment to reach stdout, then leave.
    drop(output);
    let _ = tokio::time::timeout(Duration::from_millis(200), writer).await;
    if std::env::args().any(|argument| argument == "--linger") {
        // Plays a server that does not exit when its stdin closes. The limit
        // keeps a failed test from leaving this process behind for long.
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
    std::process::exit(0);
}

async fn handle(message: Message, counters: Arc<Counters>, output: UnboundedSender<String>) {
    match &message.kind {
        Kind::Request { id, method } => {
            let reply = match method.as_str() {
                "initialize" => result_reply(
                    id,
                    &json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "fake-mcp-server", "version": "0.0.0"},
                    }),
                ),
                "ping" => result_reply(id, &json!({})),
                "tools/list" => result_reply(id, &json!({"tools": tool_list()})),
                "tools/call" => match message.tool_call() {
                    Some((tool, arguments)) => {
                        call_tool(id, &tool, &arguments, &counters, &output).await
                    }
                    None => rpc_error_reply(Some(id), -32602, "missing tool name"),
                },
                _ => rpc_error_reply(Some(id), -32601, "method not found"),
            };
            let _ = output.send(reply);
        }
        Kind::Notification { method } if method == "notifications/cancelled" => {
            eprintln!("cancelled {}", message.value["params"]["requestId"]);
        }
        _ => {}
    }
}

fn tool_list() -> Vec<Value> {
    TOOLS
        .iter()
        .map(|name| json!({"name": name, "inputSchema": {"type": "object"}}))
        .collect()
}

async fn call_tool(
    id: &Id,
    tool: &str,
    arguments: &Value,
    counters: &Counters,
    output: &UnboundedSender<String>,
) -> String {
    match tool {
        "echo" => text_result(id, arguments["text"].as_str().unwrap_or_default()),
        "slow" => {
            let ms = arguments["ms"].as_u64().unwrap_or(0);
            tokio::time::sleep(Duration::from_millis(ms)).await;
            text_result(id, "done")
        }
        "fail" => rpc_error_reply(Some(id), -32000, "boom"),
        "tool_error" => tool_error_reply(id, "bad input"),
        "flaky" => {
            let earlier_calls = counters.flaky.fetch_add(1, Ordering::SeqCst);
            if earlier_calls < arguments["fail_times"].as_u64().unwrap_or(0) {
                rpc_error_reply(Some(id), -32000, "flaky")
            } else {
                text_result(id, "recovered")
            }
        }
        "counter" => {
            let count = counters.counter.fetch_add(1, Ordering::SeqCst) + 1;
            text_result(id, &count.to_string())
        }
        "crash" => std::process::exit(3),
        "emit_batch" => {
            let note = |data: &str| {
                json!({"jsonrpc": "2.0", "method": "notifications/message",
                    "params": {"level": "info", "data": data}})
            };
            let _ = output.send(json!([note("a"), note("b")]).to_string());
            text_result(id, "sent")
        }
        "noise" => {
            let _ = output.send("not json".to_string());
            text_result(id, "ok")
        }
        // Answers with the `result` argument as the whole result, for results of any shape.
        "raw" => result_reply(id, &arguments["result"]),
        _ => rpc_error_reply(Some(id), -32602, "unknown tool"),
    }
}

fn text_result(id: &Id, text: &str) -> String {
    result_reply(id, &json!({"content": [{"type": "text", "text": text}]}))
}
