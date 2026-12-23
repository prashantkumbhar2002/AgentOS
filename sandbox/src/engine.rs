//! The engine: runs one script in a fresh WebAssembly instance.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use wasmtime::Store;
use wasmtime::component::{Component, HasSelf, Linker, ResourceTable};
use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

/// The caps of one run. See the limits table in the README.
#[derive(Debug, Clone, PartialEq)]
pub struct Limits {
    pub memory_mb: u64,
    pub compute_ms: u64,
    pub timeout_ms: u64,
    pub max_tool_calls: u32,
    pub max_output_bytes: usize,
    pub max_code_bytes: usize,
    pub max_concurrent_runs: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            memory_mb: 64,
            compute_ms: 2000,
            timeout_ms: 60_000,
            max_tool_calls: 50,
            max_output_bytes: 1_048_576,
            max_code_bytes: 262_144,
            max_concurrent_runs: 4,
        }
    }
}

/// Stops a run from another thread.
#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// The time state of one run, as a tool host sees it.
#[derive(Debug)]
pub struct RunClock {
    started: Instant,
    timeout: Duration,
    cancel: CancelToken,
}

impl RunClock {
    /// The total time the run has left.
    pub fn remaining(&self) -> Duration {
        self.timeout.saturating_sub(self.started.elapsed())
    }

    pub fn cancel(&self) -> &CancelToken {
        &self.cancel
    }
}

/// How a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    ScriptError,
    LimitMemory,
    LimitCompute,
    LimitTime,
    LimitCalls,
    LimitOutput,
    Cancelled,
    InternalError,
}

impl Outcome {
    /// The name in the run log and in the answer to the client.
    pub fn code(&self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::ScriptError => "script_error",
            Outcome::LimitMemory => "limit_memory",
            Outcome::LimitCompute => "limit_compute",
            Outcome::LimitTime => "limit_time",
            Outcome::LimitCalls => "limit_calls",
            Outcome::LimitOutput => "limit_output",
            Outcome::Cancelled => "cancelled",
            Outcome::InternalError => "internal_error",
        }
    }
}

/// An error that the script threw, or that stopped it before it ran.
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptError {
    pub name: String,
    pub message: String,
    pub line: Option<u32>,
    pub column: Option<u32>,
}

/// Why a tool call gave no value.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolFailure {
    pub kind: FailureKind,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    ToolError,
    RpcError,
    UnknownTool,
}

impl FailureKind {
    pub fn code(&self) -> &'static str {
        match self {
            FailureKind::ToolError => "tool_error",
            FailureKind::RpcError => "rpc_error",
            FailureKind::UnknownTool => "unknown_tool",
        }
    }
}

/// A tool call that the host gave up on. It ends the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interrupted {
    Cancelled,
    TimedOut,
}

/// One tool call of a run, for the run log.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCallRecord {
    pub tool: String,
    pub outcome: CallOutcome,
    pub duration: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallOutcome {
    Ok,
    ToolError,
    RpcError,
    UnknownTool,
    Cancelled,
}

impl CallOutcome {
    pub fn code(&self) -> &'static str {
        match self {
            CallOutcome::Ok => "ok",
            CallOutcome::ToolError => "tool_error",
            CallOutcome::RpcError => "rpc_error",
            CallOutcome::UnknownTool => "unknown_tool",
            CallOutcome::Cancelled => "cancelled",
        }
    }
}

/// The way out of the sandbox: the one thing a script can do outside itself.
pub trait ToolHost: Send {
    /// Blocks until the tool answers, the run's total time ends, or the run is cancelled.
    fn call_tool(
        &mut self,
        name: &str,
        args: &serde_json::Value,
        until: &RunClock,
    ) -> Result<Result<serde_json::Value, ToolFailure>, Interrupted>;
}

/// A host with no tools. Every call fails with `UnknownTool`.
pub struct NoTools;

impl ToolHost for NoTools {
    fn call_tool(
        &mut self,
        name: &str,
        _args: &serde_json::Value,
        _until: &RunClock,
    ) -> Result<Result<serde_json::Value, ToolFailure>, Interrupted> {
        Ok(Err(ToolFailure {
            kind: FailureKind::UnknownTool,
            message: format!("no tool named \"{name}\""),
        }))
    }
}

