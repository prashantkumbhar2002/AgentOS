//! Tests of the `scanner` binary: output, exit codes, and options.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use tempfile::TempDir;

struct Output {
    code: i32,
    stdout: String,
    stderr: String,
}

/// Runs the binary with these arguments and this text on stdin.
fn run(args: &[&str], stdin: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_scanner"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    Output {
        code: output.status.code().unwrap(),
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
    }
}

/// Writes a file into the folder and returns its path as text.
fn file(dir: &TempDir, name: &str, content: &str) -> String {
    let path = dir.path().join(name);
    std::fs::write(&path, content).unwrap();
    path.to_str().unwrap().to_string()
}

/// Token-shaped, and put together at run time.
fn token() -> String {
    format!("ghp_{}", "A".repeat(36))
}

#[test]
fn clean_file_exits_zero() {
    let dir = TempDir::new().unwrap();
    let path = file(&dir, "a.txt", "nothing here\n");
    let output = run(&["scan", &path], "");
    assert_eq!((output.code, output.stdout.as_str()), (0, ""));
}

#[test]
fn reports_file_line_column_and_rule() {
    let dir = TempDir::new().unwrap();
    let path = file(&dir, "a.txt", &format!("line one\nkey = {}\n", token()));
    let output = run(&["scan", &path], "");
    assert_eq!(output.stdout, format!("{path}:2:7: github_token\n"));
    assert_eq!(output.code, 1);
    assert!(!output.stdout.contains(&token()));
    assert!(!output.stderr.contains(&token()));
}

#[test]
fn column_counts_characters() {
    let dir = TempDir::new().unwrap();
    let path = file(&dir, "a.txt", &format!("é {}", token()));
    let output = run(&["scan", &path], "");
    assert_eq!(output.stdout, format!("{path}:1:3: github_token\n"));
}

#[test]
fn reads_stdin_without_a_file() {
    let output = run(&["scan"], &token());
    assert_eq!(output.stdout, "<stdin>:1:1: github_token\n");
    assert_eq!(output.code, 1);
}

#[test]
fn scans_every_named_file() {
    let dir = TempDir::new().unwrap();
    let clean = file(&dir, "a.txt", "nothing here\n");
    let dirty = file(&dir, "b.txt", &token());
    let output = run(&["scan", &clean, &dirty], "");
    assert_eq!(output.stdout, format!("{dirty}:1:1: github_token\n"));
    assert_eq!(output.code, 1);
}

#[test]
fn default_group_is_secret() {
    let dir = TempDir::new().unwrap();
    let path = file(&dir, "a.txt", "jane@example.com DB_PASSWORD=hunter2");
    let output = run(&["scan", &path], "");
    assert_eq!((output.code, output.stdout.as_str()), (0, ""));

    let output = run(&["scan", "--groups", "secret,generic,pii", &path], "");
    assert_eq!(output.code, 1);
    assert_eq!(
        output.stdout,
        format!("{path}:1:1: email\n{path}:1:30: generic_assignment\n")
    );
}

#[test]
fn format_json_prints_one_object_per_finding() {
    let dir = TempDir::new().unwrap();
    let path = file(&dir, "a.txt", &format!("line one\nkey = {}\n", token()));
    let output = run(&["scan", "--format", "json", &path], "");
    let lines: Vec<&str> = output.stdout.lines().collect();
    assert_eq!(lines.len(), 1);
    assert_eq!(
        serde_json::from_str::<Value>(lines[0]).unwrap(),
        json!({"file": path, "line": 2, "column": 7, "rule": "github_token", "group": "secret"})
    );
}

#[test]
fn json_input_reports_paths() {
    let dir = TempDir::new().unwrap();
    let nested = file(&dir, "a.json", &json!({"a": {"b": token()}}).to_string());
    let output = run(&["scan", "--json", &nested], "");
    assert_eq!(output.stdout, format!("{nested}:a.b: github_token\n"));
    assert_eq!(output.code, 1);

    let root = file(&dir, "b.json", &json!(token()).to_string());
    let output = run(&["scan", "--json", &root], "");
    assert_eq!(output.stdout, format!("{root}:$: github_token\n"));

    let output = run(&["scan", "--json", "--format", "json", &nested], "");
    assert_eq!(
        serde_json::from_str::<Value>(output.stdout.trim()).unwrap(),
        json!({"file": nested, "path": "a.b", "rule": "github_token", "group": "secret"})
    );
}

