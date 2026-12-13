//! The resident worker: one OS thread holding one QuickJS context.
//!
//! # Threading contract
//!
//! [`Worker::spawn`] and [`Worker::eval`] must be called from inside a
//! **multi-threaded** Tokio runtime. The worker thread runs no runtime of its
//! own: a host call spawns the real future onto the caller's runtime and blocks
//! the worker thread on `std::sync::mpsc::recv_timeout`. On a `current_thread`
//! runtime nothing would drive that spawned future and the call would deadlock.
//!
//! # Three timeout layers
//!
//! * **L1 — interpreter interrupt.** A detached timer sets `deadline_hit`; the
//!   QuickJS interrupt handler reads it and aborts a busy script mid-loop.
//! * **L2 — per-host-call budget.** `recv_timeout` on the bridge. It is the
//!   only layer that can end a call whose future never resolves, and the only
//!   one that leaves the context usable for the next cell.
//! * **L3 — caller-side budget.** `tokio::time::timeout` around the reply. It
//!   covers a worker that stopped answering at all.

use crate::bridge::{self, HostCalls};
use crate::errors;
use crate::rewrite::rewrite_top_level_declarations;
use rquickjs::{Context, Runtime};
use serde_json::Value;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc as tokio_mpsc;

/// Resource limits for one worker.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// QuickJS heap ceiling.
    pub memory_bytes: usize,
    /// Budget for a single cell (JS execution + its host calls).
    pub cell_timeout: Duration,
    /// Budget for a single host call.
    pub host_call_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            memory_bytes: 64 * 1024 * 1024,
            cell_timeout: Duration::from_secs(300),
            host_call_timeout: Duration::from_secs(60),
        }
    }
}

/// What one cell produced.
#[derive(Debug, Clone, Default)]
pub struct CellOutput {
    /// Completion value of the script (`None` for `undefined`).
    pub value: Option<Value>,
    /// Captured `console.*` output.
    pub logs: Vec<String>,
    /// Error text, already model-readable.
    pub error: Option<String>,
    /// Number of host calls the cell made.
    pub host_calls: usize,
    /// Wall time.
    pub elapsed: Duration,
}

impl CellOutput {
    /// Render the observation the model sees.
    pub fn render(&self) -> String {
        let mut out = String::new();
        if !self.logs.is_empty() {
            out.push_str("console:\n");
            for line in &self.logs {
                out.push_str(line);
                out.push('\n');
            }
            out.push('\n');
        }
        match (&self.error, &self.value) {
            (Some(err), _) => {
                out.push_str("error: ");
                out.push_str(err);
                out.push('\n');
            }
            (None, Some(v)) => {
                out.push_str("result:\n");
                match v {
                    Value::String(s) => out.push_str(s),
                    other => out.push_str(&serde_json::to_string_pretty(other).unwrap_or_default()),
                }
                out.push('\n');
            }
            (None, None) => out.push_str("result: undefined\n"),
        }
        out.push_str(&format!(
            "\n[{} host call{}, {:.2}s]",
            self.host_calls,
            if self.host_calls == 1 { "" } else { "s" },
            self.elapsed.as_secs_f64()
        ));
        out
    }
}

enum Cmd {
    Eval {
        seq: u64,
        code: String,
        reply: tokio::sync::oneshot::Sender<Result<Option<Value>, String>>,
    },
    Shutdown,
}

struct Shared {
    calls: Arc<dyn HostCalls>,
    outer: tokio::runtime::Handle,
    limits: Limits,
    /// Sequence number of the cell `eval` is serving. Passed to the worker
    /// thread with the command so the interrupt handler can tell "this cell's
    /// timer" from a timer that outlived its cell.
    next_seq: AtomicU64,
    /// The sequence number of the cell the interpreter is **currently running**
    /// (`0` = idle). Written by the worker thread only.
    running_seq: AtomicU64,
    /// The sequence number whose budget elapsed. Written by the L1 timer.
    fired_seq: AtomicU64,
    logs: std::sync::Mutex<Vec<String>>,
    host_calls: AtomicUsize,
}

impl Shared {
    /// True when the cell running right now has run out of budget.
    fn deadline_hit(&self) -> bool {
        let running = self.running_seq.load(Ordering::Relaxed);
        running != 0 && self.fired_seq.load(Ordering::Relaxed) == running
    }
}

