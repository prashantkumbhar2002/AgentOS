//! Code mode sandbox: runs model-written JavaScript inside WebAssembly.
//!
//! In serve mode, stdout carries protocol messages only. Log lines go to stderr.
#![forbid(unsafe_code)]
#![deny(clippy::print_stdout)]

pub mod api;
pub mod client;
pub mod config;
pub mod engine;
pub mod log;
pub mod runtime;
pub mod server;
pub mod tools;
mod watch;

pub use engine::{
    CallOutcome, CancelToken, Engine, EngineError, FailureKind, Interrupted, Limits, NoTools,
    Outcome, RunReport, RunRequest, ScriptError, ToolAnswer, ToolCallRecord, ToolFailure, ToolHost,
};
pub use watch::RunClock;
