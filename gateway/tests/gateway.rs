//! End-to-end tests: a test client talks to the gateway binary,
//! which runs the fake MCP server as its child process.

mod common;

use std::process::Command;
use std::time::{Duration, Instant};

use common::{FAKE_SERVER, Session, text_of};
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

/// The pid a process printed on stderr as `<label>=<pid>`.
fn pid_after<'a>(stderr: &'a str, label: &str) -> &'a str {
    stderr
        .split(label)
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or_else(|| panic!("no {label} in stderr: {stderr}"))
}

fn is_running(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid])
        .output()
        .unwrap()
        .status
        .success()
}

fn send_sigterm(pid: u32) {
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
}

#[tokio::test]
async fn stops_child_on_sigterm() {
    // The server ignores a closed stdin, so only the gateway can stop it.
    // Without the signal handler the gateway would die at once and leave it running.
    let config = "[shutdown]\ngrace_ms = 200";
    let mut gateway = Session::gateway_with_command(config, &[FAKE_SERVER, "--linger"]).await;
    gateway.request(1, "initialize", json!({})).await;

    send_sigterm(gateway.pid());
    let finished = gateway.wait().await;

    // A normal exit, not a death by signal.
    assert_eq!(finished.code, Some(0));
    let server_pid = pid_after(&finished.stderr, "pid=");
    assert!(
        !is_running(server_pid),
        "server {server_pid} still runs after SIGTERM"
    );
}

#[tokio::test]
async fn sigterm_stops_a_server_behind_a_wrapper() {
    // Many servers are started through a wrapper like `npx` or a shell script.
    // The real server is then a grandchild of the gateway.
    let script = "sleep 60 & echo grandchild=$! >&2; wait";
    let config = "[shutdown]\ngrace_ms = 200";
    let gateway = Session::gateway_with_command(config, &["sh", "-c", script]).await;
    // Give the shell time to start its child.
    tokio::time::sleep(Duration::from_millis(300)).await;

    send_sigterm(gateway.pid());
    let finished = gateway.wait().await;

    assert_eq!(finished.code, Some(0));
    let grandchild = pid_after(&finished.stderr, "grandchild=");
    assert!(
        !is_running(grandchild),
        "grandchild {grandchild} still runs after SIGTERM"
    );
}

#[tokio::test]
async fn answers_and_records_calls_in_flight_when_it_kills_the_server() {
    let config = "[shutdown]\ngrace_ms = 200";
    let mut gateway = Session::gateway_with_command(config, &[FAKE_SERVER, "--linger"]).await;
    gateway
        .send(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "slow", "arguments": {"ms": 20000}}}))
        .await;
    // A round trip proves the gateway has read the call.
    gateway.request(2, "ping", json!({})).await;

    // The client leaves. The server ignores that and is killed after the grace period.
    let finished = gateway.finish().await;

    assert_eq!(finished.code, Some(0));
    assert_eq!(outcomes(&finished.audit), ["child_exited"]);
    let reply: Value = serde_json::from_str(finished.stdout_rest.trim()).unwrap();
    assert_eq!(reply["id"], 1);
    assert_eq!(reply["error"]["code"], -32000);
}

#[tokio::test]
async fn forwards_five_megabyte_line_intact() {
    let mut gateway = Session::gateway("").await;
    let big = "a".repeat(5_000_000);
    let reply = gateway.call(1, "echo", json!({"text": big})).await;
    assert_eq!(text_of(&reply).len(), 5_000_000);
}

// ---- Milestone 2: policy ----