fn timed_out(budget: Duration) -> String {
    if budget.as_millis() < 1000 {
        format!("cell timed out after {}ms", budget.as_millis())
    } else {
        format!("cell timed out after {}s", budget.as_secs())
    }
}

/// A resident worker. Drop it to shut it down.
pub struct Worker {
    tx: tokio_mpsc::UnboundedSender<Cmd>,
    shared: Arc<Shared>,
    limits: Limits,
}

impl Worker {
    /// Start a worker. Must be called from within a **multi-threaded** Tokio
    /// runtime — see the module docs.
    pub fn spawn(calls: Arc<dyn HostCalls>, limits: Limits) -> Result<Self, String> {
        let outer = tokio::runtime::Handle::try_current()
            .map_err(|_| "codexec-js needs a Tokio runtime".to_string())?;
        let shared = Arc::new(Shared {
            calls,
            outer,
            limits,
            next_seq: AtomicU64::new(0),
            running_seq: AtomicU64::new(0),
            fired_seq: AtomicU64::new(0),
            logs: std::sync::Mutex::new(Vec::new()),
            host_calls: AtomicUsize::new(0),
        });
        let (tx, mut rx) = tokio_mpsc::unbounded_channel::<Cmd>();

        let thread_shared = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("codexec-js-worker".into())
            .spawn(move || run_thread(thread_shared, &mut rx))
            .map_err(|e| format!("failed to spawn codexec-js worker: {e}"))?;

        Ok(Self { tx, shared, limits })
    }

    /// Run one cell. A payload of `Err` in the result means the interpreter
    /// refused the script (syntax error, thrown value, timeout, …); it does not
    /// mean the worker is gone — a dead worker reports itself through
    /// [`CellOutput::error`] too, and the caller rebuilds it.
    pub async fn eval(&self, code: String) -> CellOutput {
        let started = Instant::now();
        let calls_before = self.shared.host_calls.load(Ordering::SeqCst);
        let seq = self.shared.next_seq.fetch_add(1, Ordering::SeqCst) + 1;
        {
            let mut logs = self.shared.logs.lock().unwrap_or_else(|e| e.into_inner());
            logs.clear();
        }

        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        if self
            .tx
            .send(Cmd::Eval {
                seq,
                code,
                reply: reply_tx,
            })
            .is_err()
        {
            return CellOutput {
                error: Some("codexec-js worker is gone".into()),
                elapsed: started.elapsed(),
                ..CellOutput::default()
            };
        }

        // L1's trigger: the interrupt handler compares `fired_seq` against the
        // cell the worker is running, so a timer that outlives its own cell
        // (a fast cell, a queued cell) can never abort a later one.
        {
            let shared = Arc::clone(&self.shared);
            let budget = self.limits.cell_timeout;
            tokio::spawn(async move {
                tokio::time::sleep(budget).await;
                shared.fired_seq.store(seq, Ordering::SeqCst);
            });
        }

        // L3: the caller-side budget. Covers a worker that stopped answering
        // at all (neither L1 nor L2 could reach it).
        let result = tokio::time::timeout(self.limits.cell_timeout, reply_rx).await;

        let logs = std::mem::take(&mut *self.shared.logs.lock().unwrap_or_else(|e| e.into_inner()));
        let host_calls = self
            .shared
            .host_calls
            .load(Ordering::SeqCst)
            .saturating_sub(calls_before);

        match result {
            Ok(Ok(Ok(value))) => CellOutput {
                value,
                logs,
                error: None,
                host_calls,
                elapsed: started.elapsed(),
            },
            Ok(Ok(Err(err))) => CellOutput {
                value: None,
                logs,
                error: Some(err),
                host_calls,
                elapsed: started.elapsed(),
            },
            // The reply channel closed without a value: the thread is gone.
            Ok(Err(_)) => CellOutput {
                value: None,
                logs,
                error: Some("codexec-js worker died".into()),
                host_calls,
                elapsed: started.elapsed(),
            },
            Err(_) => CellOutput {
                value: None,
                logs,
                error: Some(timed_out(self.limits.cell_timeout)),
                host_calls,
                elapsed: started.elapsed(),
            },
        }
    }

