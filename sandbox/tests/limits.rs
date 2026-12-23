//! What a script cannot reach, and what stops it.

mod common;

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
