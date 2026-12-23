//! The full chain: client -> `mcp-sandbox` -> `mcp-gateway` -> MCP server.
//! Every tool call of a script passes the gateway's policy, scan, and audit.

mod common;

use common::session::{Session, fake_server, gateway, text_of};
use serde_json::{Value, json};

/// The chain with this `gateway.toml` text, after the handshake.
async fn chain(gateway_config: &str) -> Session {
    let folder = tempfile::tempdir().unwrap();
    let config = folder.path().join("gateway.toml");
    std::fs::write(&config, gateway_config).unwrap();
    let (gateway, server) = (gateway(), fake_server());
    let command = [
        gateway.to_str().unwrap(),
        "--config",
        config.to_str().unwrap(),
        "--",
        server.to_str().unwrap(),
    ];
    let mut session = Session::start_in(folder, "", &command);
    session.initialize().await;
    session
}

/// The gateway's audit records.
fn audit(session: &Session) -> Vec<Value> {
    std::fs::read_to_string(session.folder().join("mcp-gateway-audit.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn outcomes(calls: &Value) -> Vec<&str> {
    calls
        .as_array()
        .unwrap()
        .iter()
        .map(|call| call["outcome"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn a_script_runs_under_gateway_policy() {
    let mut session = chain(
        "[policy]\ndeny = [\"crash\"]\n\
         [[policy.argument_rules]]\ntool = \"echo\"\npath = \"text\"\npattern = \"^forbidden\"",
    )
    .await;

    let list = session.request("tools/list", json!({})).await;
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(names[0], "run_code");
    assert!(
        names.contains(&"echo") && !names.contains(&"crash"),
        "{names:?}"
    );

    let value = session
        .run_ok(
            r#"
            const out = [];
            out.push(await tools.echo({ text: "hello" }));
            try { await tools.echo({ text: "forbidden word" }); }
            catch (e) { out.push([e.kind, e.message.startsWith("Blocked by gateway policy")]); }
            try { await tools.crash({}); } catch (e) { out.push(e.kind); }
            return out;
            "#,
        )
        .await;
    assert_eq!(
        value,
        json!(["hello", ["tool_error", true], "unknown_tool"])
    );

    let log = session.log_records(1).await;
    assert_eq!(
        outcomes(&log[0]["tool_calls"]),
        ["ok", "tool_error", "unknown_tool"]
    );
    // The gateway writes a record after its answer, so wait until it has both.
    for _ in 0..500 {
        if audit(&session).len() >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let audit = audit(&session);
    let seen: Vec<_> = audit
        .iter()
        .map(|record| (&record["tool"], &record["outcome"]))
        .collect();
    assert_eq!(
        seen,
        [
            (&json!("echo"), &json!("ok")),
            (&json!("echo"), &json!("denied"))
        ]
    );
}

#[tokio::test]
async fn a_secret_in_a_script_argument_meets_the_gateway_scanner() {
    // Results are not scanned here, so only the argument scan can change the text.
    let mut session =
        chain("[scan.arguments]\naction = \"redact\"\n[scan.results]\naction = \"off\"").await;
    // Built at run time, so that no complete token is in the repository.
    let token = format!("ghp_{}", "A".repeat(36));
    let answer = session
        .call_run_code(&format!("return await tools.echo({{text: \"{token}\"}});"))
        .await;
    assert_eq!(text_of(&answer), "\"[REDACTED:github_token]\"");

    let log = session.log_records(1).await[0]["code"].to_string();
    assert!(log.contains("[REDACTED:github_token]"), "{log}");
    assert!(!log.contains(&token), "{log}");
}

#[tokio::test]
async fn a_client_that_leaves_ends_the_whole_chain() {
    let session = chain("").await;
    // `finish` waits until every process that holds stderr is gone.
    let finished = session.finish().await;
    assert_eq!(finished.code, Some(0));
    assert!(finished.stderr.contains("fake-mcp-server started"));
}
