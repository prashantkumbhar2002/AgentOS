//! The command line: `mcp-sandbox run`.

use std::path::PathBuf;
use std::process::{Command, Output};

use tempfile::TempDir;

const SANDBOX: &str = env!("CARGO_BIN_EXE_mcp-sandbox");

/// A folder with a script, and a config file when one is given.
struct Case {
    folder: TempDir,
}

impl Case {
    fn new(script: &str) -> Case {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("script.js"), script).unwrap();
        Case { folder }
    }

    fn config(self, toml: &str) -> Case {
        std::fs::write(self.folder.path().join("sandbox.toml"), toml).unwrap();
        self
    }

    fn script(&self) -> PathBuf {
        self.folder.path().join("script.js")
    }

    fn run(&self) -> Finished {
        let mut command = Command::new(SANDBOX);
        command.arg("run");
        let config = self.folder.path().join("sandbox.toml");
        if config.exists() {
            command.arg("--config").arg(config);
        }
        finish(command.arg(self.script()).output().unwrap())
    }
}

struct Finished {
    code: i32,
    stdout: String,
    stderr: String,
}

fn finish(output: Output) -> Finished {
    Finished {
        code: output.status.code().expect("the process exits by itself"),
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
    }
}

#[test]
fn run_prints_the_value() {
    let done = Case::new("return {a: 1};").run();
    assert_eq!(done.stdout, "{\"a\":1}\n");
    assert_eq!(done.stderr, "");
    assert_eq!(done.code, 0);
}

#[test]
fn run_sends_console_output_to_stderr() {
    let done = Case::new(r#"console.log("hello"); return 5;"#).run();
    assert_eq!(done.stdout, "5\n");
    assert_eq!(done.stderr, "hello\n");
    assert_eq!(done.code, 0);
}

#[test]
fn run_exits_1_on_a_script_error() {
    let done = Case::new(r#"console.log("first"); throw new TypeError("boom");"#).run();
    assert_eq!(done.stdout, "");
    assert!(done.stderr.starts_with("first\n"), "{}", done.stderr);
    assert!(
        done.stderr
            .contains("mcp-sandbox: TypeError: boom (line 1, column "),
        "{}",
        done.stderr
    );
    assert_eq!(done.code, 1);
}

#[test]
fn run_exits_1_on_a_limit() {
    let done = Case::new("while (true) {}")
        .config("[limits]\ncompute_ms = 100")
        .run();
    assert_eq!(done.stdout, "");
    assert!(done.stderr.contains("limit_compute"), "{}", done.stderr);
    assert_eq!(done.code, 1);
}

#[test]
fn run_exits_2_for_a_missing_file_and_a_bad_config() {
    let missing = finish(
        Command::new(SANDBOX)
            .args(["run", "/no/such/script.js"])
            .output()
            .unwrap(),
    );
    assert_eq!(missing.code, 2);
    assert!(
        missing.stderr.starts_with("mcp-sandbox: "),
        "{}",
        missing.stderr
    );
    assert!(
        missing.stderr.contains("/no/such/script.js"),
        "{}",
        missing.stderr
    );

    let bad = Case::new("return 1;")
        .config("[limits]\nnonsense = 1")
        .run();
    assert_eq!(bad.code, 2);
    assert!(bad.stderr.starts_with("mcp-sandbox: "), "{}", bad.stderr);
    assert_eq!(bad.stdout, "");
}

#[test]
fn a_usage_error_exits_2() {
    let done = finish(Command::new(SANDBOX).arg("run").output().unwrap());
    assert_eq!(done.code, 2);
    let done = finish(Command::new(SANDBOX).arg("--nonsense").output().unwrap());
    assert_eq!(done.code, 2);
}

#[test]
fn a_tool_call_without_a_server_is_unknown() {
    let done = Case::new("try { await tools.x({}) } catch (e) { return e.kind }").run();
    assert_eq!(done.stdout, "\"unknown_tool\"\n");
    assert_eq!(done.code, 0);
}
