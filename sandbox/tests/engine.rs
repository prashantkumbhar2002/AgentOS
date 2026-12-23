//! What a script can do and what it gets back.

mod common;

use common::FakeTools;
use sandbox::{CallOutcome, FailureKind, Outcome};
use serde_json::json;

#[test]
fn runs_a_script_and_returns_its_value() {
    let report = common::run("return 1 + 1;");
    assert_eq!(report.outcome, Outcome::Ok);
    assert_eq!(report.value.as_deref(), Some("2"));
}

// ---- The script surface ----

#[test]
fn await_works_in_the_body() {
    assert_eq!(
        common::eval("const x = await Promise.resolve(20); return x + 1;"),
        json!(21)
    );
}

#[test]
fn no_return_gives_null() {
    let report = common::run("const a = 1;");
    assert_eq!(report.outcome, Outcome::Ok);
    assert_eq!(report.value.as_deref(), Some("null"));
}

#[test]
fn returns_objects_as_json() {
    assert_eq!(
        common::eval(r#"return { a: [1, "x", null] };"#),
        json!({"a": [1, "x", null]})
    );
}

#[test]
fn console_is_captured() {
    let report = common::run(r#"console.log("a", 1, {b:2}); console.warn("w"); return 0;"#);
    assert_eq!(report.outcome, Outcome::Ok);
    assert_eq!(report.console, "a 1 {\"b\":2}\n[warn] w\n");
}

#[test]
fn a_thrown_error_reports_name_message_and_line() {
    let report = common::run("const a = 1;\nconst b = 2;\nthrow new TypeError(\"boom\");");
    let error = common::script_error(&report);
    assert_eq!(error.name, "TypeError");
    assert_eq!(error.message, "boom");
    assert_eq!(error.line, Some(3));
    assert!(error.column.is_some());
    assert_eq!(report.value, None);
}

#[test]
fn a_syntax_error_reports_its_line() {
    let report = common::run("const a = 1;\nconst = ;");
    let error = common::script_error(&report);
    assert_eq!(error.name, "SyntaxError");
    assert_eq!(error.line, Some(2));
}

#[test]
fn a_thrown_value_that_is_not_an_error() {
    let report = common::run(r#"throw "plain";"#);
    let error = common::script_error(&report);
    assert_eq!(error.name, "Error");
    assert_eq!(error.message, "plain");
}

#[test]
fn a_promise_that_never_settles_is_an_error() {
    let report = common::run("await new Promise(() => {});");
    assert_eq!(common::script_error(&report).name, "NeverSettled");
}

#[test]
fn a_result_that_is_not_json_is_an_error() {
    for code in ["return 10n;", "const a = {}; a.a = a; return a;"] {
        let report = common::run(code);
        assert_eq!(
            common::script_error(&report).name,
            "ResultNotJson",
            "{code}"
        );
    }
}

#[test]
fn date_and_random_work() {
    assert_eq!(
        common::eval("return [typeof Date.now(), Math.random() < 1];"),
        json!(["number", true])
    );
}

#[test]
fn text_outside_ascii_round_trips() {
    let report = common::run(r#"console.log("héllo 日本"); return "→";"#);
    assert_eq!(report.console, "héllo 日本\n");
    assert_eq!(common::value(&report), json!("→"));
}

// ---- Tool calls ----

fn outcomes(report: &sandbox::RunReport) -> Vec<(&str, CallOutcome)> {
    report
        .tool_calls
        .iter()
        .map(|call| (call.tool.as_str(), call.outcome))
        .collect()
}

#[test]
fn a_tool_call_returns_the_tools_value() {
    let mut tools = FakeTools::new().returns("add", json!({"sum": 3}));
    let report = common::run_tools(
        "const r = await tools.add({a:1,b:2}); return r.sum;",
        &mut tools,
    );
    assert_eq!(common::value(&report), json!(3));
    assert_eq!(tools.calls, [("add".to_string(), json!({"a": 1, "b": 2}))]);
    assert_eq!(outcomes(&report), [("add", CallOutcome::Ok)]);
}

#[test]
fn calls_run_in_order() {
    let mut tools = FakeTools::new()
        .returns("a", json!(1))
        .returns("b", json!(2));
    let report = common::run_tools(
        "await tools.a({}); await tools.b({}); return 0;",
        &mut tools,
    );
    assert_eq!(report.outcome, Outcome::Ok);
    assert_eq!(tools.names_called(), ["a", "b"]);
}

#[test]
fn a_name_that_is_not_an_identifier_works() {
    let mut tools = FakeTools::new().returns("get-item", json!("ok"));
    let report = common::run_tools(r#"return await tools["get-item"]({id: 1});"#, &mut tools);
    assert_eq!(common::value(&report), json!("ok"));
    assert_eq!(tools.calls, [("get-item".to_string(), json!({"id": 1}))]);
}

#[test]
fn no_arguments_means_an_empty_object() {
    let mut tools = FakeTools::new().returns("ping", json!("pong"));
    let report = common::run_tools("return await tools.ping();", &mut tools);
    assert_eq!(common::value(&report), json!("pong"));
    assert_eq!(tools.calls, [("ping".to_string(), json!({}))]);
}

#[test]
fn a_tool_error_throws_a_tool_error() {
    let mut tools =
        FakeTools::new().fails("x", FailureKind::ToolError, "Blocked by gateway policy: no");
    let report = common::run_tools(
        "try { await tools.x({}); return 'no throw'; } \
         catch (e) { return [e instanceof ToolError, e instanceof Error, e.name, e.tool, e.kind, e.message]; }",
        &mut tools,
    );
    assert_eq!(
        common::value(&report),
        json!([
            true,
            true,
            "ToolError",
            "x",
            "tool_error",
            "Blocked by gateway policy: no"
        ])
    );
    assert_eq!(outcomes(&report), [("x", CallOutcome::ToolError)]);
}

#[test]
fn an_rpc_error_and_an_unknown_tool_throw_too() {
    let mut tools = FakeTools::new().fails("rpc", FailureKind::RpcError, "boom");
    let report = common::run_tools(
        "const kinds = []; \
         try { await tools.rpc({}); } catch (e) { kinds.push(e.kind); } \
         try { await tools.missing({}); } catch (e) { kinds.push(e.kind); } \
         return kinds;",
        &mut tools,
    );
    assert_eq!(common::value(&report), json!(["rpc_error", "unknown_tool"]));
    assert_eq!(
        outcomes(&report),
        [
            ("rpc", CallOutcome::RpcError),
            ("(unknown)", CallOutcome::UnknownTool)
        ]
    );
}

#[test]
fn an_uncaught_tool_error_ends_the_run() {
    let mut tools = FakeTools::new().fails("x", FailureKind::ToolError, "bad input");
    let report = common::run_tools("await tools.x({}); return 1;", &mut tools);
    let error = common::script_error(&report);
    assert_eq!(error.name, "ToolError");
    assert_eq!(error.message, "bad input");
}

#[test]
fn arguments_must_be_plain_json() {
    for value in [
        "10n",
        "() => 1",
        "new Map()",
        "undefined",
        "NaN",
        "Infinity",
        "new Date(0)",
        "Symbol('s')",
        "(() => { const a = {}; a.a = a; return a; })()",
    ] {
        let mut tools = FakeTools::new().returns("x", json!(null));
        let code = format!(
            "try {{ await tools.x({{v: {value}}}); return 'sent'; }} catch (e) {{ return e.name; }}"
        );
        let report = common::run_tools(&code, &mut tools);
        assert_eq!(common::value(&report), json!("TypeError"), "{value}");
        assert!(tools.calls.is_empty(), "{value}");
    }
    // The arguments themselves must be an object.
    let mut tools = FakeTools::new().returns("x", json!(null));
    let report = common::run_tools(
        "try { await tools.x([1]); return 'sent'; } catch (e) { return e.name; }",
        &mut tools,
    );
    assert_eq!(common::value(&report), json!("TypeError"));
    assert!(tools.calls.is_empty());
}

#[test]
fn nested_json_arguments_pass_unchanged() {
    let mut tools = FakeTools::new().tool("x", |args, _| Ok(Ok(args.clone())));
    let report = common::run_tools(
        r#"return await tools.x({a: [1, 2.5, "s", null, true, {b: {}}], "k k": ""});"#,
        &mut tools,
    );
    assert_eq!(
        common::value(&report),
        json!({"a": [1, 2.5, "s", null, true, {"b": {}}], "k k": ""})
    );
}

#[test]
fn the_tools_object_is_not_a_promise() {
    assert_eq!(
        common::eval("return typeof tools.then;"),
        json!("undefined")
    );
}

#[test]
fn a_very_long_tool_name_is_unknown_and_not_kept() {
    // The host must not hold what the script puts in a name.
    let mut tools = FakeTools::new();
    let report = common::run_tools(
        "try { await tools['x'.repeat(1000000)]({}); } catch (e) { return [e.kind, e.message.length < 200]; }",
        &mut tools,
    );
    assert_eq!(common::value(&report), json!(["unknown_tool", true]));
    assert!(tools.calls.is_empty());
    assert_eq!(outcomes(&report), [("(unknown)", CallOutcome::UnknownTool)]);
}

#[test]
fn arguments_nested_too_deep_are_a_type_error() {
    let mut tools = FakeTools::new().returns("x", json!(1));
    let report = common::run_tools(
        "let v = 1; for (let i = 0; i < 200; i++) v = [v]; \
         try { await tools.x({v}); return 'sent'; } catch (e) { return e.name; }",
        &mut tools,
    );
    assert_eq!(common::value(&report), json!("TypeError"));
    assert!(tools.calls.is_empty());
}
