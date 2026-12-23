//! Code mode sandbox: runs model-written JavaScript inside WebAssembly.
//!
//! In serve mode, stdout carries protocol messages only. Log lines go to stderr.
#![forbid(unsafe_code)]
#![deny(clippy::print_stdout)]

pub mod engine;

pub use engine::{
    CallOutcome, CancelToken, Engine, EngineError, FailureKind, Interrupted, Limits, NoTools,
    Outcome, RunClock, RunReport, RunRequest, ScriptError, ToolCallRecord, ToolFailure, ToolHost,
};
