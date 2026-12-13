//! The host-call seam and the blocking bridge that carries it.
//!
//! The worker thread runs no Tokio runtime. A host call therefore:
//!
//! 1. spawns the real future onto the **caller's** runtime (`outer`),
//! 2. blocks the worker thread on `std::sync::mpsc::recv_timeout`.
//!
//! The caller's runtime must be multi-threaded: with `current_thread` nothing
//! would drive the spawned future and the call would deadlock.
//!
//! The envelope handed back to JS embeds the **structured** value. Encoding it
//! to a string first would force a second `JSON.parse` in the cell
//! (`JSON.parse(JSON.parse(...).value).stdout`), which is the double-encoding
//! trap.

use crate::futures_util_lite::BoxFuture;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

/// One shell result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShOutput {
    pub stdout: String,
    pub stderr: String,
    pub code: i32,
}

/// The host application's capabilities. `codexec-js` never touches the filesystem,
/// the network, or an approval gate itself — every effect crosses this trait,
/// on the host's own runtime, under the host's own policy.
pub trait HostCalls: Send + Sync + 'static {
    fn sh_run(&self, cmd: String) -> BoxFuture<'static, Result<Value, String>>;
    fn obs_emit(&self, value: Value, kind: String) -> BoxFuture<'static, Result<Value, String>>;
    fn obs_fetch(&self, id: String) -> BoxFuture<'static, Result<String, String>>;
}

/// Route one named call to the matching [`HostCalls`] method.
pub fn dispatch(
    calls: Arc<dyn HostCalls>,
    name: String,
    args: String,
) -> BoxFuture<'static, Result<Value, String>> {
    let parsed: Value = match serde_json::from_str(&args) {
        Ok(v) => v,
        Err(e) => {
            return Box::pin(async move { Err(format!("arguments are not JSON: {e}")) });
        }
    };
    match name.as_str() {
        "sh.run" => {
            let cmd = match parsed.as_str() {
                Some(s) => s.to_string(),
                None => {
                    return Box::pin(
                        async move { Err("sh.run(cmd) expects one string argument".to_string()) },
                    );
                }
            };
            Box::pin(async move { calls.sh_run(cmd).await })
        }
        "obs.emit" => {
            let value = parsed
                .as_array()
                .and_then(|a| a.first())
                .cloned()
                .unwrap_or(Value::Null);
            let kind = parsed
                .as_array()
                .and_then(|a| a.get(1))
                .and_then(|v| v.as_str())
                .unwrap_or("text")
                .to_string();
            Box::pin(async move { calls.obs_emit(value, kind).await })
        }
        "obs.fetch" => {
            let id = match parsed.as_str() {
                Some(s) => s.to_string(),
                None => {
                    return Box::pin(
                        async move { Err("obs.fetch(id) expects one string argument".to_string()) },
                    );
                }
            };
            Box::pin(async move {
                calls.obs_fetch(id).await.map(Value::String)
            })
        }
        other => {
            let other = other.to_string();
            Box::pin(async move { Err(format!("unknown host call '{other}'")) })
        }
    }
}

/// Encode a dispatch outcome as the JS-visible envelope.
///
/// `value` goes in **structured** — see the module doc.
pub fn envelope(result: Result<Value, String>) -> String {
    match result {
        Ok(value) => serde_json::json!({ "ok": true, "value": value }).to_string(),
        Err(error) => serde_json::json!({ "ok": false, "error": error }).to_string(),
    }
}

/// Encode the timeout case.
pub fn timeout_envelope(name: &str, budget: Duration) -> String {
    serde_json::json!({
        "ok": false,
        "error": format!("host call '{name}' timed out after {}ms", budget.as_millis()),
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::testing::EchoCalls;

    #[test]
    fn envelope_keeps_the_value_structured() {
        // The JS side does exactly one `JSON.parse`; a pre-encoded value would
        // come out as a string there instead of an object.
        let raw = envelope(Ok(serde_json::json!({ "stdout": "x", "code": 0 })));
        let back: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(back["ok"], serde_json::json!(true));
        assert!(back["value"].is_object(), "{raw}");
        assert_eq!(back["value"]["stdout"], serde_json::json!("x"));
    }

    #[test]
    fn envelope_marks_failures() {
        let back: Value = serde_json::from_str(&envelope(Err("nope".into()))).unwrap();
        assert_eq!(back["ok"], serde_json::json!(false));
        assert_eq!(back["error"], serde_json::json!("nope"));
    }

    #[test]
    fn timeout_envelope_names_the_call_and_the_budget() {
        let text = timeout_envelope("sh.run", Duration::from_millis(300));
        assert!(text.contains("sh.run"), "{text}");
        assert!(text.contains("300ms"), "{text}");
    }

    fn block(fut: BoxFuture<'static, Result<Value, String>>) -> Result<Value, String> {
        tokio::runtime::Runtime::new().unwrap().block_on(fut)
    }

    #[test]
    fn dispatch_rejects_bad_arguments_without_touching_the_host() {
        let calls = Arc::new(EchoCalls::default());
        let out = block(dispatch(calls, "sh.run".into(), "not json".into()));
        assert!(out.unwrap_err().contains("not JSON"));
    }

    #[test]
    fn dispatch_rejects_an_unknown_name() {
        let calls = Arc::new(EchoCalls::default());
        let out = block(dispatch(calls, "sh.nope".into(), "null".into()));
        assert!(out.unwrap_err().contains("unknown host call"));
    }
}