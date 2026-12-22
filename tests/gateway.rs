//! End-to-end tests: a test client talks to the gateway binary,
//! which runs the fake MCP server as its child process.

mod common;

use std::process::Command;
use std::time::{Duration, Instant};

use common::{Session, text_of};
use serde_json::{Value, json};

fn outcomes(audit: &[Value]) -> Vec<&str> {
    audit
        .iter()
        .map(|record| record["outcome"].as_str().unwrap())
        .collect()
}

// ---- Milestone 1: pass-through and audit ----

#[tokio::test]
async fn passes_initialize_and_tool_call_through() {
    let mut gateway = Session::gateway("").await;
    let init = gateway.request(1, "initialize", json!({})).await;
    assert_eq!(init["result"]["serverInfo"]["name"], "fake-mcp-server");
    let echo = gateway.call(2, "echo", json!({"text": "hi"})).await;
    assert_eq!(text_of(&echo), "hi");
}

#[tokio::test]
async fn writes_one_audit_record_per_tool_call() {
    let mut gateway = Session::gateway("").await;
    gateway.call(1, "echo", json!({"text": "hi"})).await;
    gateway.call(2, "fail", json!({})).await;
    gateway.call(3, "tool_error", json!({})).await;
    // A request that is not a tool call leaves no record.
    gateway.request(4, "ping", json!({})).await;
    let finished = gateway.finish().await;

    assert_eq!(outcomes(&finished.audit), ["ok", "rpc_error", "tool_error"]);
    let first = &finished.audit[0];
    assert_eq!(first["tool"], "echo");
    assert_eq!(first["arguments"], json!({"text": "hi"}));
    assert_eq!(first["attempts"], 1);
    assert!(first["ts"].as_str().unwrap().ends_with('Z'));
    assert_eq!(finished.audit[1]["detail"], "boom");
}

#[tokio::test]
async fn forwards_child_stderr() {
    let mut gateway = Session::gateway("").await;
    gateway.request(1, "ping", json!({})).await;
    let finished = gateway.finish().await;
    assert!(
        finished.stderr.contains("fake-mcp-server started"),
        "stderr: {}",
        finished.stderr
    );
}

#[tokio::test]
async fn forwards_stray_server_output() {
    let mut gateway = Session::gateway("").await;
    gateway
        .send(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "noise", "arguments": {}}}))
        .await;
    assert_eq!(gateway.recv_raw().await, "not json");
    assert_eq!(text_of(&gateway.recv().await), "ok");
}

#[tokio::test]
async fn forwards_server_batch() {
    let mut gateway = Session::gateway("").await;
    gateway
        .send(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "emit_batch", "arguments": {}}}))
        .await;
    let batch = gateway.recv().await;
    assert_eq!(batch.as_array().unwrap().len(), 2);
    assert_eq!(text_of(&gateway.recv().await), "sent");
}

#[tokio::test]
async fn rejects_client_batch() {
    let mut gateway = Session::gateway("").await;
    gateway
        .send_raw(r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#)
        .await;
    let reply = gateway.recv().await;
    assert_eq!(reply["error"]["code"], -32600);
    assert_eq!(reply["id"], Value::Null);
    // The gateway is still usable after the refusal.
    assert_eq!(
        gateway.request(2, "ping", json!({})).await["result"],
        json!({})
    );
}

#[tokio::test]
async fn answers_pending_call_and_exits_with_child_code() {
    let mut gateway = Session::gateway("").await;
    let reply = gateway.call(9, "crash", json!({})).await;
    assert_eq!(reply["error"]["code"], -32000);
    assert_eq!(
        reply["error"]["message"],
        "MCP server exited before it answered"
    );
    let finished = gateway.wait().await;
    assert_eq!(finished.code, Some(3));
    assert_eq!(outcomes(&finished.audit), ["child_exited"]);
}

#[tokio::test]
async fn exits_zero_when_client_closes_stdin() {
    let mut gateway = Session::gateway("").await;
    gateway.request(1, "ping", json!({})).await;
    let finished = gateway.finish().await;
    assert_eq!(finished.code, Some(0));
    assert_eq!(finished.stdout_rest, "");
}

#[tokio::test]
async fn kills_a_server_that_ignores_stdin_close() {
    // `sleep` never reads stdin, so it does not notice that the client left.
    let config = "[shutdown]\ngrace_ms = 300";
    let script = "echo stubborn-server-started >&2; exec sleep 30";
    let gateway = Session::gateway_with_command(config, &["sh", "-c", script]).await;
    let started = Instant::now();
    let finished = gateway.finish().await;
    let elapsed = started.elapsed();
    assert_eq!(finished.code, Some(0));
    assert!(
        finished.stderr.contains("stubborn-server-started"),
        "stderr: {}",
        finished.stderr
    );
    assert!(
        elapsed >= Duration::from_millis(300),
        "gave no grace period: {elapsed:?}"
    );
    assert!(elapsed < Duration::from_secs(5), "took {elapsed:?}");
}

#[tokio::test]
async fn refuses_to_start_when_audit_file_cannot_open() {
    let gateway = Session::gateway("[audit]\npath = \"/no/such/dir/a.jsonl\"").await;
    let finished = gateway.wait().await;
    assert_eq!(finished.code, Some(1));
    assert_eq!(finished.stdout_rest, "");
    assert!(
        finished.stderr.contains("audit"),
        "stderr: {}",
        finished.stderr
    );
    assert!(
        !finished.stderr.contains("fake-mcp-server started"),
        "stderr: {}",
        finished.stderr
    );
}

#[tokio::test]
async fn reports_missing_server_command() {
    let gateway = Session::gateway_with_command("", &["/no/such/binary"]).await;
    let finished = gateway.wait().await;
    assert_eq!(finished.code, Some(1));
    assert_eq!(finished.stdout_rest, "");
    assert!(
        finished.stderr.contains("/no/such/binary"),
        "stderr: {}",
        finished.stderr
    );
}

#[tokio::test]
async fn reports_invalid_config() {
    let gateway = Session::gateway("[policy]\ndefualt = \"deny\"").await;
    let finished = gateway.wait().await;
    assert_eq!(finished.code, Some(1));
    assert_eq!(finished.stdout_rest, "");
    assert!(
        finished.stderr.contains("defualt"),
        "stderr: {}",
        finished.stderr
    );
}

#[tokio::test]
async fn stops_child_on_sigterm() {
    let mut gateway = Session::gateway("").await;
    gateway.request(1, "initialize", json!({})).await;

    let gateway_pid = gateway.pid().to_string();
    assert!(
        Command::new("kill")
            .args(["-TERM", &gateway_pid])
            .status()
            .unwrap()
            .success()
    );
    let finished = gateway.wait().await;

    let server_pid = finished
        .stderr
        .split("pid=")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or_else(|| panic!("no server pid in stderr: {}", finished.stderr));
    let server_alive = Command::new("kill")
        .args(["-0", server_pid])
        .output()
        .unwrap();
    assert!(
        !server_alive.status.success(),
        "server {server_pid} still runs after SIGTERM"
    );
}

#[tokio::test]
async fn forwards_five_megabyte_line_intact() {
    let mut gateway = Session::gateway("").await;
    let big = "a".repeat(5_000_000);
    let reply = gateway.call(1, "echo", json!({"text": big})).await;
    assert_eq!(text_of(&reply).len(), 5_000_000);
}