#[test]
fn redact_writes_the_redacted_text() {
    let output = run(&["redact"], &format!("x {} y", token()));
    assert_eq!(output.stdout, "x [REDACTED:github_token] y");
    assert_eq!(output.code, 0);
}

#[test]
fn redact_reads_a_file() {
    let dir = TempDir::new().unwrap();
    let path = file(&dir, "a.txt", &format!("x {} y\n", token()));
    let output = run(&["redact", &path], "");
    assert_eq!(output.stdout, "x [REDACTED:github_token] y\n");
}

#[test]
fn redact_json_writes_valid_json() {
    let input = json!({"k": token(), "n": 1}).to_string();
    let output = run(&["redact", "--json"], &input);
    assert_eq!(
        serde_json::from_str::<Value>(&output.stdout).unwrap(),
        json!({"k": "[REDACTED:github_token]", "n": 1})
    );
    assert!(output.stdout.ends_with('\n'));
    assert_eq!(output.code, 0);
}

#[test]
fn config_adds_custom_rules_from_a_gateway_file() {
    let dir = TempDir::new().unwrap();
    let config = file(
        &dir,
        "gateway.toml",
        "[policy]\ndefault = \"allow\"\n[scan]\n[scan.audit]\ngroups = []\n[[scan.rules]]\nid = \"emp\"\ngroup = \"secret\"\npattern = 'EMP-\\d{6}'",
    );
    let output = run(&["scan", "--config", &config], "EMP-123456");
    assert_eq!(output.stdout, "<stdin>:1:1: emp\n");
    assert_eq!(output.code, 1);
}

#[test]
fn errors_exit_two() {
    let dir = TempDir::new().unwrap();
    let missing = dir.path().join("missing.txt");
    let output = run(&["scan", missing.to_str().unwrap()], "");
    assert_eq!(output.code, 2);
    assert!(output.stderr.starts_with("scanner: "), "{}", output.stderr);
    assert!(output.stderr.contains("missing.txt"), "{}", output.stderr);

    let output = run(&["scan", "--json"], "{");
    assert_eq!(output.code, 2);

    let config = file(&dir, "scan.toml", "[scan]\ndisable = [\"nope\"]");
    let output = run(&["scan", "--config", &config], "x");
    assert_eq!(output.code, 2);
    assert!(output.stderr.contains("nope"), "{}", output.stderr);

    let output = run(&["scan", "--groups", "other"], "x");
    assert_eq!(output.code, 2);

    let output = run(&["redact", "--json"], "{");
    assert_eq!(output.code, 2);
}

#[test]
fn an_error_never_prints_the_input() {
    // Invalid JSON that holds a token: the parse error must not quote it.
    let output = run(
        &["scan", "--json"],
        &format!("{{\"k\": \"{}\" oops", token()),
    );
    assert_eq!(output.code, 2);
    assert!(!output.stderr.contains(&token()), "{}", output.stderr);
}

#[test]
fn file_path_is_not_scanned_as_content() {
    let dir = TempDir::new().unwrap();
    let path = file(&dir, "a.txt", "nothing here");
    assert!(Path::new(&path).exists());
    let output = run(&["scan", &path], &token());
    // The token on stdin is ignored when a file is named.
    assert_eq!(output.code, 0);
}

#[test]
fn scan_reads_files_that_are_not_utf8() {
    // A pre-commit check gets images and other binary files in its list.
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("a.bin");
    let mut bytes = vec![0xff, 0xfe, b'\n'];
    bytes.extend_from_slice(token().as_bytes());
    std::fs::write(&path, bytes).unwrap();
    let path = path.to_str().unwrap();

    let output = run(&["scan", path], "");
    assert_eq!(output.stdout, format!("{path}:2:1: github_token\n"));
    assert_eq!(output.code, 1);

    // `redact` would have to change the bytes it cannot read, so it refuses.
    let output = run(&["redact", path], "");
    assert_eq!(output.code, 2);
    assert_eq!(output.stdout, "");
}

#[test]
fn redact_json_keeps_numbers_digit_for_digit() {
    // Also in a build of this package alone, where no other crate turns on exact numbers.
    let input = format!(
        r#"{{"n":1.50,"big":12345678901234567890123,"e":1e3,"k":"{}"}}"#,
        token()
    );
    let output = run(&["redact", "--json"], &input);
    assert_eq!(
        output.stdout,
        "{\"big\":12345678901234567890123,\"e\":1e+3,\"k\":\"[REDACTED:github_token]\",\"n\":1.50}\n"
    );
    // `1e3` comes back as `1e+3`: the same number, with the sign of its exponent written out.
}
