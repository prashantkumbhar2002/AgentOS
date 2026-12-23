//! End-to-end: a client talks to `mcp-sandbox`, which runs the gateway's fake
//! MCP server. Every stdout line of every test must be a protocol message:
//! `Session` checks each one.

mod common;

use std::time::{Duration, Instant};

use common::session::{Session, text_of};
use serde_json::{Value, json};

async fn started(config: &str) -> Session {
    let mut session = Session::start(config);
    session.initialize().await;
    session
}

fn names(answer: &Value) -> Vec<&str> {
    answer["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn the_tool_list_gains_run_code() {
    let mut session = started("").await;
    let answer = session.request("tools/list", json!({})).await;
    let names = names(&answer);
    assert_eq!(names.len(), 11, "{names:?}");
    assert_eq!(names[0], "run_code");
    let text = answer["result"]["tools"][0]["description"]
        .as_str()
        .unwrap();
    assert!(text.contains("echo(args:"), "{text}");
}

#[tokio::test]
async fn a_direct_tool_call_still_works() {
    let mut session = started("").await;
    let answer = session.call("echo", json!({"text": "hi"})).await;
    assert_eq!(text_of(&answer), "hi");
}

#[tokio::test]
async fn a_script_calls_a_tool() {
    let mut session = started("").await;
    let answer = session
        .call_run_code(r#"return await tools.echo({text: "hi"});"#)
        .await;
    assert_eq!(text_of(&answer), "\"hi\"");
}

#[tokio::test]
async fn a_script_sees_tool_and_rpc_errors() {
    let mut session = started("").await;
    let value = session
        .run_ok(
            "const seen = []; \
             for (const name of ['tool_error', 'fail', 'nope']) { \
               try { await tools[name]({}); } catch (e) { seen.push([e.kind, e.message]); } \
             } \
             return seen;",
        )
        .await;
    assert_eq!(
        value,
        json!([
            ["tool_error", "bad input"],
            ["rpc_error", "boom"],
            ["unknown_tool", "no tool named \"nope\""]
        ])
    );
}

#[tokio::test]
async fn a_script_keeps_state_between_calls_of_one_run_only() {
    let mut session = started("").await;
    let value = session
        .run_ok(
            "globalThis.leak = 1; const n = []; \
             for (let i = 0; i < 3; i++) n.push(await tools.counter({})); \
             return n;",
        )
        .await;
    assert_eq!(value, json!(["1", "2", "3"]));
    let value = session
        .run_ok("return [typeof leak, await tools.counter({})];")
        .await;
    assert_eq!(value, json!(["undefined", "4"]));
}

#[tokio::test]
async fn structured_content_reaches_the_script() {
    let mut session = started("").await;
    let value = session
        .run_ok(
            "const r = await tools.raw({result: {structuredContent: {n: 5}, content: []}}); \
             return r.n;",
        )
        .await;
    assert_eq!(value, json!(5));
}

#[tokio::test]
async fn a_limit_gives_an_error_result_and_the_server_goes_on() {
    let mut session = started("[limits]\ncompute_ms = 100").await;
    let answer = session.call_run_code("while (true) {}").await;
    assert_eq!(answer["result"]["isError"], true);
    assert!(text_of(&answer).contains("limit_compute"), "{answer}");
    assert_eq!(session.run_ok("return 1;").await, json!(1));
}

#[tokio::test]
async fn a_run_that_waits_too_long_ends_at_the_total_time_limit() {
    let mut session = started("[limits]\ntimeout_ms = 300").await;
    let sent = Instant::now();
    let answer = session.call_run_code("await tools.slow({ms: 5000});").await;
    assert!(sent.elapsed() < Duration::from_millis(3000));
    assert!(text_of(&answer).contains("limit_time"), "{answer}");
    let log = session.log_records(1).await;
    assert_eq!(log[0]["tool_calls"][0]["outcome"], "cancelled");
}

#[tokio::test]
async fn runs_wait_for_tools_at_the_same_time() {
    let mut session = started("").await;
    // Warm up, so that the measured time is only the waits.
    session.run_ok("return 1;").await;
    let sent = Instant::now();
    let mut ids = Vec::new();
    for _ in 0..4 {
        let params = json!({"name": "run_code",
            "arguments": {"code": "return await tools.slow({ms: 1000});"}});
        ids.push(session.post("tools/call", params).await);
    }
    let mut open = ids.clone();
    while !open.is_empty() {
        let answer = session.recv().await;
        assert_eq!(text_of(&answer), "\"done\"");
        open.retain(|id| answer["id"] != *id);
    }
    // One after the other would take 4 s.
    assert!(
        sent.elapsed() < Duration::from_millis(3000),
        "{:?}",
        sent.elapsed()
    );
}

#[tokio::test]
async fn cancel_stops_a_run_that_waits_for_a_slow_tool() {
    let mut session = started("").await;
    let params = json!({"name": "run_code",
        "arguments": {"code": "return await tools.slow({ms: 10000});"}});
    let id = session.post("tools/call", params).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    session.cancel(id).await;
    let log = session.log_records(1).await;
    assert_eq!(log[0]["outcome"], "cancelled");
    assert!(log[0]["duration_ms"].as_u64().unwrap() < 5000);
    // The next answer is the one for the later call: the cancelled request gets none.
    let later = session
        .post(
            "tools/call",
            json!({"name": "echo", "arguments": {"text": "on"}}),
        )
        .await;
    assert_eq!(session.recv().await["id"], later);
}

#[tokio::test]
async fn the_run_log_has_one_record_per_run() {
    let mut session = started("").await;
    session
        .run_ok(r#"return await tools.echo({text: "hi"});"#)
        .await;
    session.call_run_code("throw new Error('x');").await;
    let finished = session.finish().await;
    assert_eq!(finished.log.len(), 2);
    assert_eq!(finished.log[0]["run"], "r-000001");
    assert_eq!(finished.log[0]["outcome"], "ok");
    assert_eq!(finished.log[0]["tool_calls"][0]["tool"], "echo");
    assert_eq!(finished.log[0]["tool_calls"][0]["outcome"], "ok");
    assert_eq!(finished.log[1]["run"], "r-000002");
    assert_eq!(finished.log[1]["outcome"], "script_error");
    assert_eq!(finished.code, Some(0));
}

#[tokio::test]
async fn hide_others_leaves_one_tool() {
    let mut session = started("[tools]\nhide_others = true").await;
    let answer = session.request("tools/list", json!({})).await;
    assert_eq!(names(&answer), ["run_code"]);
    let value = session
        .run_ok(r#"return await tools.echo({text: "hi"});"#)
        .await;
    assert_eq!(value, json!("hi"));
}

#[tokio::test]
async fn child_exit_during_a_run_ends_the_sandbox() {
    let mut session = started("").await;
    let answer = session.call_run_code("await tools.crash({});").await;
    assert_eq!(answer["error"]["code"], -32000, "{answer}");
    let finished = session.wait().await;
    assert_eq!(finished.code, Some(3));
    assert_eq!(finished.log.len(), 1);
    assert_eq!(finished.log[0]["outcome"], "cancelled");
}

#[tokio::test]
async fn client_close_ends_the_child() {
    let session = started("").await;
    let closed = Instant::now();
    // `finish` also waits for the child: it holds the same stderr.
    let finished = session.finish().await;
    assert!(
        closed.elapsed() < Duration::from_secs(2),
        "{:?}",
        closed.elapsed()
    );
    assert_eq!(finished.code, Some(0));
    assert!(finished.stderr.contains("fake-mcp-server started"));
}

#[tokio::test]
async fn client_close_during_a_run_ends_and_logs_it() {
    let mut session = started("").await;
    let params = json!({"name": "run_code",
        "arguments": {"code": "return await tools.slow({ms: 10000});"}});
    session.post("tools/call", params).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let finished = session.finish().await;
    assert_eq!(finished.code, Some(0));
    assert_eq!(finished.log.len(), 1);
    assert_eq!(finished.log[0]["outcome"], "cancelled");
}

#[tokio::test]
async fn sigterm_ends_both_processes() {
    let session = started("").await;
    let pid = nix::unistd::Pid::from_raw(session.pid());
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).unwrap();
    // Stdin stays open: only the signal can end the process.
    let finished = session.wait().await;
    assert_eq!(finished.code, Some(0));
}

#[tokio::test]
async fn a_start_error_exits_2() {
    for (config, command) in [
        ("[limits]\nnonsense = 1", "true"),
        ("[scan]\ndisable = [\"nope\"]", "true"),
        ("[log]\npath = \"/no/such/folder/x.jsonl\"", "true"),
        ("", "/no/such/server"),
    ] {
        let finished = Session::start_with(config, &[command]).wait().await;
        assert_eq!(finished.code, Some(2), "{config} {}", finished.stderr);
        assert!(
            finished.stderr.starts_with("mcp-sandbox: "),
            "{}",
            finished.stderr
        );
    }
}

#[tokio::test]
async fn tool_data_in_a_tool_name_stays_out_of_the_log() {
    let mut session = started("").await;
    session
        .run_ok(
            "const s = await tools.echo({text: ['MAR', 'KER'].join('')}); \
             try { await tools[s]({}); } catch (e) {} \
             try { await tools[s.repeat(1000000)]({}); } catch (e) {} \
             return 1;",
        )
        .await;
    let log = session.log_records(1).await;
    assert_eq!(log[0]["tool_calls"][1]["tool"], "(unknown)");
    assert_eq!(log[0]["tool_calls"][2]["tool"], "(unknown)");
    assert!(!log[0].to_string().contains("MARKER"));
}