    /// Stop the worker. The thread exits after its current cell.
    pub fn shutdown(&self) {
        let _ = self.tx.send(Cmd::Shutdown);
    }

    /// The limits this worker was built with.
    pub fn limits(&self) -> Limits {
        self.limits
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Dropping the sender also ends the worker loop, but an explicit
        // shutdown lets the thread exit even while other clones of the sender
        // exist (the pool holds one through `Arc<Worker>`).
        self.shutdown();
    }
}

fn run_thread(shared: Arc<Shared>, rx: &mut tokio_mpsc::UnboundedReceiver<Cmd>) {
    let rt = match Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            // Drain so callers get "worker died" instead of hanging.
            while let Some(cmd) = rx.blocking_recv() {
                match cmd {
                    Cmd::Eval { reply, .. } => {
                        let _ = reply.send(Err(format!("failed to create JS runtime: {e}")));
                    }
                    Cmd::Shutdown => break,
                }
            }
            return;
        }
    };
    rt.set_memory_limit(shared.limits.memory_bytes);
    rt.set_max_stack_size(1024 * 1024);
    {
        let flag = Arc::clone(&shared);
        rt.set_interrupt_handler(Some(Box::new(move || flag.deadline_hit())));
    }

    let ctx = match Context::full(&rt) {
        Ok(ctx) => ctx,
        Err(e) => {
            while let Some(cmd) = rx.blocking_recv() {
                match cmd {
                    Cmd::Eval { reply, .. } => {
                        let _ = reply.send(Err(format!("failed to create JS context: {e}")));
                    }
                    Cmd::Shutdown => break,
                }
            }
            return;
        }
    };

    if let Err(e) = ctx.with(|ctx| install_globals(&ctx, &shared)) {
        while let Some(cmd) = rx.blocking_recv() {
            match cmd {
                Cmd::Eval { reply, .. } => {
                    let _ = reply.send(Err(format!("failed to install globals: {e}")));
                }
                Cmd::Shutdown => break,
            }
        }
        return;
    }

    while let Some(cmd) = rx.blocking_recv() {
        match cmd {
            Cmd::Eval { seq, code, reply } => {
                // Mark the cell as running *before* the first instruction so
                // the interrupt handler can match it against `fired_seq`, and
                // clear it afterwards so the flag cannot leak into the next
                // cell (or into the prelude, which runs outside any cell).
                shared.running_seq.store(seq, Ordering::SeqCst);
                let out = ctx.with(|ctx| run_cell(&ctx, &shared, &code, seq));
                shared.running_seq.store(0, Ordering::SeqCst);
                let _ = reply.send(out);
            }
            Cmd::Shutdown => break,
        }
    }
}

fn run_cell(
    ctx: &rquickjs::Ctx<'_>,
    shared: &Arc<Shared>,
    code: &str,
    seq: u64,
) -> Result<Option<Value>, String> {
    use rquickjs::{CatchResultExt, Value as JsValue};

    let rewritten = rewrite_top_level_declarations(code);
    let value: JsValue = match ctx.eval::<JsValue, _>(rewritten.as_str()).catch(ctx) {
        Ok(v) => v,
        Err(e) => {
            // L1 fired: an interrupted eval. Report it as a timeout, not as a
            // generic exception — the interrupt flag is the only reliable
            // signal, and QuickJS gives the interrupted eval no JS-visible
            // error of its own.
            if shared.fired_seq.load(Ordering::Relaxed) == seq {
                return Err(timed_out(shared.limits.cell_timeout));
            }
            return Err(errors::render(&e));
        }
    };

    if value.is_undefined() {
        return Ok(None);
    }
    match ctx.json_stringify(value) {
        Ok(Some(text)) => {
            let text = text.to_string().map_err(|e| e.to_string())?;
            serde_json::from_str(&text)
                .map(Some)
                .map_err(|e| format!("could not decode completion value: {e}"))
        }
        _ => Ok(None),
    }
}

