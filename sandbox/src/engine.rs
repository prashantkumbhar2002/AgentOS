//! The engine: runs one script in a fresh WebAssembly instance.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use wasmtime::component::{Component, HasSelf, Linker, ResourceTable};
use wasmtime::{ResourceLimiter, Store, Trap, UpdateDeadline};
use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

use crate::watch::{RunClock, Watch};

/// The name in a record of a call to a tool that does not exist.
pub(crate) const UNKNOWN_TOOL: &str = "(unknown)";

/// No tool has a longer name. MCP recommends 128 characters at most.
const MAX_TOOL_NAME_BYTES: usize = 256;

/// How often the engine looks at the clock of a running script.
const TICK: Duration = Duration::from_millis(10);

/// The caps of one run: the `[limits]` table. See the limits table in the README.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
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

/// `TypeError: boom (line 3, column 7)`. The position is left out when there is none.
impl fmt::Display for ScriptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.name, self.message)?;
        match (self.line, self.column) {
            (Some(line), Some(column)) => write!(f, " (line {line}, column {column})"),
            (Some(line), None) => write!(f, " (line {line})"),
            _ => Ok(()),
        }
    }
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

/// The answer to one tool call: the tool's value, its failure, or a stop of the whole run.
pub type ToolAnswer = Result<Result<serde_json::Value, ToolFailure>, Interrupted>;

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

fn stop_error(outcome: Outcome) -> wasmtime::Error {
    wasmtime::Error::msg(format!("the host stopped the run: {}", outcome.code()))
}

/// The compiled guest. Cheap to clone. Each run gets a fresh instance.
#[derive(Clone)]
pub struct Engine {
    inner: Arc<Inner>,
}

struct Inner {
    engine: wasmtime::Engine,
    component: Component,
    linker: Linker<RunState>,
    /// Tells the ticker thread to end.
    closed: Arc<AtomicBool>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

/// Caps the memory of one run and remembers a refusal.
struct MemoryCap {
    bytes: usize,
    refused: bool,
}

impl ResourceLimiter for MemoryCap {
    fn memory_growing(
        &mut self,
        _current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        if desired > self.bytes {
            self.refused = true;
            return Ok(false);
        }
        Ok(true)
    }

    fn table_growing(
        &mut self,
        _current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        Ok(desired <= 1_000_000)
    }
}

/// What the host keeps for one run.
struct RunState {
    wasi: WasiCtx,
    table: ResourceTable,
    console: String,
    tool_calls: Vec<ToolCallRecord>,
    watch: Arc<Watch>,
    memory: MemoryCap,
    max_tool_calls: u32,
    /// Bytes left for console output and the returned value together.
    output_left: usize,
    /// The way to the thread that owns the `ToolHost`.
    requests: mpsc::Sender<(String, serde_json::Value)>,
    answers: mpsc::Receiver<ToolAnswer>,
}

impl RunState {
    /// Stops the run. The trap unwinds the guest, so a script cannot catch it.
    fn stop(&mut self, outcome: Outcome) -> wasmtime::Error {
        stop_error(self.watch.stop(outcome))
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
        if self.tool_calls.len() >= self.max_tool_calls as usize {
            return Err(self.stop(Outcome::LimitCalls));
        }
        // The script chooses the name. The host keeps no large one.
        if name.len() > MAX_TOOL_NAME_BYTES {
            self.tool_calls.push(ToolCallRecord {
                tool: UNKNOWN_TOOL.to_string(),
                outcome: CallOutcome::UnknownTool,
                duration: Duration::ZERO,
            });
            return Ok(Err(bindings::ToolFailure {
                kind: bindings::FailureKind::UnknownTool,
                message: format!("no tool has a name of {} bytes", name.len()),
            }));
        }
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
        // The script did not run during the call. The host's work on the
        // answer is part of the call, so it is not the script's compute time.
        let duration = started.elapsed();
        self.watch.add_wait(duration);
        self.tool_calls.push(ToolCallRecord {
            // The name of an unknown tool is text of the script: it can hold tool data.
            tool: if outcome == CallOutcome::UnknownTool {
                UNKNOWN_TOOL.to_string()
            } else {
                name
            },
            outcome,
            duration,
        });
        reply.map_err(|outcome| self.stop(outcome))
    }

    fn console(&mut self, level: String, text: String) -> wasmtime::Result<()> {
        let prefix = match level.as_str() {
            "warn" => "[warn] ",
            "error" => "[error] ",
            "debug" => "[debug] ",
            _ => "",
        };
        let size = prefix.len() + text.len() + 1;
        if size > self.output_left {
            return Err(self.stop(Outcome::LimitOutput));
        }
        self.output_left -= size;
        self.console.push_str(prefix);
        self.console.push_str(&text);
        self.console.push('\n');
        Ok(())
    }
}

impl Engine {
    /// Compiles the guest. This takes about a second, so do it once per process.
    pub fn new() -> Result<Engine, EngineError> {
        let start = |error: wasmtime::Error| EngineError(format!("{error:#}"));
        let mut config = wasmtime::Config::new();
        config.epoch_interruption(true);
        let engine = wasmtime::Engine::new(&config).map_err(start)?;
        let component = Component::new(&engine, GUEST).map_err(start)?;
        let mut linker = Linker::new(&engine);
        wasmtime_wasi::p2::add_to_linker_sync(&mut linker).map_err(start)?;
        bindings::ScriptRunner::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
            .map_err(start)?;
        // The ticker moves the engine's epoch. A running script meets a
        // deadline on every tick, and the host reads the run's clock there.
        let closed = Arc::new(AtomicBool::new(false));
        let ticker = (engine.clone(), closed.clone());
        thread::Builder::new()
            .name("sandbox-ticker".to_string())
            .spawn(move || {
                let (engine, closed) = ticker;
                while !closed.load(Ordering::SeqCst) {
                    thread::sleep(TICK);
                    engine.increment_epoch();
                }
            })
            .map_err(|error| EngineError(format!("cannot start the ticker thread: {error}")))?;

        Ok(Engine {
            inner: Arc::new(Inner {
                engine,
                component,
                linker,
                closed,
            }),
        })
    }

