//! The I/O around the proxy core: the server below, the pipes, the script threads.
//!
//! ```text
//! client stdin -> reader task -+                +-> writer task -> child stdin
//!                              +-> event loop --+
//! child stdout -> reader task -+   (Proxy)      +-> writer task -> client stdout
//! script threads, signals -----+                +-> script threads, run log
//! ```
//!
//! The event loop is the only place that touches [`Proxy`]. Each run has its
//! own thread. The thread asks the loop for each tool call and waits for the answer.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use anyhow::Context;
use chrono::Utc;
use mcp_gateway::framing::{LineReader, LineWriter};
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::process::{Child, Command};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc::{Sender, UnboundedSender, channel, unbounded_channel};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout, timeout_at};

use crate::config::SandboxConfig;
use crate::engine::{
    CancelToken, Engine, Interrupted, Limits, Outcome, RunReport, RunRequest, ToolAnswer, ToolHost,
};
use crate::log::RunLog;
use crate::server::{Action, Event, Proxy};
use crate::watch::RunClock;

/// How many events may wait for the loop. When the queue is full, the readers wait.
const EVENT_QUEUE: usize = 256;

/// How long the child gets to exit after its stdin closes.
///
/// It is longer than the gateway's default of 2 s. A gateway below needs its
/// own grace period to stop the server that it runs.
const GRACE: Duration = Duration::from_secs(5);

/// How long the exit waits for script threads that were told to stop.
const RUNS_GRACE: Duration = Duration::from_secs(1);

enum Input {
    Event(Event),
    /// SIGINT or SIGTERM.
    Shutdown,
}

