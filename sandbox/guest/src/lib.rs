//! The guest of the code mode sandbox.
//!
//! It holds the QuickJS engine. The host calls `run` once per instance with
//! the body of an async function, and gets the settled value back as JSON text.
#![deny(unsafe_code)]

#[allow(unsafe_code)]
mod bindings {
    wit_bindgen::generate!({ world: "script-runner", path: "../wit" });
    use super::Runner;
    export!(Runner with_types_in self);
}

use bindings::{Guest, ScriptFailure};
use rquickjs::{Context, Ctx, Promise, Runtime, Value};

struct Runner;

impl Guest for Runner {
    fn run(code: String) -> Result<String, ScriptFailure> {
        let runtime = Runtime::new().map_err(internal)?;
        let context = Context::full(&runtime).map_err(internal)?;
        let wrapped = format!("(async () => {{\n{code}\n}})()");
        context.with(|ctx| {
            let promise: Promise = ctx.eval(wrapped).map_err(internal)?;
            let value: Value = promise.finish().map_err(internal)?;
            to_json(&ctx, value)
        })
    }
}

fn to_json<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> Result<String, ScriptFailure> {
    if value.is_undefined() {
        return Ok("null".to_string());
    }
    match ctx.json_stringify(value).map_err(internal)? {
        Some(text) => text.to_string().map_err(internal),
        None => Ok("null".to_string()),
    }
}

fn internal(error: impl std::fmt::Display) -> ScriptFailure {
    ScriptFailure {
        name: "Error".to_string(),
        message: error.to_string(),
        line: None,
        column: None,
    }
}