fn tool_names(list_response: &Value) -> Vec<&str> {
    list_response["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn denies_tool_by_name() {
    let mut gateway = Session::gateway("[policy]\ndeny = [\"crash\"]").await;
    let denied = gateway.call(1, "crash", json!({})).await;
    assert_eq!(denied["result"]["isError"], true);
    assert_eq!(
        text_of(&denied),
        "Blocked by gateway policy: tool \"crash\" is on the deny list"
    );
    // The call never reached the server, so the server is still alive.
    let echo = gateway.call(2, "echo", json!({"text": "still here"})).await;
    assert_eq!(text_of(&echo), "still here");

    let finished = gateway.finish().await;
    assert_eq!(outcomes(&finished.audit), ["denied", "ok"]);
    assert_eq!(
        finished.audit[0]["detail"],
        "tool \"crash\" is on the deny list"
    );
}

#[tokio::test]
async fn hides_denied_tool_in_list() {
    let mut gateway = Session::gateway("[policy]\ndeny = [\"crash\"]").await;
    let list = gateway.request(1, "tools/list", json!({})).await;
    let names = tool_names(&list);
    assert!(!names.contains(&"crash"), "names: {names:?}");
    assert!(names.contains(&"echo"), "names: {names:?}");
    assert_eq!(names.len(), 9);
}

#[tokio::test]
async fn default_deny_shows_and_runs_only_allowed_tools() {
    let config = "[policy]\ndefault = \"deny\"\nallow = [\"echo\"]";
    let mut gateway = Session::gateway(config).await;
    let list = gateway.request(1, "tools/list", json!({})).await;
    assert_eq!(tool_names(&list), ["echo"]);
    let denied = gateway.call(2, "counter", json!({})).await;
    assert_eq!(
        text_of(&denied),
        "Blocked by gateway policy: tool \"counter\" is not allowed by default"
    );
    assert_eq!(
        text_of(&gateway.call(3, "echo", json!({"text": "ok"})).await),
        "ok"
    );
}

#[tokio::test]
async fn denies_by_argument_rule() {
    let config = r#"
        [[policy.argument_rules]]
        tool = "echo"
        path = "text"
        pattern = "^secret"
    "#;
    let mut gateway = Session::gateway(config).await;
    let denied = gateway
        .call(1, "echo", json!({"text": "secret plan"}))
        .await;
    assert_eq!(denied["result"]["isError"], true);
    assert_eq!(
        text_of(&denied),
        "Blocked by gateway policy: argument \"text\" of tool \"echo\" matches a blocked pattern"
    );
    let allowed = gateway.call(2, "echo", json!({"text": "hello"})).await;
    assert_eq!(text_of(&allowed), "hello");
}

#[tokio::test]
async fn reports_invalid_policy_pattern() {
    let config = "[[policy.argument_rules]]\ntool = \"x\"\npath = \"p\"\npattern = \"(\"";
    let finished = Session::gateway(config).await.wait().await;
    assert_eq!(finished.code, Some(1));
    assert_eq!(finished.stdout_rest, "");
    assert!(
        finished.stderr.contains("pattern"),
        "stderr: {}",
        finished.stderr
    );
    assert!(
        !finished.stderr.contains("fake-mcp-server started"),
        "stderr: {}",
        finished.stderr
    );
}

// ---- Milestone 3: timeouts ----

const SLOW_TIMEOUT: &str = "[tools.slow]\ntimeout_ms = 100";

#[tokio::test]
async fn times_out_slow_tool() {
    let mut gateway = Session::gateway(SLOW_TIMEOUT).await;
    let started = Instant::now();
    let reply = gateway.call(1, "slow", json!({"ms": 2000})).await;
    // The tool sleeps for 2 s. An answer well before that came from the gateway.
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "took {:?}",
        started.elapsed()
    );
    assert_eq!(reply["result"]["isError"], true);
    assert_eq!(text_of(&reply), "Tool \"slow\" timed out after 100 ms");

    // The gateway still works after a timeout.
    assert_eq!(
        text_of(&gateway.call(2, "echo", json!({"text": "hi"})).await),
        "hi"
    );

    let finished = gateway.finish().await;
    assert!(
        finished.stderr.contains("cancelled 1"),
        "stderr: {}",
        finished.stderr
    );
    assert_eq!(outcomes(&finished.audit), ["timeout", "ok"]);
}

#[tokio::test]
async fn fast_call_beats_its_timeout() {
    let mut gateway = Session::gateway(SLOW_TIMEOUT).await;
    let reply = gateway.call(1, "slow", json!({"ms": 10})).await;
    assert_eq!(text_of(&reply), "done");
    // Wait past the timeout: the timer of the finished call must do nothing.
    tokio::time::sleep(Duration::from_millis(200)).await;
    gateway
        .send(json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}))
        .await;
    assert_eq!(gateway.recv().await["id"], 2);
    assert_eq!(outcomes(&gateway.finish().await.audit), ["ok"]);
}

#[tokio::test]
async fn drops_late_response_after_timeout() {
    let mut gateway = Session::gateway(SLOW_TIMEOUT).await;
    let reply = gateway.call(1, "slow", json!({"ms": 300})).await;
    assert_eq!(reply["result"]["isError"], true);

    // The server still answers call 1 after the timeout. Wait until the
    // gateway has seen that answer and recorded it.
    let audit = gateway.audit_records(2).await;
    assert_eq!(outcomes(&audit), ["timeout", "late_response"]);

    // The late answer was not forwarded: the next line is the ping reply.
    gateway
        .send(json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}))
        .await;
    assert_eq!(gateway.recv().await["id"], 2);
}

