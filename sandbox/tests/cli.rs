//! The command line: `mcp-sandbox run`.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::session::fake_server;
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

    /// `mcp-sandbox <mode>`, with the config file when there is one.
    fn command(&self, mode: &str) -> Command {
        let mut command = Command::new(SANDBOX);
        command.arg(mode);
        let config = self.folder.path().join("sandbox.toml");
        if config.exists() {
            command.arg("--config").arg(config);
        }
        command
    }

    fn run(&self) -> Finished {
        finish(self.command("run").arg(self.script()).output().unwrap())
    }

    /// `mcp-sandbox run SCRIPT -- SERVER`
    fn run_with(&self, server: &Path) -> Finished {
        let mut command = self.command("run");
        command.arg(self.script()).arg("--").arg(server);
        finish(command.output().unwrap())
    }

    /// `mcp-sandbox api -- SERVER`
    fn api(&self, server: &[&str]) -> Finished {
        finish(self.command("api").arg("--").args(server).output().unwrap())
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

// ---- With a server ----

#[test]
fn run_with_a_server_calls_its_tools() {
    let done = Case::new(r#"return await tools.echo({text: "hi"});"#).run_with(&fake_server());
    assert_eq!(done.stdout, "\"hi\"\n", "{}", done.stderr);
    assert_eq!(done.code, 0);
}

#[test]
fn run_with_a_server_reports_a_tool_error() {
    let done = Case::new("await tools.tool_error({});").run_with(&fake_server());
    assert!(
        done.stderr.contains("ToolError: bad input"),
        "{}",
        done.stderr
    );
    assert_eq!(done.stdout, "");
    assert_eq!(done.code, 1);
}

#[test]
fn run_with_a_server_handles_many_calls_and_an_unknown_tool() {
    let done = Case::new(
        "for (let i = 0; i < 3; i++) await tools.counter({}); \
         let kind; try { await tools.nope({}); } catch (e) { kind = e.kind; } \
         let rpc; try { await tools.fail({}); } catch (e) { rpc = [e.kind, e.message]; } \
         return [await tools.counter({}), kind, rpc];",
    )
    .run_with(&fake_server());
    assert_eq!(
        done.stdout, "[\"4\",\"unknown_tool\",[\"rpc_error\",\"boom\"]]\n",
        "{}",
        done.stderr
    );
}

#[test]
fn run_with_a_server_that_dies_ends_with_an_error() {
    let done = Case::new("await tools.crash({});").run_with(&fake_server());
    assert!(
        done.stderr.contains("the server process ended"),
        "{}",
        done.stderr
    );
    assert_eq!(done.code, 1);
}

#[test]
fn run_with_a_slow_server_ends_at_the_total_time_limit() {
    let started = std::time::Instant::now();
    let done = Case::new("await tools.slow({ms: 60000});")
        .config("[limits]\ntimeout_ms = 300")
        .run_with(&fake_server());
    assert!(done.stderr.contains("limit_time"), "{}", done.stderr);
    assert_eq!(done.code, 1);
    assert!(started.elapsed() < std::time::Duration::from_secs(20));
}

#[test]
fn api_prints_the_typed_api() {
    let server = fake_server();
    let done = Case::new("").api(&[server.to_str().unwrap()]);
    assert!(
        done.stdout.starts_with("declare const tools: {"),
        "{}",
        done.stdout
    );
    assert!(done.stdout.contains("echo(args:"), "{}", done.stdout);
    assert_eq!(done.code, 0, "{}", done.stderr);
}

#[test]
fn api_warns_when_the_short_form_is_used() {
    let server = fake_server();
    let done = Case::new("")
        .config("[tools]\napi_max_bytes = 50")
        .api(&[server.to_str().unwrap()]);
    assert!(
        done.stdout.contains("echo(args: object)"),
        "{}",
        done.stdout
    );
    assert!(done.stderr.contains("api_max_bytes"), "{}", done.stderr);
    assert_eq!(done.code, 0);
}

#[test]
fn a_server_command_that_does_not_start_exits_2() {
    let done = Case::new("return 1;").run_with(Path::new("/no/such/server"));
    assert_eq!(done.code, 2);
    assert!(done.stderr.contains("/no/such/server"), "{}", done.stderr);
    // A process that ends without an answer is not a server.
    let done = Case::new("").api(&["true"]);
    assert_eq!(done.code, 2);
    assert!(done.stderr.starts_with("mcp-sandbox: "), "{}", done.stderr);
}

/// A server that answers `initialize` with these capabilities, then waits for the end of input.
fn tiny_server(capabilities: &str) -> [String; 3] {
    let answer = format!(
        r#"{{"jsonrpc":"2.0","id":"mcp-sandbox:1","result":{{"capabilities":{capabilities}}}}}"#
    );
    let script = format!("read line; echo 'not json'; echo '{answer}'; cat > /dev/null");
    ["sh".to_string(), "-c".to_string(), script]
}

#[test]
fn a_server_with_no_tools_capability_gives_an_empty_api() {
    let command = tiny_server("{}");
    let done = Case::new("").api(&command.each_ref().map(String::as_str));
    assert_eq!(
        done.stdout, "declare const tools: {\n};\n",
        "{}",
        done.stderr
    );
    assert_eq!(done.code, 0);
}

#[test]
fn a_tool_answer_nested_too_deep_is_an_rpc_error() {
    let script = r#"
        read a; echo '{"id":"mcp-sandbox:1","result":{"capabilities":{"tools":{}}}}'
        read b; read c; echo '{"id":"mcp-sandbox:2","result":{"tools":[{"name":"t"}]}}'
        read d; echo '{"id":"mcp-sandbox:3","result":{"structuredContent":DEEP}}'
        cat > /dev/null"#
        .replace("DEEP", &format!("{}1{}", "[".repeat(200), "]".repeat(200)));
    let case = Case::new("try { await tools.t({}); } catch (e) { return e.kind; }")
        .config("[limits]\ntimeout_ms = 5000");
    let mut command = case.command("run");
    command.arg(case.script()).args(["--", "sh", "-c", &script]);
    let done = finish(command.output().unwrap());
    assert_eq!(done.stdout, "\"rpc_error\"\n", "{}", done.stderr);
}