/// One script to run.
pub struct RunRequest<'a> {
    pub code: &'a str,
    pub limits: &'a Limits,
    pub cancel: CancelToken,
}

/// Everything a run produced.
#[derive(Debug, Clone, PartialEq)]
pub struct RunReport {
    pub outcome: Outcome,
    /// The returned value as JSON text.
    pub value: Option<String>,
    pub console: String,
    pub error: Option<ScriptError>,
    pub duration: Duration,
    pub compute: Duration,
    pub tool_calls: Vec<ToolCallRecord>,
}

/// The engine could not start.
#[derive(Debug)]
pub struct EngineError(String);

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cannot start the sandbox engine: {}", self.0)
    }
}

impl std::error::Error for EngineError {}

mod bindings {
    wasmtime::component::bindgen!({
        world: "script-runner",
        path: "wit",
        imports: { default: trappable },
    });
}

/// The guest, built by `build.rs`: QuickJS and the glue that runs one script.
const GUEST: &[u8] = include_bytes!(env!("SANDBOX_GUEST_WASM"));

/// The compiled guest. Cheap to clone. Each run gets a fresh instance.
#[derive(Clone)]
pub struct Engine {
    inner: Arc<Inner>,
}

struct Inner {
    engine: wasmtime::Engine,
    component: Component,
    linker: Linker<RunState>,
}

/// What the host keeps for one run.
struct RunState {
    wasi: WasiCtx,
    table: ResourceTable,
    console: String,
    tool_calls: Vec<ToolCallRecord>,
    /// Why the host stopped the run. Set just before the host traps.
    stop: Option<Outcome>,
    /// The way to the thread that owns the `ToolHost`.
    requests: mpsc::Sender<(String, serde_json::Value)>,
    answers: mpsc::Receiver<ToolAnswer>,
}

type ToolAnswer = Result<Result<serde_json::Value, ToolFailure>, Interrupted>;

impl RunState {
    /// Stops the run. The trap unwinds the guest, so a script cannot catch it.
    fn stop(&mut self, outcome: Outcome) -> wasmtime::Error {
        self.stop.get_or_insert(outcome);
        wasmtime::Error::msg(format!("the host stopped the run: {}", outcome.code()))
    }
}

impl WasiView for RunState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl bindings::ScriptRunnerImports for RunState {
    fn call_tool(
        &mut self,
        name: String,
        args: String,
    ) -> wasmtime::Result<Result<String, bindings::ToolFailure>> {
        let args: serde_json::Value = serde_json::from_str(&args)
            .map_err(|error| wasmtime::Error::msg(format!("the guest sent bad JSON: {error}")))?;
        let started = Instant::now();
        let answer = match self.requests.send((name.clone(), args)) {
            Ok(()) => self.answers.recv().unwrap_or(Err(Interrupted::Cancelled)),
            Err(_) => Err(Interrupted::Cancelled),
        };
        let (outcome, reply) = match answer {
            Ok(Ok(value)) => (CallOutcome::Ok, Ok(Ok(value.to_string()))),
            Ok(Err(failure)) => {
                let (outcome, kind) = match failure.kind {
                    FailureKind::ToolError => {
                        (CallOutcome::ToolError, bindings::FailureKind::ToolError)
                    }
                    FailureKind::RpcError => {
                        (CallOutcome::RpcError, bindings::FailureKind::RpcError)
                    }
                    FailureKind::UnknownTool => {
                        (CallOutcome::UnknownTool, bindings::FailureKind::UnknownTool)
                    }
                };
                let failure = bindings::ToolFailure {
                    kind,
                    message: failure.message,
                };
                (outcome, Ok(Err(failure)))
            }
            Err(Interrupted::Cancelled) => (CallOutcome::Cancelled, Err(Outcome::Cancelled)),
            Err(Interrupted::TimedOut) => (CallOutcome::Cancelled, Err(Outcome::LimitTime)),
        };
        self.tool_calls.push(ToolCallRecord {
            tool: name,
            outcome,
            duration: started.elapsed(),
        });
        reply.map_err(|outcome| self.stop(outcome))
    }