/// Runs the sandbox in front of a server until the client or the server is gone.
///
/// Returns the exit code. An error means that the sandbox could not start.
pub async fn serve(config: SandboxConfig, command: Vec<String>) -> anyhow::Result<i32> {
    // Everything that can fail comes before the child starts.
    let log = RunLog::open(&config.log, &config.scan)?;
    let engine = Engine::new()?;
    let mut proxy = Proxy::new(&config);

    let (inputs, mut incoming) = channel::<Input>(EVENT_QUEUE);
    spawn_signal_listener(inputs.clone())?;
    let mut server = Server::start(&command)?;

    let server_stdin = server.child.stdin.take().expect("child stdin is piped");
    let server_stdout = server.child.stdout.take().expect("child stdout is piped");
    spawn_reader(
        tokio::io::stdin(),
        inputs.clone(),
        Event::FromClient,
        Event::ClientClosed,
    );
    spawn_reader(
        server_stdout,
        inputs.clone(),
        Event::FromChild,
        Event::ChildClosed,
    );
    let (to_client, client_writer) = spawn_writer(tokio::io::stdout());
    let (to_child, _child_writer) = spawn_writer(server_stdin);

    let mut io = Io {
        to_client,
        to_child: Some(to_child),
        log,
        engine,
        limits: config.limits.clone(),
        runs: HashMap::new(),
        inputs,
    };

    // `None` while the session runs. Once the client has left, the time by
    // which the child must have exited.
    let mut deadline: Option<Instant> = None;

    let code = loop {
        let input = match deadline {
            None => incoming.recv().await,
            Some(deadline) => match timeout_at(deadline, incoming.recv()).await {
                Ok(input) => input,
                Err(_) => {
                    // The child ignored its closed stdin. The client asked to
                    // stop, so a forced stop still counts as a clean exit.
                    server.kill().await;
                    io.perform(proxy.handle(Event::ChildClosed));
                    break 0;
                }
            },
        };
        // The loop holds a sender itself, so the channel cannot close.
        let client_left = match input.expect("the input channel stays open") {
            Input::Event(Event::ChildClosed) => {
                io.perform(proxy.handle(Event::ChildClosed));
                break server.wait(deadline.is_some()).await;
            }
            Input::Shutdown | Input::Event(Event::ClientClosed) => true,
            // A client that no longer reads has left too.
            Input::Event(event) => !io.perform(proxy.handle(event)),
        };
        if client_left && deadline.is_none() {
            io.perform(proxy.handle(Event::ClientClosed));
            // Dropping the queue ends the writer task, which closes the
            // child's stdin. That is how a stdio server learns to exit.
            io.to_child = None;
            deadline = Some(Instant::now() + GRACE);
        }
    };

    // The runs were told to stop. Give each one time to end and be logged.
    let last = Instant::now() + RUNS_GRACE;
    while !io.runs.is_empty() {
        match timeout_at(last, incoming.recv()).await {
            Ok(Some(Input::Event(event))) => {
                io.perform(proxy.handle(event));
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    // Let queued output reach the client before the process exits.
    drop(io);
    let _ = timeout(GRACE, client_writer).await;
    Ok(code)
}

/// The server below, in a process group of its own.
struct Server {
    child: Child,
    /// `None` if the process was already gone.
    group: Option<Pid>,
}

impl Server {
    fn start(command: &[String]) -> anyhow::Result<Server> {
        let (program, arguments) = command.split_first().context("no server command given")?;
        let child = Command::new(program)
            .args(arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            // Whatever the server starts joins its group, so all of it can stop at once.
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("cannot start server command {program}"))?;
        // A group has the process id of its leader.
        let group = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .map(Pid::from_raw);
        Ok(Server { child, group })
    }

    /// Kills the server and every process in its group.
    ///
    /// Call this only before the child was waited for. Until then the group id
    /// cannot belong to any other process.
    async fn kill(&mut self) {
        if let Some(group) = self.group {
            // The call fails when the group is already empty. Nothing to do then.
            let _ = killpg(group, Signal::SIGKILL);
        }
        let _ = self.child.kill().await;
    }

    /// The exit code after the child closed its stdout.
    async fn wait(&mut self, client_left: bool) -> i32 {
        match timeout(GRACE, self.child.wait()).await {
            // `code()` is `None` when a signal killed the child.
            Ok(Ok(status)) => status.code().unwrap_or(1),
            Ok(Err(_)) => 1,
            Err(_) => {
                self.kill().await;
                if client_left { 0 } else { 1 }
            }
        }
    }
}

/// A script thread, as the event loop sees it.
struct RunHandle {
    cancel: CancelToken,
    answers: mpsc::Sender<ToolAnswer>,
}

/// What the event loop writes to.
struct Io {
    to_client: UnboundedSender<String>,
    /// `None` once the child's stdin is closed.
    to_child: Option<UnboundedSender<String>>,
    log: RunLog,
    engine: Engine,
    limits: Limits,
    runs: HashMap<u64, RunHandle>,
    /// Script threads send their events through this.
    inputs: Sender<Input>,
}

impl Io {
    /// Carries out the core's actions. Returns `false` when the client is gone.
    fn perform(&mut self, actions: Vec<Action>) -> bool {
        let mut client_alive = true;
        for action in actions {
            match action {
                // Sending fails only when the writer task has stopped, which
                // happens when the client closes its end.
                Action::ToClient(line) => client_alive &= self.to_client.send(line).is_ok(),
                Action::ToChild(line) => {
                    // A child that is going away may miss a message. Its exit
                    // comes as `ChildClosed`.
                    if let Some(to_child) = &self.to_child {
                        let _ = to_child.send(line);
                    }
                }
                Action::Warn(text) => eprintln!("mcp-sandbox: {text}"),
                Action::StartRun { run, code } => self.start_run(run, code),
                Action::AnswerToolCall { run, answer } => {
                    if let Some(handle) = self.runs.get(&run) {
                        let _ = handle.answers.send(answer);
                    }
                }
                Action::CancelRun { run } => {
                    if let Some(handle) = self.runs.get(&run) {
                        handle.cancel.cancel();
                    }
                }
                Action::Log { run, code, report } => {
                    self.runs.remove(&run);
                    let line = self.log.line(run, &code, &report, Utc::now());
                    if let Err(error) = self.log.append(&line) {
                        eprintln!("mcp-sandbox: cannot write the run log: {error}");
                    }
                }
            }
        }
        client_alive
    }

    /// Starts the thread of one run. It ends with a `RunDone` event.
    fn start_run(&mut self, run: u64, code: String) {
        let cancel = CancelToken::default();
        let (answers, incoming) = mpsc::channel();
        self.runs.insert(
            run,
            RunHandle {
                cancel: cancel.clone(),
                answers,
            },
        );
        let engine = self.engine.clone();
        let limits = self.limits.clone();
        let inputs = self.inputs.clone();
        let work = move || {
            let mut tools = LoopTools {
                run,
                inputs: inputs.clone(),
                answers: incoming,
            };
            let request = RunRequest {
                code: &code,
                limits: &limits,
                cancel,
            };
            let report = engine.run(request, &mut tools);
            let _ = inputs.blocking_send(Input::Event(Event::RunDone { run, report }));
        };
        let started = thread::Builder::new()
            .name(format!("run-{run}"))
            .spawn(work);
        if let Err(error) = started {
            eprintln!("mcp-sandbox: cannot start a script thread: {error}");
            let report = RunReport::failed(Outcome::InternalError);
            let inputs = self.inputs.clone();
            tokio::spawn(async move {
                let _ = inputs
                    .send(Input::Event(Event::RunDone { run, report }))
                    .await;
            });
        }
    }
}

/// The tools of a run: each call goes through the event loop to the child.
struct LoopTools {
    run: u64,
    inputs: Sender<Input>,
    answers: mpsc::Receiver<ToolAnswer>,
}

impl ToolHost for LoopTools {
    fn call_tool(&mut self, name: &str, args: &Value, until: &RunClock) -> ToolAnswer {
        let call = Event::ToolCall {
            run: self.run,
            name: name.to_string(),
            args: args.clone(),
        };
        if self.inputs.blocking_send(Input::Event(call)).is_err() {
            // The event loop is gone: the process is about to exit.
            return Err(Interrupted::Cancelled);
        }
        match self.answers.recv_timeout(until.remaining()) {
            Ok(answer) => answer,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let abandoned = Event::ToolCallAbandoned { run: self.run };
                let _ = self.inputs.blocking_send(Input::Event(abandoned));
                Err(Interrupted::TimedOut)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(Interrupted::Cancelled),
        }
    }
}

/// Reads lines and turns each into an event. Sends `closed` at end of input.
fn spawn_reader<R>(input: R, inputs: Sender<Input>, line_event: fn(String) -> Event, closed: Event)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut reader = LineReader::new(input);
        // A read error ends the stream the same way as end of input.
        while let Ok(Some(line)) = reader.next_line().await {
            if inputs.send(Input::Event(line_event(line))).await.is_err() {
                return;
            }
        }
        let _ = inputs.send(Input::Event(closed)).await;
    });
}

/// Starts a task that writes queued lines. The task ends, and closes its
/// output, when the queue's sender is dropped or a write fails.
fn spawn_writer<W>(output: W) -> (UnboundedSender<String>, JoinHandle<()>)
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (queue, mut lines) = unbounded_channel::<String>();
    let task = tokio::spawn(async move {
        let mut writer = LineWriter::new(output);
        while let Some(line) = lines.recv().await {
            if writer.write_line(&line).await.is_err() {
                break;
            }
        }
    });
    (queue, task)
}

/// Turns SIGINT and SIGTERM into `Shutdown`, so the child stops in order.
fn spawn_signal_listener(inputs: Sender<Input>) -> anyhow::Result<()> {
    let mut interrupt = signal(SignalKind::interrupt()).context("cannot listen for SIGINT")?;
    let mut terminate = signal(SignalKind::terminate()).context("cannot listen for SIGTERM")?;
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
            }
            if inputs.send(Input::Shutdown).await.is_err() {
                return;
            }
        }
    });
    Ok(())
}
