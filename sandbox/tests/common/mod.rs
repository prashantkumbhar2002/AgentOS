//! Helpers that the integration tests share.
#![allow(dead_code)]

use std::sync::OnceLock;

use sandbox::{CancelToken, Engine, Limits, NoTools, RunReport, RunRequest, ToolHost};

/// One engine per test binary. Compiling the guest is the slow part.
pub fn engine() -> &'static Engine {
    static ENGINE: OnceLock<Engine> = OnceLock::new();
    ENGINE.get_or_init(|| Engine::new().expect("the engine starts"))
}

/// Runs a script with the default limits and no tools.
pub fn run(code: &str) -> RunReport {
    run_with(code, &Limits::default(), &mut NoTools)
}

pub fn run_with(code: &str, limits: &Limits, tools: &mut dyn ToolHost) -> RunReport {
    let request = RunRequest {
        code,
        limits,
        cancel: CancelToken::default(),
    };
    engine().run(request, tools)
}

/// The value a run returned, parsed. Panics with the whole report when the run failed.
pub fn value(report: &RunReport) -> serde_json::Value {
    let text = report
        .value
        .as_deref()
        .unwrap_or_else(|| panic!("the run returned no value: {report:?}"));
    serde_json::from_str(text).expect("the value is JSON")
}

/// Runs a script and returns its value.
pub fn eval(code: &str) -> serde_json::Value {
    value(&run(code))
}

/// The error of a run that ended with `ScriptError`.
pub fn script_error(report: &RunReport) -> &sandbox::ScriptError {
    assert_eq!(report.outcome, sandbox::Outcome::ScriptError, "{report:?}");
    report.error.as_ref().expect("a script error has details")
}
