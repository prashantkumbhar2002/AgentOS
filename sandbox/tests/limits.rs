//! What a script cannot reach, and what stops it.

mod common;

use std::thread;
use std::time::{Duration, Instant};

use common::FakeTools;
use sandbox::{
    CallOutcome, CancelToken, Interrupted, Limits, NoTools, Outcome, RunReport, RunRequest,
};
use serde_json::json;

// ---- No way out ----

#[test]
fn the_script_has_no_way_out() {
    for name in [
        "require",
        "process",
        "fetch",
        "setTimeout",
        "setInterval",
        "std",
        "os",
        "WebAssembly",
    ] {
        assert_eq!(
            common::eval(&format!("return typeof {name};")),
            json!("undefined"),
            "{name}"
        );
    }
    // The prelude leaves no helper behind.
    assert_eq!(
        common::eval(
            r#"return Object.getOwnPropertyNames(globalThis).filter(n => n.startsWith("_"));"#
        ),
        json!([])
    );
    assert_eq!(
        common::eval(
            r#"try { await import("fs"); return "loaded"; } catch (e) { return "refused"; }"#
        ),
        json!("refused")
    );
    assert_eq!(
        common::eval("return Object.keys(globalThis).sort();"),
        json!(["ToolError", "console", "tools"])
    );
}

// ---- Limits ----

/// Small limits, so a test that hits one is fast.
fn tight() -> Limits {
    Limits {
        memory_mb: 16,
        compute_ms: 200,
        timeout_ms: 1000,
        ..Limits::default()
    }
}

fn run_tight(code: &str) -> RunReport {
    common::run_with(code, &tight(), &mut NoTools)
}

#[test]
fn an_endless_loop_ends_at_the_compute_limit() {
    let report = run_tight("while (true) {}");
    assert_eq!(report.outcome, Outcome::LimitCompute);
    // compute_ms plus 100 ms.
    assert!(
        report.duration < Duration::from_millis(300),
        "{:?}",
        report.duration
    );
    assert!(
        report.compute >= Duration::from_millis(200),
        "{:?}",
        report.compute
    );
}

#[test]
fn a_limit_cannot_be_caught() {
    let report = run_tight("try { while (true) {} } catch (e) {} finally { while (true) {} }");
    assert_eq!(report.outcome, Outcome::LimitCompute);
    assert!(
        report.duration < Duration::from_millis(300),
        "{:?}",
        report.duration
    );

    let limits = Limits {
        max_tool_calls: 3,
        ..tight()
    };
    let mut tools = FakeTools::new().returns("x", json!(1));
    let report = common::run_with(
        "for (;;) { try { await tools.x({}); } catch (e) {} }",
        &limits,
        &mut tools,
    );
    assert_eq!(report.outcome, Outcome::LimitCalls);
    assert_eq!(report.tool_calls.len(), 3);
    assert_eq!(tools.calls.len(), 3);
}