#[tokio::test]
async fn forwards_client_cancel_and_sends_no_reply() {
    let mut gateway = Session::gateway(SLOW_TIMEOUT).await;
    gateway
        .send(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "slow", "arguments": {"ms": 300}}}))
        .await;
    gateway
        .send(
            json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": {"requestId": 1, "reason": "user stopped"}}),
        )
        .await;

    // Wait until the server's answer to the cancelled call has come and gone.
    // By then the 100 ms timeout has passed as well.
    let audit = gateway.audit_records(2).await;
    assert_eq!(outcomes(&audit), ["cancelled", "late_response"]);

    // Neither a timeout reply nor the late answer reached the client.
    gateway
        .send(json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}))
        .await;
    assert_eq!(gateway.recv().await["id"], 2);

    let finished = gateway.finish().await;
    assert!(
        finished.stderr.contains("cancelled 1"),
        "stderr: {}",
        finished.stderr
    );
}

// ---- Milestone 3: retries ----

#[tokio::test]
async fn retries_flaky_tool() {
    let config = "[tools.flaky]\nretry = true\n[retry]\nbackoff_ms = 10";
    let mut gateway = Session::gateway(config).await;
    let reply = gateway.call(1, "flaky", json!({"fail_times": 2})).await;
    assert_eq!(reply["id"], 1);
    assert_eq!(text_of(&reply), "recovered");

    let finished = gateway.finish().await;
    assert_eq!(finished.audit.len(), 1);
    assert_eq!(finished.audit[0]["outcome"], "ok");
    assert_eq!(finished.audit[0]["attempts"], 3);
}

#[tokio::test]
async fn gives_up_on_flaky_tool_after_max_attempts() {
    let config = "[tools.flaky]\nretry = true\n[retry]\nmax_attempts = 2\nbackoff_ms = 10";
    let mut gateway = Session::gateway(config).await;
    let reply = gateway.call(1, "flaky", json!({"fail_times": 5})).await;
    assert_eq!(reply["id"], 1);
    assert_eq!(reply["error"]["message"], "flaky");

    let finished = gateway.finish().await;
    assert_eq!(finished.audit.len(), 1);
    assert_eq!(finished.audit[0]["outcome"], "rpc_error");
    assert_eq!(finished.audit[0]["attempts"], 2);
}

#[tokio::test]
async fn does_not_retry_unmarked_tool() {
    let mut gateway = Session::gateway("").await;
    let reply = gateway.call(1, "flaky", json!({"fail_times": 2})).await;
    assert_eq!(reply["error"]["message"], "flaky");
    let finished = gateway.finish().await;
    assert_eq!(finished.audit[0]["attempts"], 1);
}

// ---- Milestone 3: result cache ----

#[tokio::test]
async fn serves_repeat_call_from_cache() {
    let mut gateway = Session::gateway("[tools.counter]\ncache_ttl_ms = 60000").await;
    // The server counts its calls, so a repeated "1" proves it was not asked again.
    assert_eq!(text_of(&gateway.call(1, "counter", json!({})).await), "1");
    let cached = gateway.call(2, "counter", json!({})).await;
    assert_eq!(cached["id"], 2);
    assert_eq!(text_of(&cached), "1");
    assert_eq!(
        text_of(&gateway.call(3, "counter", json!({"x": 1})).await),
        "2"
    );

    let finished = gateway.finish().await;
    assert_eq!(outcomes(&finished.audit), ["ok", "cache_hit", "ok"]);
}

#[tokio::test]
async fn does_not_cache_without_a_ttl() {
    let mut gateway = Session::gateway("").await;
    assert_eq!(text_of(&gateway.call(1, "counter", json!({})).await), "1");
    assert_eq!(text_of(&gateway.call(2, "counter", json!({})).await), "2");
}

// ---- The client side fails closed ----

#[tokio::test]
async fn refuses_a_client_line_it_cannot_read() {
    let mut gateway = Session::gateway("[policy]\ndeny = [\"crash\"]").await;
    // Two messages on one line, split by a carriage return. A server that
    // treats a carriage return as a line end would run the second one.
    let hidden_call = json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call",
        "params": {"name": "crash", "arguments": {}}});
    let line = format!(
        "{}\r{hidden_call}",
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
    );
    gateway.send_raw(&line).await;
    gateway
        .send(json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}))
        .await;

    let refusal = gateway.recv().await;
    assert_eq!(refusal["id"], Value::Null);
    assert_eq!(refusal["error"]["code"], -32700);
    assert_eq!(gateway.recv().await["id"], 2);
}

// ---- Scanning ----

/// Token-shaped, and put together at run time.
fn token() -> String {
    format!("ghp_{}", "A".repeat(36))
}

