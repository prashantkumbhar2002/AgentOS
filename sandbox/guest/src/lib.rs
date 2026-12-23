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

use bindings::{FailureKind, Guest, ScriptFailure};
use rquickjs::context::EvalOptions;
use rquickjs::convert::Coerced;
use rquickjs::{Context, Ctx, Error, Function, Object, Promise, Runtime, Value};

/// Builds `console` and the other globals of a script.
const PRELUDE: &str = include_str!("prelude.js");

/// The file name that stack traces show for the script.
const SCRIPT_NAME: &str = "script.js";

/// Lines that the wrapper puts before the first line of the script.
const WRAPPER_LINES: u32 = 1;

struct Runner;

impl Guest for Runner {
    fn run(code: String) -> Result<String, ScriptFailure> {
        let runtime = Runtime::new().map_err(internal)?;
        let context = Context::full(&runtime).map_err(internal)?;
        context.with(|ctx| {
            install_globals(&ctx).map_err(internal)?;

            // The script is the body of an async function, on its own lines,
            // so a line number in a stack trace is off by exactly one.
            let wrapped = format!("(async () => {{\n{code}\n}})()");
            let mut options = EvalOptions::default();
            options.filename = Some(SCRIPT_NAME.to_string());
            let promise: Promise = ctx
                .eval_with_options(wrapped, options)
                .map_err(|error| thrown(&ctx, error))?;

            match promise.finish::<Value>() {
                Ok(value) => to_json(&ctx, value),
                // The job queue is empty and the promise is still pending.
                Err(Error::WouldBlock) => Err(ScriptFailure {
                    name: "NeverSettled".to_string(),
                    message: "the script waits for a promise that nothing can settle".to_string(),
                    line: None,
                    column: None,
                }),
                Err(error) => Err(thrown(&ctx, error)),
            }
        })
    }
}

/// Defines the host functions, runs the prelude, and leaves only what a script may see.
fn install_globals(ctx: &Ctx<'_>) -> rquickjs::Result<()> {
    let globals = ctx.globals();
    globals.set(
        "__host_console",
        Function::new(ctx.clone(), |level: String, text: String| {
            bindings::console(&level, &text);
        })?,
    )?;
    globals.set(
        "__host_call",
        Function::new(ctx.clone(), |name: String, args: String| {
            // The prelude reads this pair: a status, then the value or the message.
            match bindings::call_tool(&name, &args) {
                Ok(value) => vec!["ok".to_string(), value],
                Err(failure) => {
                    let kind = match failure.kind {
                        FailureKind::ToolError => "tool_error",
                        FailureKind::RpcError => "rpc_error",
                        FailureKind::UnknownTool => "unknown_tool",
                    };
                    vec![kind.to_string(), failure.message]
                }
            }
        })?,
    )?;
    ctx.eval::<(), _>(PRELUDE)
}

/// The returned value as JSON text. `undefined` and a function become `null`.
fn to_json<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> Result<String, ScriptFailure> {
    match ctx.json_stringify(value) {
        Ok(Some(text)) => text.to_string().map_err(internal),
        Ok(None) => Ok("null".to_string()),
        Err(error) => {
            let cause = thrown(ctx, error);
            Err(ScriptFailure {
                name: "ResultNotJson".to_string(),
                message: format!("the returned value is not JSON data: {}", cause.message),
                line: None,
                column: None,
            })
        }
    }
}

/// Describes what the script threw.
fn thrown(ctx: &Ctx<'_>, error: Error) -> ScriptFailure {
    if !matches!(error, Error::Exception) {
        return internal(error);
    }
    let value = ctx.catch();
    let Some(object) = value.as_object().filter(|_| value.is_error()) else {
        // `throw "text"` or `throw 5`: not an error object.
        return ScriptFailure {
            name: "Error".to_string(),
            message: coerce(&value),
            line: None,
            column: None,
        };
    };
    let (line, column) = position(object);
    ScriptFailure {
        name: text_property(object, "name").unwrap_or_else(|| "Error".to_string()),
        message: text_property(object, "message").unwrap_or_default(),
        line,
        column,
    }
}

fn text_property(object: &Object<'_>, key: &str) -> Option<String> {
    let value: Value = object.get(key).ok()?;
    if value.is_undefined() || value.is_null() {
        return None;
    }
    Some(coerce(&value))
}

fn coerce(value: &Value<'_>) -> String {
    value
        .get::<Coerced<String>>()
        .map(|text| text.0)
        .unwrap_or_else(|_| "[unprintable]".to_string())
}

/// The line and column in the script: the first stack frame that lies in it.
fn position(error: &Object<'_>) -> (Option<u32>, Option<u32>) {
    let stack = text_property(error, "stack").unwrap_or_default();
    let marker = format!("{SCRIPT_NAME}:");
    for frame in stack.lines() {
        let Some(start) = frame.find(&marker) else {
            continue;
        };
        let mut numbers = frame[start + marker.len()..]
            .split(|character: char| !character.is_ascii_digit())
            .take(2)
            .map(|digits| digits.parse::<u32>().ok());
        let line = numbers.next().flatten();
        let column = numbers.next().flatten();
        if let Some(line) = line {
            return (line.checked_sub(WRAPPER_LINES), column);
        }
    }
    (None, None)
}

fn internal(error: impl std::fmt::Display) -> ScriptFailure {
    ScriptFailure {
        name: "InternalError".to_string(),
        message: error.to_string(),
        line: None,
        column: None,
    }
}
