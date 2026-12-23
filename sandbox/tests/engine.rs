//! What a script can do and what it gets back.

mod common;

use sandbox::Outcome;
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
