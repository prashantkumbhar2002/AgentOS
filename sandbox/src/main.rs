//! `mcp-sandbox`: the command line of the code mode sandbox.

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Context;
use clap::{Parser, Subcommand};
use sandbox::config::SandboxConfig;
use sandbox::{CancelToken, Engine, NoTools, Outcome, RunReport, RunRequest};

#[derive(Parser)]
#[command(
    name = "mcp-sandbox",
    version,
    about = "Runs model-written JavaScript inside WebAssembly, in front of an MCP server"
)]
struct Cli {
    #[command(subcommand)]
    command: Mode,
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
    },
}

/// Success.
const EXIT_OK: u8 = 0;
/// The script failed or hit a limit.
const EXIT_SCRIPT: u8 = 1;
/// A usage error, or the sandbox could not start. Clap uses the same code.
const EXIT_START: u8 = 2;

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Mode::Run { config, script } => run(config, script),
    };
    match result {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("mcp-sandbox: {error:#}");
            ExitCode::from(EXIT_START)
        }
    }
}

fn run(config: Option<PathBuf>, script: PathBuf) -> anyhow::Result<u8> {
    let config = SandboxConfig::load(config.as_deref())?;
    let code = std::fs::read_to_string(&script)
        .with_context(|| format!("cannot read the script {}", script.display()))?;
    let engine = Engine::new()?;
    let request = RunRequest {
        code: &code,
        limits: &config.limits,
        cancel: CancelToken::default(),
    };
    Ok(print_report(&engine.run(request, &mut NoTools)))
}

/// The value goes to stdout. Console output and the error go to stderr.
fn print_report(report: &RunReport) -> u8 {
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