    fn console(&mut self, level: String, text: String) -> wasmtime::Result<()> {
        match level.as_str() {
            "warn" | "error" | "debug" => {
                self.console.push('[');
                self.console.push_str(&level);
                self.console.push_str("] ");
            }
            _ => {}
        }
        self.console.push_str(&text);
        self.console.push('\n');
        Ok(())
    }
}

impl Engine {
    /// Compiles the guest. This takes about a second, so do it once per process.
    pub fn new() -> Result<Engine, EngineError> {
        let start = |error: wasmtime::Error| EngineError(format!("{error:#}"));
        let engine = wasmtime::Engine::new(&wasmtime::Config::new()).map_err(start)?;
        let component = Component::new(&engine, GUEST).map_err(start)?;
        let mut linker = Linker::new(&engine);
        wasmtime_wasi::p2::add_to_linker_sync(&mut linker).map_err(start)?;
        bindings::ScriptRunner::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
            .map_err(start)?;
        Ok(Engine {
            inner: Arc::new(Inner {
                engine,
                component,
                linker,
            }),
        })
    }

    /// Runs one script in a fresh instance and reports how it ended.
    ///
    /// The script runs on its own thread. This thread serves its tool calls,
    /// because a wasmtime store cannot hold the borrowed `tools`.
    pub fn run(&self, request: RunRequest<'_>, tools: &mut dyn ToolHost) -> RunReport {
        let clock = RunClock {
            started: Instant::now(),
            timeout: Duration::from_millis(request.limits.timeout_ms),
            cancel: request.cancel.clone(),
        };
        let (requests, incoming) = mpsc::channel::<(String, serde_json::Value)>();
        let (outgoing, answers) = mpsc::channel::<ToolAnswer>();
        let state = RunState {
            wasi: empty_wasi(),
            table: ResourceTable::new(),
            console: String::new(),
            tool_calls: Vec::new(),
            stop: None,
            requests,
            answers,
        };

        let mut report = thread::scope(|scope| {
            let script = scope.spawn(|| self.execute(request.code, state));
            // The loop ends when the script thread drops its sender.
            for (name, args) in incoming {
                let answer = tools.call_tool(&name, &args, &clock);
                if outgoing.send(answer).is_err() {
                    break;
                }
            }
            script
                .join()
                .unwrap_or_else(|_| RunReport::failed(Outcome::InternalError))
        });
        report.duration = clock.started.elapsed();
        report
    }

    /// Instantiates the guest, runs the script, and reads the outcome.
    fn execute(&self, code: &str, state: RunState) -> RunReport {
        let mut store = Store::new(&self.inner.engine, state);
        let result = bindings::ScriptRunner::instantiate(
            &mut store,
            &self.inner.component,
            &self.inner.linker,
        )
        .and_then(|guest| guest.call_run(&mut store, code));
        let state = store.into_data();

        let mut report = RunReport::failed(Outcome::InternalError);
        match (result, state.stop) {
            (_, Some(stopped)) => report.outcome = stopped,
            (Ok(Ok(value)), None) => {
                report.outcome = Outcome::Ok;
                report.value = Some(value);
            }
            (Ok(Err(failure)), None) => {
                report.outcome = Outcome::ScriptError;
                report.error = Some(ScriptError {
                    name: failure.name,
                    message: failure.message,
                    line: failure.line,
                    column: failure.column,
                });
            }
            (Err(_), None) => {}
        }
        report.console = state.console;
        report.tool_calls = state.tool_calls;
        report
    }
}

impl RunReport {
    fn failed(outcome: Outcome) -> RunReport {
        RunReport {
            outcome,
            value: None,
            console: String::new(),
            error: None,
            duration: Duration::ZERO,
            compute: Duration::ZERO,
            tool_calls: Vec::new(),
        }
    }
}

/// A WASI context with nothing in it: no arguments, no environment, no
/// folder, no inherited stdio, and no network.
fn empty_wasi() -> WasiCtx {
    WasiCtxBuilder::new()
        .allow_tcp(false)
        .allow_udp(false)
        .allow_ip_name_lookup(false)
        .build()
}
