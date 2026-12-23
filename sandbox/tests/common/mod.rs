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
