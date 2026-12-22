#![deny(clippy::print_stdout)]

use std::path::PathBuf;

use clap::Parser;
use mcp_gateway::config::Config;
use mcp_gateway::runtime;

/// A stdio proxy between an MCP client and an MCP server.
/// It audits tool calls, applies policy, and adds timeouts, retries, and a cache.
#[derive(Parser)]
#[command(name = "mcp-gateway", version)]
struct Cli {
    /// Path to gateway.toml. Without it the gateway only audits.
    #[arg(long)]
    config: Option<PathBuf>,

    /// The MCP server command and its arguments, after `--`.
    #[arg(last = true, required = true)]
    command: Vec<String>,
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let cli = Cli::parse();
    let code = match start(cli).await {
        Ok(code) => code,
        Err(error) => {
            // `{:#}` prints the whole chain of causes on one line.
            eprintln!("mcp-gateway: {error:#}");
            1
        }
    };
    // Tokio reads stdin on a helper thread that cannot be interrupted. A normal
    // return would wait for that thread, so the process would hang until the
    // client sends one more line. `exit` ends the process now.
    std::process::exit(code);
}

async fn start(cli: Cli) -> anyhow::Result<i32> {
    let config = Config::load(cli.config.as_deref())?;
    runtime::run(config, cli.command).await
}