    /// Runs one script in a fresh instance and reports how it ended.
    ///
    /// The script runs on its own thread. This thread serves its tool calls,
    /// because a wasmtime store cannot hold the borrowed `tools`.
    pub fn run(&self, request: RunRequest<'_>, tools: &mut dyn ToolHost) -> RunReport {
        let limits = request.limits;
        let watch = Watch::new(limits, request.cancel.clone());
        if request.cancel.is_cancelled() {
            return RunReport::failed(Outcome::Cancelled);
        }
        if request.code.len() > limits.max_code_bytes {
            let mut report = RunReport::failed(Outcome::ScriptError);
            report.error = Some(ScriptError {
                name: "CodeTooLarge".to_string(),
                message: format!(
                    "the script has {} bytes, and the limit is {}",
                    request.code.len(),
                    limits.max_code_bytes
                ),
                line: None,
                column: None,
            });
            return report;
        }

        let (requests, incoming) = mpsc::channel::<(String, serde_json::Value)>();
        let (outgoing, answers) = mpsc::channel::<ToolAnswer>();
        let megabyte = 1 << 20;
        let state = RunState {
            wasi: empty_wasi(),
            table: ResourceTable::new(),
            console: String::new(),
            tool_calls: Vec::new(),
            watch: watch.clone(),
            memory: MemoryCap {
                bytes: usize::try_from(limits.memory_mb)
                    .unwrap_or(usize::MAX)
                    .saturating_mul(megabyte),
                refused: false,
            },
            max_tool_calls: limits.max_tool_calls,
            output_left: limits.max_output_bytes,
            requests,
            answers,
        };

        let clock = RunClock(watch.clone());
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
        report.duration = watch.elapsed();
        report.compute = watch.compute_used();
        report
    }

    /// Instantiates the guest, runs the script, and reads the outcome.
    fn execute(&self, code: &str, state: RunState) -> RunReport {
        let watch = state.watch.clone();
        let mut store = Store::new(&self.inner.engine, state);
        store.limiter(|state| &mut state.memory);
        // One tick at a time: the callback is the only place that reads the
        // clock while the script runs. Its error is a trap, which unwinds the
        // guest. A script cannot catch it.
        store.set_epoch_deadline(1);
        let on_tick = watch.clone();
        store.epoch_deadline_callback(move |_| match on_tick.due() {
            Some(outcome) => Err(stop_error(on_tick.stop(outcome))),
            None => Ok(UpdateDeadline::Continue(1)),
        });

        let result = bindings::ScriptRunner::instantiate(
            &mut store,
            &self.inner.component,
            &self.inner.linker,
        )
        .and_then(|guest| guest.call_run(&mut store, code));
        let state = store.into_data();

        let mut report = RunReport::failed(Outcome::InternalError);
        report.console = state.console;
        report.tool_calls = state.tool_calls;

        // A refused memory request decides the outcome, whatever the script did next.
        if state.memory.refused {
            report.outcome = Outcome::LimitMemory;
            return report;
        }
        if let Some(stopped) = watch.stopped() {
            report.outcome = stopped;
            return report;
        }
        match result {
            Ok(Ok(value)) if value.len() > state.output_left => {
                report.outcome = Outcome::LimitOutput;
            }
            Ok(Ok(value)) => {
                report.outcome = Outcome::Ok;
                report.value = Some(value);
            }
            // The error reaches the client, so it counts as output too.
            Ok(Err(failure))
                if failure.name.len().saturating_add(failure.message.len()) > state.output_left =>
            {
                report.outcome = Outcome::LimitOutput;
            }
            Ok(Err(failure)) => {
                report.outcome = Outcome::ScriptError;
                report.error = Some(ScriptError {
                    name: failure.name,
                    message: failure.message,
                    line: failure.line,
                    column: failure.column,
                });
            }
            Err(error) => {
                // The guest trapped by itself: a stack that ran out, for example.
                // The trap's kind is the message. It holds no data of the script.
                if let Some(trap) = error.downcast_ref::<Trap>() {
                    report.outcome = Outcome::ScriptError;
                    report.error = Some(ScriptError {
                        name: "Trap".to_string(),
                        message: trap.to_string(),
                        line: None,
                        column: None,
                    });
                }
            }
        }
        report
    }
}

impl RunReport {
    /// A report with nothing in it but the outcome.
    pub(crate) fn failed(outcome: Outcome) -> RunReport {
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