fn install_globals(ctx: &rquickjs::Ctx<'_>, shared: &Arc<Shared>) -> rquickjs::Result<()> {
    use rquickjs::Function;

    // __log
    let s = Arc::clone(shared);
    ctx.globals().set(
        "__log",
        Function::new(ctx.clone(), move |line: String| {
            s.logs.lock().unwrap_or_else(|e| e.into_inner()).push(line);
        })?,
    )?;

    // __host_call — the blocking bridge.
    let s = Arc::clone(shared);
    ctx.globals().set(
        "__host_call",
        Function::new(ctx.clone(), move |name: String, args: String| -> String {
            s.host_calls.fetch_add(1, Ordering::SeqCst);
            let (tx, rx) = mpsc::channel();
            let calls = Arc::clone(&s.calls);
            let budget = s.limits.host_call_timeout;
            let outer = s.outer.clone();
            let fut = bridge::dispatch(calls, name.clone(), args);
            outer.spawn(async move {
                let _ = tx.send(fut.await);
            });
            match rx.recv_timeout(budget) {
                Ok(result) => bridge::envelope(result),
                Err(_) => bridge::timeout_envelope(&name, budget),
            }
        })?,
    )?;

    // The JS-side shims live in prelude.js.
    ctx.eval::<(), _>(crate::PRELUDE)?;
    Ok(())
}

/// A test double for `HostCalls`: real subprocesses, echoed observations.
pub mod testing {
    use super::*;
    use crate::futures_util_lite::BoxFuture;

    #[derive(Default)]
    pub struct EchoCalls {
        pub sh_calls: std::sync::Mutex<Vec<String>>,
    }

    impl HostCalls for EchoCalls {
        fn sh_run(&self, cmd: String) -> BoxFuture<'static, Result<Value, String>> {
            self.sh_calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(cmd.clone());
            Box::pin(async move {
                let out = tokio::process::Command::new("sh")
                    .arg("-c")
                    .arg(&cmd)
                    .output()
                    .await
                    .map_err(|e| format!("spawn failed: {e}"))?;
                Ok(serde_json::json!({
                    "stdout": String::from_utf8_lossy(&out.stdout),
                    "stderr": String::from_utf8_lossy(&out.stderr),
                    "code": out.status.code().unwrap_or(-1),
                }))
            })
        }

        fn obs_emit(
            &self,
            value: Value,
            _kind: String,
        ) -> BoxFuture<'static, Result<Value, String>> {
            Box::pin(async move { Ok(serde_json::json!({ "echoed": value })) })
        }

        fn obs_fetch(&self, id: String) -> BoxFuture<'static, Result<String, String>> {
            Box::pin(async move { Ok(format!("body of {id}")) })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_shows_logs_result_and_the_call_count() {
        let out = CellOutput {
            value: Some(serde_json::json!({"a": 1})),
            logs: vec!["hi".into()],
            error: None,
            host_calls: 1,
            elapsed: Duration::from_millis(1500),
        };
        let text = out.render();
        assert!(text.starts_with("console:\nhi\n\n"), "{text}");
        assert!(text.contains("result:"), "{text}");
        assert!(text.contains("[1 host call, 1.50s]"), "{text}");
    }

    #[test]
    fn render_marks_undefined_and_pluralizes() {
        let out = CellOutput {
            value: None,
            logs: vec![],
            error: None,
            host_calls: 3,
            elapsed: Duration::from_millis(0),
        };
        let text = out.render();
        assert!(text.contains("result: undefined"), "{text}");
        assert!(text.contains("[3 host calls,"), "{text}");
    }

    #[test]
    fn render_puts_the_error_before_the_result() {
        let out = CellOutput {
            value: Some(serde_json::json!(1)),
            logs: vec![],
            error: Some("ReferenceError: nope".into()),
            host_calls: 0,
            elapsed: Duration::from_millis(0),
        };
        let text = out.render();
        assert!(text.contains("error: ReferenceError: nope"), "{text}");
        assert!(!text.contains("result:"), "{text}");
    }

    #[test]
    fn timeout_text_is_readable_at_both_scales() {
        assert!(timed_out(Duration::from_millis(400)).contains("400ms"));
        assert!(timed_out(Duration::from_secs(30)).contains("30s"));
    }

    #[test]
    fn a_string_result_is_rendered_bare() {
        let out = CellOutput {
            value: Some(serde_json::json!("plain text")),
            ..CellOutput::default()
        };
        assert!(
            out.render().contains("result:\nplain text\n"),
            "{}",
            out.render()
        );
    }
}
