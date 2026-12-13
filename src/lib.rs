//! Embedded QuickJS code-cell backend.
//!
//! One resident interpreter behind a single [`agent_base::Tool`]. See the
//! crate README for the capability surface and the threading requirement.

pub mod bridge;
pub mod engine;
pub mod errors;
pub mod pool;
pub mod rewrite;

/// A boxed, sendable future — the shape every [`bridge::HostCalls`] method
/// returns.
pub mod futures_util_lite {
    pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;
}

pub use bridge::{HostCalls, ShOutput};
pub use engine::{CellOutput, Limits, Worker};
pub use pool::Pool;

/// The JS-side shims, evaluated once per context.
pub(crate) const PRELUDE: &str = include_str!("prelude.js");

/// Crate version, for logs.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Whether this build can run the JS backend. False on FreeBSD, where
/// `rquickjs-sys` has no prebuilt bindings — the same bargain `jcode-codemode`
/// makes in `crates/jcode-codemode/Cargo.toml`.
pub fn available() -> bool {
    cfg!(not(target_os = "freebsd"))
}

/// The tool description. This is the model's ONLY teaching surface — the host
/// application's system prompt says nothing about code cells. Four things it
/// must state, plus the negative list (every one of these was verified absent
/// in a bare QuickJS context):
///
/// 1. it is JavaScript, not Python;
/// 2. the completion value is the last expression — do not write `return`;
/// 3. host calls are synchronous — do not write `await`;
/// 4. top-level `let`/`const` is rewritten to `var`.
pub const DESCRIPTION: &str = "\
Run sandboxed JavaScript in a resident session: state declared at the top level \
(variables, functions) survives across calls, and intermediate results stay out \
of the conversation. Write a program when a program is the clearer tool — the \
same computation across many files, a large file you need filtered or summarised \
rather than read line by line, reshaping JSON.

It is JAVASCRIPT, not Python. There is no Python here.

Cell semantics:
- One cell is a plain script. The value of its LAST expression statement is the \
result returned to you; you do not write `return`.
  `var a = files.length; a * 2`  → the result is `a * 2`.
- Host calls are SYNCHRONOUS. Do not write `await` — `await` has no meaning here.
- Top-level `let`/`const` is rewritten to `var` for you, so re-declaring a name \
on a later cell is legal.

Available host calls:
  sh.run(cmd)                 -> {stdout, stderr, code}   run one shell command
  obs.emit(value, kind?)      -> {inlined}|{capture_id}   record a value; large \
ones are stored and referenced
  obs.fetch(capture_id)       -> text                     read a stored body back

Language builtins (the whole surface): JSON, Math, Date, RegExp (named capture \
groups work), Array, Object, Map, Set, Promise, Symbol, BigInt, atob/btoa, \
encodeURIComponent. `console.log` is captured into the result.

NOT AVAILABLE (do not try these; they are not defined):
- no network: there is no `fetch` / `XMLHttpRequest`. Fetch through `sh.run(\"curl -s <url>\")`.
- no modules: there is no `import` and no `require`.
- no Node and no browser globals: no `process`, `Buffer`, `fs`, `document`, `window`.
- no `Intl`, no `TextEncoder`/`TextDecoder`.

Dispatch: a single file change is one `write_file`/`edit_file` call; reading a \
few named files is one `read_file` with `paths: [...]`. Prefer a cell over a \
SEQUENCE of tool calls, not over a single one — a chain of file operations \
(batch rename, multi-file transform, cross-file aggregation) is one cell.";

use agent_base::Tool;
use serde_json::{Value, json};
use std::sync::Arc;

/// The `code_cell` tool over a QuickJS backend.
pub struct JsCellTool {
    name: &'static str,
    pool: Pool,
}

impl JsCellTool {
    /// Build the tool under the default name `code_cell`.
    pub fn new(calls: Arc<dyn HostCalls>, limits: Limits) -> Self {
        Self::with_name("code_cell", calls, limits)
    }

    /// Build the tool under an explicit name (hosts that already own `code_cell`).
    pub fn with_name(name: &'static str, calls: Arc<dyn HostCalls>, limits: Limits) -> Self {
        Self {
            name,
            pool: Pool::new(calls, limits),
        }
    }

    /// Drop every resident interpreter.
    pub fn shutdown(&self) {
        self.pool.shutdown_all();
    }
}

// NOTE on the trait shape: `agent-base` 0.16.2 declares
//
//     fn name(&self) -> &'static str;
//     fn description(&self) -> &'static str;
//     fn schema(&self) -> Value;
//     async fn call(&self, args: &Value, ctx: &ToolContext) -> AgentResult<Vec<Content>>;
//
// `Content` comes from `agent_types` and is re-exported by `agent_base`.
#[async_trait::async_trait]
impl Tool for JsCellTool {
    fn name(&self) -> &'static str {
        self.name
    }

    fn description(&self) -> &'static str {
        DESCRIPTION
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["code"],
            "properties": {
                "code": {
                    "type": "string",
                    "description": "Body of a JavaScript script. The last expression statement is the result. Host calls are synchronous — no await."
                }
            }
        })
    }

    async fn call(
        &self,
        args: &Value,
        ctx: &agent_base::ToolContext,
    ) -> agent_base::AgentResult<Vec<agent_base::Content>> {
        let code = args
            .get("code")
            .and_then(|v| v.as_str())
            .ok_or_else(|| agent_base::AgentError::internal("code is required"))?
            .to_string();

        // The pool keys on the numeric id: one resident interpreter per
        // session, and a sub-agent's id never collides with the host's.
        let session_key = ctx.session_id.id.to_string();
        let worker = self
            .pool
            .worker_for(&session_key)
            .map_err(agent_base::AgentError::internal)?;

        let out = worker.eval(code).await;
        Ok(vec![agent_base::Content::text(out.render())])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn description_teaches_the_four_facts() {
        assert!(DESCRIPTION.contains("JAVASCRIPT, not Python"));
        assert!(DESCRIPTION.contains("LAST expression"));
        assert!(DESCRIPTION.contains("SYNCHRONOUS"));
        assert!(DESCRIPTION.contains("rewritten to `var`"));
    }

    #[test]
    fn description_lists_the_negative_surface() {
        for absent in ["no `import`", "no `process`", "no `Intl`", "no `fetch`"] {
            assert!(DESCRIPTION.contains(absent), "missing {absent}");
        }
    }

    #[test]
    fn schema_requires_code() {
        let tool = JsCellTool::new(
            Arc::new(crate::engine::testing::EchoCalls::default()),
            Limits::default(),
        );
        let schema = tool.schema();
        assert_eq!(schema["type"], json!("object"));
        assert_eq!(schema["required"], json!(["code"]));
        assert_eq!(schema["properties"]["code"]["type"], json!("string"));
        assert_eq!(tool.name(), "code_cell");
    }

    #[test]
    fn with_name_renames_the_tool() {
        let tool = JsCellTool::with_name(
            "js_cell",
            Arc::new(crate::engine::testing::EchoCalls::default()),
            Limits::default(),
        );
        assert_eq!(tool.name(), "js_cell");
    }

    #[test]
    fn available_except_on_freebsd() {
        assert_eq!(available(), cfg!(not(target_os = "freebsd")));
    }
}