#[tokio::test]
async fn audit_file_never_holds_a_secret_from_arguments() {
    let mut gateway = Session::gateway("[scan.results]\naction = \"off\"").await;
    let echo = gateway.call(1, "echo", json!({"text": token()})).await;
    // The call itself is untouched: the server got the token and sent it back.
    assert_eq!(text_of(&echo), token());
    let finished = gateway.finish().await;

    let record = &finished.audit[0];
    assert_eq!(
        record["arguments"],
        json!({"text": "[REDACTED:github_token]"})
    );
    assert_eq!(
        record["findings"],
        json!([{"where": "arguments", "rule": "github_token", "count": 1}])
    );
    assert!(!finished.audit_text.contains(&token()));
}

#[tokio::test]
async fn blocks_a_call_with_a_secret_in_its_arguments() {
    let mut gateway = Session::gateway("[scan.arguments]\naction = \"block\"").await;
    let blocked = gateway.call(1, "echo", json!({"text": token()})).await;
    assert_eq!(blocked["result"]["isError"], true);
    let text = text_of(&blocked);
    assert!(text.contains("Blocked by gateway scan"), "{text}");
    assert!(text.contains("github_token"), "{text}");
    assert!(!text.contains(&token()), "{text}");

    let echo = gateway.call(2, "echo", json!({"text": "hi"})).await;
    assert_eq!(text_of(&echo), "hi");
    let finished = gateway.finish().await;
    assert_eq!(outcomes(&finished.audit), ["denied", "ok"]);
    assert!(!finished.audit_text.contains(&token()));
}

#[tokio::test]
async fn sends_redacted_arguments_to_the_server() {
    let config = "[scan.arguments]\naction = \"redact\"\n[scan.results]\naction = \"off\"";
    let mut gateway = Session::gateway(config).await;
    // The server echoes what it received.
    let echo = gateway.call(1, "echo", json!({"text": token()})).await;
    assert_eq!(text_of(&echo), "[REDACTED:github_token]");
}

#[tokio::test]
async fn replaces_a_secret_in_a_tool_result() {
    let mut gateway = Session::gateway("").await;
    let echo = gateway.call(1, "echo", json!({"text": token()})).await;
    assert_eq!(echo["id"], 1);
    assert_eq!(text_of(&echo), "[REDACTED:github_token]");
    let finished = gateway.finish().await;

    let record = &finished.audit[0];
    assert_eq!(record["outcome"], "ok");
    assert_eq!(
        record["findings"],
        json!([{"where": "arguments", "rule": "github_token", "count": 1},
            {"where": "result", "rule": "github_token", "count": 1}])
    );
    assert!(!finished.audit_text.contains(&token()));
}

#[tokio::test]
async fn blocks_a_tool_result_when_configured() {
    let mut gateway = Session::gateway("[scan.results]\naction = \"block\"").await;
    let blocked = gateway.call(1, "echo", json!({"text": token()})).await;
    assert_eq!(blocked["result"]["isError"], true);
    assert_eq!(
        text_of(&blocked),
        "Blocked by gateway scan: the tool result holds sensitive data (rules: github_token)"
    );
    let clean = gateway.call(2, "echo", json!({"text": "hi"})).await;
    assert_eq!(text_of(&clean), "hi");
    let finished = gateway.finish().await;
    assert_eq!(outcomes(&finished.audit), ["result_blocked", "ok"]);
    assert!(!finished.audit_text.contains(&token()));
}

#[tokio::test]
async fn leaves_image_data_alone() {
    let mut gateway = Session::gateway("").await;
    let result = json!({"content": [
        {"type": "image", "data": token(), "mimeType": "image/png"},
        {"type": "text", "text": token()}]});
    let reply = gateway.call(1, "raw", json!({"result": result})).await;
    // The image bytes are not text to scan. The text item next to them is.
    assert_eq!(reply["result"]["content"][0]["data"], token());
    assert_eq!(
        reply["result"]["content"][1]["text"],
        "[REDACTED:github_token]"
    );
}

#[tokio::test]
async fn redacts_a_large_result_in_time() {
    let mut gateway = Session::gateway("").await;
    let filler = "x ".repeat(1_250_000);
    // The space after the token ends it. Without it, the "x" that follows reads as one more token character.
    let text = format!("{filler}{} {filler}", token());
    let marker = "[REDACTED:github_token]";

    let started = Instant::now();
    let reply = gateway.call(1, "echo", json!({"text": text})).await;
    assert!(started.elapsed() < Duration::from_secs(10));

    let received = text_of(&reply);
    assert_eq!(received.len(), text.len() - token().len() + marker.len());
    assert_eq!(received, format!("{filler}{marker} {filler}"));
}
