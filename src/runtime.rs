//! The I/O around the proxy core: the server process, the pipes, the timers.
//!
//! Layout of one running gateway:
//!
//! ```text
//! client stdin  -> reader task -+                +-> writer task -> server stdin
//!                               +-> event loop --+
//! server stdout -> reader task -+   (Core)       +-> writer task -> client stdout
//! timers, signals -------------+
//! ```
//!
//! The event loop is the only place that touches [`Core`]. It never waits for a
//! write: each writer task has its own queue. So a full pipe on one side cannot
//! stop the loop from reading the other side.

use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::Context;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::process::{Child, Command};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc::{Sender, UnboundedSender, channel, unbounded_channel};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout, timeout_at};

use crate::audit::{self, AuditHandle};
use crate::config::Config;
use crate::framing::{LineReader, LineWriter};
use crate::proxy::{Action, Core, Event};

/// How many events may wait for the loop. When the queue is full the reader
/// tasks wait, which slows the sender down instead of using more memory.
const EVENT_QUEUE: usize = 256;

/// Runs the gateway until the client or the server is gone. Returns the exit code.
pub async fn run(config: Config, command: Vec<String>) -> anyhow::Result<i32> {
    let grace = Duration::from_millis(config.shutdown.grace_ms);
    let mut core = Core::new(&config)?;

    // The audit log comes first. Without it the server must not start.
    let (audit, audit_task) = audit::start(&config.audit.path, audit::CHANNEL_CAPACITY).await?;

    let (events_in, mut events) = channel::<Event>(EVENT_QUEUE);
    spawn_signal_listener(events_in.clone())?;

    let (program, arguments) = command.split_first().context("no server command given")?;
    let mut child = Command::new(program)
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        // The server leads a process group of its own. Whatever it starts
        // joins that group, so the gateway can stop all of it at once.
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("cannot start server command {program}"))?;
    let server = Server {
        // A group has the process id of its leader.
        group: child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .map(Pid::from_raw),
    };
    let server_stdin = child.stdin.take().expect("server stdin is piped");
    let server_stdout = child.stdout.take().expect("server stdout is piped");

    spawn_reader(
        tokio::io::stdin(),
        events_in.clone(),
        Event::FromClient,
        Event::ClientClosed,
    );
    spawn_reader(
        server_stdout,
        events_in.clone(),
        Event::FromServer,
        Event::ServerClosed,
    );
    let (to_client, client_writer) = spawn_writer(tokio::io::stdout());
    let (to_server, _server_writer) = spawn_writer(server_stdin);

    let mut io = Io {
        to_client,
        to_server: Some(to_server),
        audit,
        events: events_in,
    };

    // `None` while the session runs. Once the client has left, the time by
    // which the server must have exited.
    let mut deadline: Option<tokio::time::Instant> = None;

    let code = loop {
        let event = match deadline {
            None => events.recv().await,
            Some(deadline) => match timeout_at(deadline, events.recv()).await {
                Ok(event) => event,
                Err(_) => {
                    // The server ignored the closed stdin. The client asked to
                    // stop, so a forced stop still counts as a clean exit.
                    server.kill(&mut child).await;
                    // Calls that were in flight still get an answer and an audit record.
                    io.perform(core.handle(Event::ServerClosed, Instant::now()));
                    break 0;
                }
            },
        };
        // The loop holds a sender itself, so the channel cannot close.
        let event = event.expect("the event channel stays open");

        match event {
            Event::ClientClosed | Event::Shutdown => {
                if deadline.is_none() {
                    // Dropping the queue ends the writer task, which closes the
                    // server's stdin. That is how a stdio server learns to exit.
                    io.to_server = None;
                    deadline = Some(tokio::time::Instant::now() + grace);
                }
            }
            Event::ServerClosed => {
                io.perform(core.handle(Event::ServerClosed, Instant::now()));
                break wait_for_exit(&server, &mut child, grace, deadline.is_some()).await;
            }
            event => {
                let client_alive = io.perform(core.handle(event, Instant::now()));
                if !client_alive && deadline.is_none() {
                    io.to_server = None;
                    deadline = Some(tokio::time::Instant::now() + grace);
                }
            }
        }
    };

    // Let queued output reach the client and the audit file before the process exits.
    let Io {
        to_client, audit, ..
    } = io;
    drop(to_client);
    let _ = timeout(grace, client_writer).await;
    drop(audit);
    let _ = audit_task.await;
    Ok(code)
}

