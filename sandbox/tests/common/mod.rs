//! Helpers that the integration tests share.
#![allow(dead_code)]

pub mod session;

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

type Answer = Result<Result<serde_json::Value, sandbox::ToolFailure>, sandbox::Interrupted>;
type Handler = Box<dyn FnMut(&serde_json::Value, &sandbox::RunClock) -> Answer + Send>;

/// A tool host for tests: tools are closures, and every call is recorded.
#[derive(Default)]
pub struct FakeTools {
    handlers: std::collections::HashMap<String, Handler>,
    pub calls: Vec<(String, serde_json::Value)>,
}

impl FakeTools {
    pub fn new() -> FakeTools {
        FakeTools::default()
    }

    /// A tool that computes its answer.
    pub fn tool(
        mut self,
        name: &str,
        handler: impl FnMut(&serde_json::Value, &sandbox::RunClock) -> Answer + Send + 'static,
    ) -> FakeTools {
        self.handlers.insert(name.to_string(), Box::new(handler));
        self
    }

    /// A tool that always returns this value.
    pub fn returns(self, name: &str, value: serde_json::Value) -> FakeTools {
        self.tool(name, move |_, _| Ok(Ok(value.clone())))
    }

    /// A tool that always fails this way.
    pub fn fails(self, name: &str, kind: sandbox::FailureKind, message: &str) -> FakeTools {
        let message = message.to_string();
        self.tool(name, move |_, _| {
            Ok(Err(sandbox::ToolFailure {
                kind,
                message: message.clone(),
            }))
        })
    }

    pub fn names_called(&self) -> Vec<&str> {
        self.calls.iter().map(|(name, _)| name.as_str()).collect()
    }
}

impl ToolHost for FakeTools {
    fn call_tool(
        &mut self,
        name: &str,
        args: &serde_json::Value,
        until: &sandbox::RunClock,
    ) -> Answer {
        self.calls.push((name.to_string(), args.clone()));
        match self.handlers.get_mut(name) {
            Some(handler) => handler(args, until),
            None => NoTools.call_tool(name, args, until),
        }
    }
}

/// Runs a script with the default limits against these tools.
pub fn run_tools(code: &str, tools: &mut FakeTools) -> RunReport {
    run_with(code, &Limits::default(), tools)
}
