//! The fake MCP server is the fixture for the gateway tests.
//! These tests pin its behaviour without the gateway in between.

mod common;

use common::{Session, text_of};
use serde_json::json;

#[tokio::test]
async fn initialize_names_the_server() {
    let mut server = Session::fake_server().await;
    let response = server.request(1, "initialize", json!({})).await;
    assert_eq!(response["result"]["serverInfo"]["name"], "fake-mcp-server");
    assert_eq!(response["result"]["protocolVersion"], "2025-06-18");
}

#[tokio::test]
async fn lists_its_tools() {
    let mut server = Session::fake_server().await;
    let response = server.request(1, "tools/list", json!({})).await;
    let names: Vec<&str> = response["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "echo",
            "slow",
            "fail",
            "tool_error",
            "flaky",
            "counter",
            "crash",
            "emit_batch",
            "noise",
            "raw"
        ]
    );
}

#[tokio::test]
async fn raw_returns_its_result_argument() {
    let mut server = Session::fake_server().await;
    let result = json!({"content": [{"type": "image", "data": "aGk=", "mimeType": "image/png"}],
        "structuredContent": {"n": 1}});
    let response = server.call(1, "raw", json!({"result": result})).await;
    assert_eq!(response["result"], result);
}

#[tokio::test]
async fn unknown_method_is_an_error() {
    let mut server = Session::fake_server().await;
    let response = server.request(1, "resources/list", json!({})).await;
    assert_eq!(response["error"]["code"], -32601);
}

#[tokio::test]
async fn echo_returns_text() {
    let mut server = Session::fake_server().await;
    let response = server.call(1, "echo", json!({"text": "hi"})).await;
    assert_eq!(text_of(&response), "hi");
}

#[tokio::test]
async fn fail_returns_rpc_error() {
    let mut server = Session::fake_server().await;
    let response = server.call(1, "fail", json!({})).await;
    assert_eq!(response["error"]["code"], -32000);
    assert_eq!(response["error"]["message"], "boom");
}

#[tokio::test]
async fn tool_error_returns_is_error_result() {
    let mut server = Session::fake_server().await;
    let response = server.call(1, "tool_error", json!({})).await;
    assert_eq!(response["result"]["isError"], true);
    assert_eq!(text_of(&response), "bad input");
}

#[tokio::test]
async fn flaky_recovers_after_failures() {
    let mut server = Session::fake_server().await;
    let first = server.call(1, "flaky", json!({"fail_times": 2})).await;
    let second = server.call(2, "flaky", json!({"fail_times": 2})).await;
    let third = server.call(3, "flaky", json!({"fail_times": 2})).await;
    assert_eq!(first["error"]["message"], "flaky");
    assert_eq!(second["error"]["message"], "flaky");
    assert_eq!(text_of(&third), "recovered");
}

#[tokio::test]
async fn counter_counts_calls() {
    let mut server = Session::fake_server().await;
    let first = server.call(1, "counter", json!({})).await;
    let second = server.call(2, "counter", json!({})).await;
    assert_eq!(text_of(&first), "1");
    assert_eq!(text_of(&second), "2");
}

#[tokio::test]
async fn slow_does_not_block_echo() {
    let mut server = Session::fake_server().await;
    server
        .send(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "slow", "arguments": {"ms": 500}}}))
        .await;
    server
        .send(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "echo", "arguments": {"text": "hi"}}}))
        .await;
    let first = server.recv().await;
    let second = server.recv().await;
    assert_eq!(first["id"], 2);
    assert_eq!(second["id"], 1);
    assert_eq!(text_of(&second), "done");
}

#[tokio::test]
async fn emit_batch_writes_an_array_before_its_result() {
    let mut server = Session::fake_server().await;
    server
        .send(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "emit_batch", "arguments": {}}}))
        .await;
    let batch = server.recv().await;
    let result = server.recv().await;
    assert_eq!(batch.as_array().unwrap().len(), 2);
    assert_eq!(text_of(&result), "sent");
}

#[tokio::test]
async fn noise_writes_a_non_json_line_before_its_result() {
    let mut server = Session::fake_server().await;
    server
        .send(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "noise", "arguments": {}}}))
        .await;
    assert_eq!(server.recv_raw().await, "not json");
    assert_eq!(text_of(&server.recv().await), "ok");
}

#[tokio::test]
async fn reports_a_cancel_on_stderr() {
    let mut server = Session::fake_server().await;
    server
        .send(
            json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": {"requestId": 7, "reason": "test"}}),
        )
        .await;
    // A round trip proves the server has read the notification.
    server.request(1, "ping", json!({})).await;
    let finished = server.finish().await;
    assert!(
        finished.stderr.contains("cancelled 7"),
        "stderr: {}",
        finished.stderr
    );
}

#[tokio::test]
async fn crash_exits_with_code_3() {
    let mut server = Session::fake_server().await;
    server
        .send(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "crash", "arguments": {}}}))
        .await;
    let finished = server.wait().await;
    assert_eq!(finished.code, Some(3));
}

#[tokio::test]
async fn exits_zero_on_stdin_close() {
    let server = Session::fake_server().await;
    let finished = server.finish().await;
    assert_eq!(finished.code, Some(0));
    assert!(
        finished.stderr.contains("fake-mcp-server started pid="),
        "stderr: {}",
        finished.stderr
    );
}