#[test]
fn a_slow_regular_expression_counts_as_compute() {
    let report = run_tight(r#"return /(a+)+$/.test("a".repeat(40) + "b");"#);
    assert_eq!(report.outcome, Outcome::LimitCompute);
}

#[test]
fn waiting_for_a_tool_is_not_compute() {
    let mut tools = FakeTools::new().tool("slow", |_, _| {
        thread::sleep(Duration::from_millis(400));
        Ok(Ok(json!(1)))
    });
    let report = common::run_with("await tools.slow({}); return 1;", &tight(), &mut tools);
    assert_eq!(report.outcome, Outcome::Ok, "{report:?}");
    assert!(
        report.compute < Duration::from_millis(200),
        "{:?}",
        report.compute
    );
    assert!(
        report.duration >= Duration::from_millis(400),
        "{:?}",
        report.duration
    );
}

#[test]
fn the_total_time_limit_ends_a_waiting_run() {
    let mut tools = FakeTools::new().tool("wait", |_, until| {
        thread::sleep(until.remaining());
        Err(Interrupted::TimedOut)
    });
    let report = common::run_with(
        "try { await tools.wait({}); } catch (e) {} return 'caught';",
        &tight(),
        &mut tools,
    );
    assert_eq!(report.outcome, Outcome::LimitTime);
    assert_eq!(report.tool_calls[0].outcome, CallOutcome::Cancelled);
}

#[test]
fn the_total_time_limit_ends_a_script_that_computes_between_waits() {
    // Many short waits and little compute: only the total time can stop this.
    let limits = Limits {
        compute_ms: 5000,
        timeout_ms: 300,
        max_tool_calls: 1_000_000,
        ..tight()
    };
    let mut tools = FakeTools::new().tool("nap", |_, _| {
        thread::sleep(Duration::from_millis(20));
        Ok(Ok(json!(1)))
    });
    let report = common::run_with("for (;;) { await tools.nap({}); }", &limits, &mut tools);
    assert_eq!(report.outcome, Outcome::LimitTime);
    assert!(
        report.duration < Duration::from_millis(450),
        "{:?}",
        report.duration
    );
}

#[test]
fn a_memory_bomb_ends_at_the_memory_limit() {
    let report = run_tight(r#"const a = []; for (;;) a.push(new Array(100000).fill("x"));"#);
    assert_eq!(report.outcome, Outcome::LimitMemory);
}

#[test]
fn a_caught_memory_error_is_still_the_memory_limit() {
    let report = run_tight(
        r#"try { const a = []; for (;;) a.push("x".repeat(1000000)); } catch (e) {} return "went on";"#,
    );
    assert_eq!(report.outcome, Outcome::LimitMemory);
    assert_eq!(report.value, None);
}

#[test]
fn a_tool_result_larger_than_memory_ends_the_run() {
    let mut tools = FakeTools::new().tool("big", |_, _| Ok(Ok(json!("x".repeat(32 << 20)))));
    // A debug build takes over a second to build and copy 32 MB of JSON, so
    // the total time limit is wide here. Only the memory limit can stop this run.
    let limits = Limits {
        timeout_ms: 30_000,
        ..tight()
    };
    let report = common::run_with("return (await tools.big({})).length;", &limits, &mut tools);
    assert_eq!(report.outcome, Outcome::LimitMemory);
}

#[test]
fn deep_recursion_ends_with_an_error() {
    let report = run_tight("const f = () => f(); f();");
    assert_eq!(report.outcome, Outcome::ScriptError, "{report:?}");
}

#[test]
fn too_much_console_output_stops_the_run() {
    let limits = Limits {
        max_output_bytes: 1000,
        ..tight()
    };
    let report = common::run_with(
        r#"for (;;) { try { console.log("x".repeat(100)); } catch (e) {} }"#,
        &limits,
        &mut NoTools,
    );
    assert_eq!(report.outcome, Outcome::LimitOutput);
    assert!(report.console.len() <= 1000, "{}", report.console.len());
    assert!(report.console.len() > 800, "{}", report.console.len());
}

#[test]
fn a_return_value_that_is_too_large() {
    let limits = Limits {
        max_output_bytes: 1000,
        ..tight()
    };
    let report = common::run_with(r#"return "x".repeat(5000);"#, &limits, &mut NoTools);
    assert_eq!(report.outcome, Outcome::LimitOutput);
    assert_eq!(report.value, None);
}

#[test]
fn console_output_and_the_value_share_one_budget() {
    let limits = Limits {
        max_output_bytes: 1000,
        ..tight()
    };
    let report = common::run_with(
        r#"console.log("x".repeat(600)); return "y".repeat(600);"#,
        &limits,
        &mut NoTools,
    );
    assert_eq!(report.outcome, Outcome::LimitOutput);
}

#[test]
fn a_script_that_is_too_large_does_not_start() {
    let limits = Limits {
        max_code_bytes: 10,
        ..tight()
    };
    let report = common::run_with(r#"console.log("ran"); return 1;"#, &limits, &mut NoTools);
    assert_eq!(common::script_error(&report).name, "CodeTooLarge");
    assert_eq!(report.console, "");
}

#[test]
fn cancel_stops_a_running_script() {
    let limits = Limits {
        compute_ms: 5000,
        timeout_ms: 10_000,
        ..tight()
    };
    let cancel = CancelToken::default();
    let remote = cancel.clone();
    let canceller = thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        remote.cancel();
    });
    let request = RunRequest {
        code: "try { while (true) {} } finally { while (true) {} }",
        limits: &limits,
        cancel,
    };
    let report = common::engine().run(request, &mut NoTools);
    canceller.join().unwrap();
    assert_eq!(report.outcome, Outcome::Cancelled);
    // 50 ms until the cancel, plus 100 ms to stop.
    assert!(
        report.duration < Duration::from_millis(150),
        "{:?}",
        report.duration
    );
}

#[test]
fn a_run_that_is_cancelled_before_it_starts_does_nothing() {
    let cancel = CancelToken::default();
    cancel.cancel();
    let request = RunRequest {
        code: r#"console.log("ran"); return 1;"#,
        limits: &tight(),
        cancel,
    };
    let report = common::engine().run(request, &mut NoTools);
    assert_eq!(report.outcome, Outcome::Cancelled);
    assert_eq!(report.console, "");
}

#[test]
fn console_output_before_a_stop_is_kept() {
    let report = run_tight(r#"console.log("before"); while (true) {}"#);
    assert_eq!(report.outcome, Outcome::LimitCompute);
    assert_eq!(report.console, "before\n");
}

// ---- Isolation ----

#[test]
fn runs_do_not_share_state() {
    let first = common::run("globalThis.leak = 42; Object.prototype.bad = 1; return 0;");
    assert_eq!(first.outcome, Outcome::Ok);
    assert_eq!(
        common::eval("return [typeof leak, ({}).bad === undefined];"),
        json!(["undefined", true])
    );
}

#[test]
fn runs_at_the_same_time_do_not_meet() {
    let handles: Vec<_> = (0..4)
        .map(|id| {
            thread::spawn(move || {
                let mut tools = FakeTools::new().tool("wait", |_, _| {
                    thread::sleep(Duration::from_millis(100));
                    Ok(Ok(json!(null)))
                });
                let code = format!("globalThis.id = {id}; await tools.wait({{}}); return id;");
                common::value(&common::run_tools(&code, &mut tools))
            })
        })
        .collect();
    for (id, handle) in handles.into_iter().enumerate() {
        assert_eq!(handle.join().unwrap(), json!(id));
    }
}

#[test]
fn the_engine_survives_every_stop() {
    for code in [
        "while (true) {}",
        r#"const a = []; for (;;) a.push(new Array(100000).fill("x"));"#,
        "const f = () => f(); f();",
        "throw new Error('x');",
        "await new Promise(() => {});",
    ] {
        let report = run_tight(code);
        assert_ne!(report.outcome, Outcome::Ok, "{code}");
        assert_ne!(report.outcome, Outcome::InternalError, "{code}: {report:?}");
    }
    assert_eq!(common::eval("return 7;"), json!(7));
}

#[test]
#[ignore = "run with --release"]
fn a_small_run_takes_under_50_ms() {
    common::run("return 0;"); // warm up
    let started = Instant::now();
    for _ in 0..20 {
        assert_eq!(common::run("return 1 + 1;").outcome, Outcome::Ok);
    }
    let each = started.elapsed() / 20;
    assert!(each < Duration::from_millis(50), "{each:?}");
}

#[test]
fn an_error_message_counts_as_output() {
    let limits = Limits {
        max_output_bytes: 1000,
        ..tight()
    };
    let run = |code| common::run_with(code, &limits, &mut NoTools);
    let report = run(r#"throw new Error("x".repeat(5000));"#);
    assert_eq!(report.outcome, Outcome::LimitOutput);
    assert_eq!(report.error, None);
    let report = run(r#"const e = new Error("m"); e.name = "x".repeat(5000); throw e;"#);
    assert_eq!(report.outcome, Outcome::LimitOutput);
    let report = run(r#"throw new Error("x".repeat(500));"#);
    assert_eq!(report.outcome, Outcome::ScriptError);
}
