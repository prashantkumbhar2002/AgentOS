//! The `scanner` command: find or redact secrets in files and on stdin.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Context;
use clap::{Args, Parser, Subcommand, ValueEnum};
use scanner::{Group, ScanConfig, Scanner};
use serde::Deserialize;
use serde_json::{Value, json};

/// Finds secrets and personal data in text and JSON.
#[derive(Parser)]
#[command(name = "scanner", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Lists the findings. Exit code 1 means there are findings.
    Scan {
        #[command(flatten)]
        options: Options,
        /// How to print a finding.
        #[arg(long, value_enum, default_value = "text")]
        format: Format,
        /// Files to scan. Without a file, the input is stdin.
        files: Vec<PathBuf>,
    },
    /// Writes the input to stdout with every finding replaced by a marker.
    Redact {
        #[command(flatten)]
        options: Options,
        /// The file to redact. Without a file, the input is stdin.
        file: Option<PathBuf>,
    },
}

#[derive(Args)]
struct Options {
    /// A TOML file with a `[scan]` table. A gateway.toml works.
    #[arg(long)]
    config: Option<PathBuf>,
    /// The rule groups to use, separated by commas.
    #[arg(long, value_enum, value_delimiter = ',', default_value = "secret")]
    groups: Vec<GroupName>,
    /// Treat each input as one JSON document and scan its string values.
    #[arg(long)]
    json: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum GroupName {
    Secret,
    Generic,
    Pii,
}

impl From<GroupName> for Group {
    fn from(name: GroupName) -> Group {
        match name {
            GroupName::Secret => Group::Secret,
            GroupName::Generic => Group::Generic,
            GroupName::Pii => Group::Pii,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    Text,
    Json,
}

/// The part of a config file that the scanner reads. Every other table is ignored.
#[derive(Default, Deserialize)]
struct ConfigFile {
    #[serde(default)]
    scan: ScanConfig,
}

const FOUND: u8 = 1;
const FAILED: u8 = 2;

fn main() -> ExitCode {
    // A usage error makes clap print its message and exit with code 2.
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Scan {
            options,
            format,
            files,
        } => scan(&options, format, &files),
        Command::Redact { options, file } => redact(&options, file.as_deref()).map(|()| false),
    };
    match result {
        Ok(false) => ExitCode::SUCCESS,
        Ok(true) => ExitCode::from(FOUND),
        Err(error) => {
            // `{:#}` prints the whole chain of causes on one line.
            eprintln!("scanner: {error:#}");
            ExitCode::from(FAILED)
        }
    }
}

fn build_scanner(options: &Options) -> anyhow::Result<Scanner> {
    let config = match &options.config {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("cannot read config file {}", path.display()))?;
            toml::from_str::<ConfigFile>(&text)
                .with_context(|| format!("invalid config file {}", path.display()))?
                .scan
        }
        None => ScanConfig::default(),
    };
    let groups: Vec<Group> = options.groups.iter().map(|&name| name.into()).collect();
    Scanner::new(&config, &groups).context("invalid scan config")
}

/// What to do with input bytes that are not UTF-8 text.
#[derive(Clone, Copy, PartialEq)]
enum BadBytes {
    /// Read each bad sequence as U+FFFD. Fine for a scan, which only reports.
    Replace,
    /// Fail. A redacted copy must not change bytes that it could not read.
    Refuse,
}

/// The shown name and the text of one input. `None` reads stdin.
fn read_input(path: Option<&Path>, bad_bytes: BadBytes) -> anyhow::Result<(String, String)> {
    let (name, bytes) = match path {
        Some(path) => {
            let bytes =
                std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
            (path.display().to_string(), bytes)
        }
        None => {
            let mut bytes = Vec::new();
            std::io::stdin()
                .read_to_end(&mut bytes)
                .context("cannot read stdin")?;
            ("<stdin>".to_string(), bytes)
        }
    };
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) if bad_bytes == BadBytes::Replace => {
            String::from_utf8_lossy(error.as_bytes()).into_owned()
        }
        Err(_) => anyhow::bail!("{name} is not UTF-8 text"),
    };
    Ok((name, text))
}

/// Parses an input as JSON. The error names the place, never the content.
fn parse_json(name: &str, text: &str) -> anyhow::Result<Value> {
    serde_json::from_str(text).with_context(|| format!("{name} is not valid JSON"))
}

/// Returns whether anything was found.
fn scan(options: &Options, format: Format, files: &[PathBuf]) -> anyhow::Result<bool> {
    let scanner = build_scanner(options)?;
    let inputs: Vec<Option<&Path>> = if files.is_empty() {
        vec![None]
    } else {
        files.iter().map(|path| Some(path.as_path())).collect()
    };

    let mut stdout = std::io::stdout().lock();
    let mut found = false;
    for input in inputs {
        let (name, text) = read_input(input, BadBytes::Replace)?;
        let lines = if options.json {
            json_findings(&scanner, &name, &text, format)?
        } else {
            text_findings(&scanner, &name, &text, format)
        };
        found |= !lines.is_empty();
        for line in lines {
            writeln!(stdout, "{line}").context("cannot write to stdout")?;
        }
    }
    Ok(found)
}

fn text_findings(scanner: &Scanner, name: &str, text: &str, format: Format) -> Vec<String> {
    scanner
        .scan(text)
        .iter()
        .map(|finding| {
            let (line, column) = position(text, finding.start);
            match format {
                Format::Text => format!("{name}:{line}:{column}: {}", finding.rule),
                Format::Json => json!({"file": name, "line": line, "column": column,
                    "rule": finding.rule, "group": finding.group})
                .to_string(),
            }
        })
        .collect()
}

fn json_findings(
    scanner: &Scanner,
    name: &str,
    text: &str,
    format: Format,
) -> anyhow::Result<Vec<String>> {
    let mut document = parse_json(name, text)?;
    let findings = scanner.redact_json(&mut document, &[]);
    Ok(findings
        .iter()
        .map(|finding| match format {
            Format::Text => {
                let path = if finding.path.is_empty() {
                    "$"
                } else {
                    &finding.path
                };
                format!("{name}:{path}: {}", finding.rule)
            }
            Format::Json => json!({"file": name, "path": finding.path,
                "rule": finding.rule, "group": finding.group})
            .to_string(),
        })
        .collect())
}

/// The line and column of a byte offset, both starting at 1. The column counts characters.
fn position(text: &str, offset: usize) -> (usize, usize) {
    let before = &text[..offset];
    let line = before.matches('\n').count() + 1;
    let line_start = before.rfind('\n').map_or(0, |at| at + 1);
    let column = before[line_start..].chars().count() + 1;
    (line, column)
}

fn redact(options: &Options, file: Option<&Path>) -> anyhow::Result<()> {
    let scanner = build_scanner(options)?;
    let (name, text) = read_input(file, BadBytes::Refuse)?;
    let output = if options.json {
        let mut document = parse_json(&name, &text)?;
        scanner.redact_json(&mut document, &[]);
        format!("{document}\n")
    } else {
        scanner.redact(&text).text.into_owned()
    };
    std::io::stdout()
        .lock()
        .write_all(output.as_bytes())
        .context("cannot write to stdout")
}
