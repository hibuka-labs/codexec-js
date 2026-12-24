//! The tool face as a host application actually meets it: through
//! `agent_base::Tool`, not through `Worker` directly. The engine tests prove
//! the interpreter; these prove the seam.

use agent_base::Tool;
use codexec_js::engine::testing::EchoCalls;
use codexec_js::{JsCellTool, Limits};
use serde_json::json;
use std::sync::Arc;

/// The host-side constructor: the same one a REPL uses to drive a tool through
/// the engine's own path. `ToolContext`'s fields are not all public, so a
/// literal struct expression is not available to an outside crate.
fn ctx(session: u64) -> agent_base::ToolContext {
    agent_base::ToolContext::new(
        agent_base::SessionId::new(session),
        None,
        None,
        tokio_util::sync::CancellationToken::new(),
    )
}

fn tool() -> JsCellTool {
    JsCellTool::new(Arc::new(EchoCalls::default()), Limits::default())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_tool_is_named_cell_and_describes_itself() {
    let t = tool();
    // The wire name is `Cell`, not `code_cell`: the PascalCase wave renamed
    // every tool of the four-organ face (Read / Edit / Shell / Cell), and
    // agent-works' own `TOOL_NAME` says the same. A stale expectation here
    // reads as "the product renamed the tool back" — it did not.
    assert_eq!(t.name(), "Cell");
    // The description is the whole teaching surface; the negative list is what
    // keeps a model from reaching for fetch/require/process.
    let d = t.description();
    for must in ["JavaScript", "fetch", "require", "process"] {
        assert!(d.contains(must), "description must cover {must}");
    }
    assert_eq!(t.schema()["required"], json!(["code"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_call_returns_the_rendered_observation() {
    let t = tool();
    let out = t
        .call(&json!({ "code": "1+1" }), &ctx(1))
        .await
        .expect("call");
    let text = out
        .iter()
        .filter_map(|c| match c {
            agent_base::Content::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");
    assert!(
        text.contains("2"),
        "expected the completion value, got: {text}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn state_survives_across_tool_calls_in_one_session() {
    let t = tool();
    let c = ctx(7);
    t.call(&json!({ "code": "var kept = 41" }), &c)
        .await
        .expect("first");
    let out = t
        .call(&json!({ "code": "kept + 1" }), &c)
        .await
        .expect("second");
    let text = out
        .iter()
        .filter_map(|c| match c {
            agent_base::Content::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");
    assert!(text.contains("42"), "state did not survive: {text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn different_sessions_do_not_share_state() {
    let t = tool();
    t.call(&json!({ "code": "var secret = 1" }), &ctx(100))
        .await
        .expect("first");
    let out = t
        .call(&json!({ "code": "typeof secret" }), &ctx(200))
        .await
        .expect("second");
    let text = out
        .iter()
        .filter_map(|c| match c {
            agent_base::Content::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");
    assert!(text.contains("undefined"), "sessions leaked: {text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_missing_code_argument_is_a_caller_error_not_a_panic() {
    let t = tool();
    let err = t.call(&json!({}), &ctx(1)).await;
    assert!(err.is_err(), "missing `code` must fail the call");
}
