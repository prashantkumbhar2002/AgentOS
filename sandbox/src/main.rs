//! `mcp-sandbox`: the command line of the code mode sandbox.

use std::path::PathBuf;

use anyhow::Context;
use clap::{Parser, Subcommand};
use sandbox::api::typescript_api;
use sandbox::client::ChildSession;
use sandbox::config::SandboxConfig;
use sandbox::{CancelToken, Engine, NoTools, Outcome, RunReport, RunRequest};

/// Runs model-written JavaScript inside WebAssembly, in front of an MCP server.
#[derive(Parser)]
#[command(
    name = "mcp-sandbox",
    version,
    args_conflicts_with_subcommands = true,
    subcommand_negates_reqs = true
)]
struct Cli {
    #[command(subcommand)]
    mode: Option<Mode>,

    /// The config file. Without it, every setting has its default.
    #[arg(long, value_name = "FILE")]
    config: Option<PathBuf>,

    /// The MCP server command and its arguments, after `--`.
    #[arg(last = true, required = true)]
    server: Vec<String>,
}

#[derive(Subcommand)]
enum Mode {
    /// Run one script and print its result.
    Run {
        /// The config file. Without it, every setting has its default.
        #[arg(long, value_name = "FILE")]
        config: Option<PathBuf>,
        /// A file with the body of an async function.
        script: PathBuf,
        /// An MCP server whose tools the script can call, after `--`.
        #[arg(last = true)]
        server: Vec<String>,
    },
    /// Print the typed API of a server's tools.
    Api {
        /// The config file. Without it, every setting has its default.
        #[arg(long, value_name = "FILE")]
        config: Option<PathBuf>,
        /// The MCP server command and its arguments, after `--`.
        #[arg(last = true, required = true)]
        server: Vec<String>,
    },
}

/// Success.
const EXIT_OK: i32 = 0;
/// The script failed or hit a limit.
const EXIT_SCRIPT: i32 = 1;
/// A usage error, or the sandbox could not start. Clap uses the same code.
const EXIT_START: i32 = 2;

fn main() {
    let cli = Cli::parse();
    let result = match cli.mode {
        None => serve(cli.config, cli.server),
        Some(Mode::Run {
            config,
            script,
            server,
        }) => run(config, script, &server),
        Some(Mode::Api { config, server }) => api(config, &server),
    };
    let code = result.unwrap_or_else(|error| {
        // `{:#}` prints the whole chain of causes on one line.
        eprintln!("mcp-sandbox: {error:#}");
        EXIT_START
    });
    // Tokio reads stdin on a helper thread that cannot be interrupted. A normal
    // return would wait for it until the client sends one more line.
    std::process::exit(code);
}

fn serve(config: Option<PathBuf>, server: Vec<String>) -> anyhow::Result<i32> {
    let config = SandboxConfig::load(config.as_deref())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("cannot start the async runtime")?;
    let code = runtime.block_on(sandbox::runtime::serve(config, server));
    // Do not wait for the stdin helper thread here either.
    runtime.shutdown_background();
    code
}

fn run(config: Option<PathBuf>, script: PathBuf, server: &[String]) -> anyhow::Result<i32> {
    let config = SandboxConfig::load(config.as_deref())?;
    let code = std::fs::read_to_string(&script)
        .with_context(|| format!("cannot read the script {}", script.display()))?;
    let engine = Engine::new()?;
    let request = RunRequest {
        code: &code,
        limits: &config.limits,
        cancel: CancelToken::default(),
    };
    if server.is_empty() {
        return Ok(print_report(&engine.run(request, &mut NoTools)));
    }
    let mut session = ChildSession::start(server, &config.tools.name)?;
    let code = print_report(&engine.run(request, &mut session));
    close(session);
    Ok(code)
}

fn api(config: Option<PathBuf>, server: &[String]) -> anyhow::Result<i32> {
    let config = SandboxConfig::load(config.as_deref())?;
    let session = ChildSession::start(server, &config.tools.name)?;
    let api = typescript_api(session.tools(), config.tools.api_max_bytes);
    close(session);
    if api.shortened {
        eprintln!(
            "mcp-sandbox: the typed API is larger than api_max_bytes ({}), so each tool has its short form",
            config.tools.api_max_bytes
        );
    }
    print!("{}", api.text);
    Ok(EXIT_OK)
}

/// A server that does not exit by itself changes nothing about the result.
fn close(session: ChildSession) {
    if let Err(error) = session.close() {
        eprintln!("mcp-sandbox: {error:#}");
    }
}

/// The value goes to stdout. Console output and the error go to stderr.
fn print_report(report: &RunReport) -> i32 {
    eprint!("{}", report.console);
    match (&report.outcome, &report.value, &report.error) {
        (Outcome::Ok, Some(value), _) => {
            println!("{value}");
            EXIT_OK
        }
        (Outcome::ScriptError, _, Some(error)) => {
            eprintln!("mcp-sandbox: {error}");
            EXIT_SCRIPT
        }
        (outcome, _, _) => {
            eprintln!("mcp-sandbox: the run stopped: {}", outcome.code());
            EXIT_SCRIPT
        }
    }
}