/// What the gateway needs to stop the server by force.
struct Server {
    /// The server's process group. `None` if the process was already gone.
    group: Option<Pid>,
}

impl Server {
    /// Kills the server and every process it started.
    ///
    /// A server is often started through a wrapper, like `npx` or a shell
    /// script. Killing only the wrapper would leave the real server running.
    ///
    /// Call this only while `child` has not been waited for. Until then the
    /// group id cannot belong to any other process.
    async fn kill(&self, child: &mut Child) {
        if let Some(group) = self.group {
            // The call fails when the group is already empty. Nothing to do then.
            let _ = killpg(group, Signal::SIGKILL);
        }
        // Covers a server without a group, and collects the exit status.
        let _ = child.kill().await;
    }
}

/// The channels the event loop writes to.
struct Io {
    to_client: UnboundedSender<String>,
    /// `None` once the server's stdin is closed.
    to_server: Option<UnboundedSender<String>>,
    audit: AuditHandle,
    /// Timers send their events back through this.
    events: Sender<Event>,
}

impl Io {
    /// Carries out the core's actions. Returns `false` when the client is gone.
    fn perform(&mut self, actions: Vec<Action>) -> bool {
        let mut client_alive = true;
        for action in actions {
            match action {
                Action::ToClient(line) => {
                    // Sending fails only when the writer task has stopped,
                    // which happens when client stdout is closed.
                    client_alive &= self.to_client.send(line).is_ok();
                }
                Action::ToServer(line) => {
                    // A server that is going away may miss a message. Its exit
                    // is reported to the client by the `ServerClosed` event.
                    if let Some(to_server) = &self.to_server {
                        let _ = to_server.send(line);
                    }
                }
                Action::Audit(record) => self.audit.record(record),
                Action::Warn(text) => eprintln!("mcp-gateway: {text}"),
                Action::StartTimer {
                    call,
                    attempt,
                    after,
                } => {
                    self.send_later(Event::Timeout { call, attempt }, after);
                }
                Action::StartRetry { call, after } => {
                    self.send_later(Event::RetryDue { call }, after);
                }
            }
        }
        client_alive
    }

    fn send_later(&self, event: Event, after: Duration) {
        let events = self.events.clone();
        tokio::spawn(async move {
            sleep(after).await;
            let _ = events.send(event).await;
        });
    }
}

/// Reads lines and turns each into an event. Sends `closed` at end of input.
fn spawn_reader<R>(input: R, events: Sender<Event>, line_event: fn(String) -> Event, closed: Event)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut reader = LineReader::new(input);
        // A read error ends the stream the same way as end of input.
        while let Ok(Some(line)) = reader.next_line().await {
            if events.send(line_event(line)).await.is_err() {
                return;
            }
        }
        let _ = events.send(closed).await;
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

/// Turns SIGINT and SIGTERM into `Event::Shutdown`, so the server is stopped
/// in order instead of being left behind as an orphan.
fn spawn_signal_listener(events: Sender<Event>) -> anyhow::Result<()> {
    let mut interrupt = signal(SignalKind::interrupt()).context("cannot listen for SIGINT")?;
    let mut terminate = signal(SignalKind::terminate()).context("cannot listen for SIGTERM")?;
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
            }
            if events.send(Event::Shutdown).await.is_err() {
                return;
            }
        }
    });
    Ok(())
}

/// The exit code after the server closed its stdout.
///
/// A server that closes stdout normally exits at once. One that lingers past
/// the grace period is killed.
async fn wait_for_exit(
    server: &Server,
    child: &mut Child,
    grace: Duration,
    client_left: bool,
) -> i32 {
    match timeout(grace, child.wait()).await {
        // `code()` is `None` when a signal killed the server.
        Ok(Ok(status)) => status.code().unwrap_or(1),
        Ok(Err(_)) => 1,
        Err(_) => {
            server.kill(child).await;
            if client_left { 0 } else { 1 }
        }
    }
}
