//! Regression coverage for the spec's spike results. Every test the spec calls
//! "verified" appears here so a future change cannot silently break it.

use codexec_js::engine::testing::EchoCalls;
use codexec_js::{HostCalls, Limits, Worker};
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn worker() -> Worker {
    Worker::spawn(Arc::new(EchoCalls::default()), Limits::default()).expect("spawn")
}

fn worker_with(limits: Limits) -> Worker {
    Worker::spawn(Arc::new(EchoCalls::default()), limits).expect("spawn")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn completion_value_is_the_last_expression() {
    let w = worker();
    let out = w.eval("1+1; 'done'; 42".to_string()).await;
    assert_eq!(out.error, None);
    assert_eq!(out.value, Some(json!(42)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn declaration_only_cell_has_no_value() {
    let w = worker();
    let out = w.eval("var w1 = 1".to_string()).await;
    assert_eq!(out.error, None);
    assert_eq!(out.value, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn state_survives_across_cells() {
    let w = worker();
    let a = w.eval("var n = 41; n + 1".to_string()).await;
    assert_eq!(a.value, Some(json!(42)));
    let b = w.eval("n + 1".to_string()).await;
    assert_eq!(b.value, Some(json!(42)), "{:?}", b.error);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn top_level_let_survives_and_redeclares_cleanly() {
    let w = worker();
    assert_eq!(
        w.eval("let x = 1; x".to_string()).await.value,
        Some(json!(1))
    );
    // The rewriter turns this into `var`, so redeclaration is legal.
    let out = w.eval("let x = 2; x".to_string()).await;
    assert_eq!(out.error, None, "{:?}", out.error);
    assert_eq!(out.value, Some(json!(2)));
    assert_eq!(w.eval("x".to_string()).await.value, Some(json!(2)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn function_definitions_survive() {
    let w = worker();
    w.eval("function f(a){return a*2}; 0".to_string()).await;
    assert_eq!(w.eval("f(21)".to_string()).await.value, Some(json!(42)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn console_output_is_captured() {
    let w = worker();
    let out = w.eval("console.log('hi', {a:1}); 1".to_string()).await;
    assert_eq!(out.logs, vec!["hi {\"a\":1}".to_string()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_call_reaches_the_subprocess() {
    let w = worker();
    let out = w
        .eval(r#"sh.run("echo bridging-works").stdout.trim()"#.to_string())
        .await;
    assert_eq!(out.error, None, "{:?}", out.error);
    assert_eq!(out.value, Some(json!("bridging-works")));
    assert_eq!(out.host_calls, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn envelope_value_is_structured_not_reencoded() {
    let w = worker();
    // One JSON.parse inside the prelude must already yield an object.
    let out = w
        .eval(r#"typeof sh.run("echo x").stdout"#.to_string())
        .await;
    assert_eq!(out.value, Some(json!("string")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn obs_round_trips() {
    let w = worker();
    let out = w
        .eval(r#"JSON.stringify(obs.emit({a:1})) + "|" + obs.fetch("art_1")"#.to_string())
        .await;
    assert_eq!(out.error, None, "{:?}", out.error);
    let text = out
        .value
        .as_ref()
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    assert!(text.contains("echoed"), "{text}");
    assert!(text.contains("body of art_1"), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unknown_host_call_is_an_error_not_a_crash() {
    let w = worker();
    // The claim is that an unknown host-call surface is absent, and asking does
    // not crash the worker. `typeof` is the guard form of the question: the
    // bare comparison (`__host_call2 === undefined`) is a `ReferenceError` in
    // any conformant engine, because reading an undeclared identifier throws
    // rather than yielding `undefined`.
    let out = w
        .eval("typeof __host_call2 === 'undefined'".to_string())
        .await;
    assert_eq!(out.value, Some(json!(true)));

    // The bare reference is still a reportable error, not a crash.
    let bare = w.eval("__host_call2 === undefined".to_string()).await;
    assert!(
        bare.error.unwrap_or_default().contains("ReferenceError"),
        "the bare reference must stay an error"
    );
    assert_eq!(w.eval("1+1".to_string()).await.value, Some(json!(2)));

    // An unknown name that *does* reach the dispatch table comes back as an
    // error envelope, so JS can throw on it without touching the worker.
    let env = w
        .eval(r#"JSON.parse(__host_call("sh.nope", "null"))"#.to_string())
        .await;
    let env = env.value.expect("envelope");
    assert_eq!(env["ok"], json!(false), "{env}");
    assert!(
        env["error"]
            .as_str()
            .unwrap_or_default()
            .contains("unknown host call"),
        "{env}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn js_error_carries_its_real_message() {
    let w = worker();
    let out = w.eval("missingThing + 1".to_string()).await;
    let err = out.error.unwrap_or_default();
    assert!(err.contains("ReferenceError"), "{err}");
    assert!(err.contains("missingThing"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn busy_loop_is_interrupted() {
    let limits = Limits {
        cell_timeout: Duration::from_millis(400),
        ..Limits::default()
    };
    let w = worker_with(limits);
    let started = Instant::now();
    let out = w.eval("while (true) {}".to_string()).await;
    let err = out.error.unwrap_or_default();
    assert!(err.contains("timed out"), "{err}");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blocked_host_call_hits_the_per_call_budget_not_the_deadline_flag() {
    // A host call that never returns: only the per-call budget can end it.
    struct Slow;
    impl HostCalls for Slow {
        fn sh_run(
            &self,
            _cmd: String,
        ) -> codexec_js::futures_util_lite::BoxFuture<'static, Result<serde_json::Value, String>>
        {
            Box::pin(async {
                tokio::time::sleep(Duration::from_secs(3600)).await;
                Ok(json!("never"))
            })
        }
        fn obs_emit(
            &self,
            _v: serde_json::Value,
            _k: String,
        ) -> codexec_js::futures_util_lite::BoxFuture<'static, Result<serde_json::Value, String>>
        {
            Box::pin(async { Ok(json!(null)) })
        }
        fn obs_fetch(
            &self,
            _id: String,
        ) -> codexec_js::futures_util_lite::BoxFuture<'static, Result<String, String>> {
            Box::pin(async { Ok(String::new()) })
        }
    }

    let limits = Limits {
        cell_timeout: Duration::from_secs(30),
        host_call_timeout: Duration::from_millis(300),
        ..Limits::default()
    };
    let w = Worker::spawn(Arc::new(Slow), limits).expect("spawn");

    let started = Instant::now();
    let out = w.eval(r#"sh.run("anything")"#.to_string()).await;
    let elapsed = started.elapsed();

    // The call itself timed out (surfaced as a thrown error inside JS).
    let err = out.error.unwrap_or_default();
    assert!(err.contains("timed out"), "{err}");
    // And it took the 300ms budget, not the 30s cell budget.
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");

    // The context survives.
    let after = w.eval("1+1".to_string()).await;
    assert_eq!(after.value, Some(json!(2)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_workers_do_not_share_state() {
    let a = worker();
    let b = worker();
    a.eval("var shared = 1".to_string()).await;
    let out = b.eval("typeof shared".to_string()).await;
    assert_eq!(out.value, Some(json!("undefined")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_workers_run_concurrently() {
    let a = worker();
    let b = worker();

    // The baseline: the SAME two evals, run one after the other. Measured
    // here, on this machine, in this run — so the comparison below does not
    // depend on how fast the host is. A fixed millisecond threshold cannot
    // work: one `sh -c "sleep 0.12"` costs ~135 ms on a laptop and ~240 ms
    // on a loaded CI runner, so a hard 220 ms limit passes on the laptop and
    // fails on the runner even when the workers DID run in parallel.
    let serial_started = Instant::now();
    let sa = a
        .eval(r#"sh.run("sleep 0.12; echo a").stdout.trim()"#.to_string())
        .await;
    let sb = b
        .eval(r#"sh.run("sleep 0.12; echo b").stdout.trim()"#.to_string())
        .await;
    let serial = serial_started.elapsed();
    assert_eq!(sa.value, Some(json!("a")));
    assert_eq!(sb.value, Some(json!("b")));

    // Now the same two, in parallel.
    let started = Instant::now();
    let (ra, rb) = tokio::join!(
        a.eval(r#"sh.run("sleep 0.12; echo a").stdout.trim()"#.to_string()),
        b.eval(r#"sh.run("sleep 0.12; echo b").stdout.trim()"#.to_string()),
    );
    let parallel = started.elapsed();
    assert_eq!(ra.value, Some(json!("a")));
    assert_eq!(rb.value, Some(json!("b")));

    // The property under test is PARALLELISM, not a stopwatch reading:
    // running the two together must beat running them one after the other by
    // a clear margin. Concurrent takes about ONE call (half the serial
    // time); serialized takes TWO. The limit sits at two thirds — well
    // above the concurrent half, well below the serialized whole — so it
    // holds on any host speed while still failing hard if the workers had
    // really been serialized.
    assert!(
        parallel * 3 < serial * 2,
        "the two workers did not run concurrently: parallel {parallel:?} vs serial {serial:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn memory_limit_is_enforced() {
    let limits = Limits {
        memory_bytes: 8 * 1024 * 1024,
        cell_timeout: Duration::from_secs(10),
        ..Limits::default()
    };
    let w = worker_with(limits);
    let out = w
        .eval("var a = []; for(;;){ a.push(new Array(10000).fill(1)); }".to_string())
        .await;
    // The message must be actionable. QuickJS raises OOM as a thrown value
    // with no text, and a bare "thrown: <thrown value>" tells the model
    // nothing — it would retry the same allocation.
    let err = out.error.unwrap_or_default();
    assert!(
        err.to_lowercase().contains("memory"),
        "a heap-limit failure must name memory, got: {err}"
    );
    assert!(
        !err.contains("<thrown value>"),
        "the error must not be a placeholder, got: {err}"
    );

    // And the worker survives it.
    assert_eq!(w.eval("1+1".to_string()).await.value, Some(json!(2)));
}
/// The L1 deadline flag must be per-cell, not per-worker.
///
/// A pooled worker runs cells back to back, so cell 1's detached timer is
/// still pending when cell 2 starts. If the flag were a single bool cleared at
/// the start of each `eval`, cell 1's timer would fire mid-cell-2 and abort it.
/// This drives the exact sequence: a fast cell whose timer is allowed to fire
/// while the worker is idle, then a second cell that must run unharmed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fast_cells_expired_timer_does_not_kill_the_next_cell() {
    let limits = Limits {
        cell_timeout: Duration::from_millis(120),
        ..Limits::default()
    };
    let w = worker_with(limits);

    // Cell 1 returns at once; its timer is still pending.
    assert_eq!(w.eval("1+1".to_string()).await.value, Some(json!(2)));

    // Let that timer fire while nothing is running.
    tokio::time::sleep(Duration::from_millis(220)).await;

    // Cell 2 must start with a clean slate. Its script bounds ITSELF by wall
    // clock, so it ends well inside the budget on any machine — any abort
    // here can only have come from cell 1.
    let out = w
        .eval("var acc = 0, i = 0; var t0 = Date.now(); while (true) { acc += 1; i += 1; if (Date.now() - t0 >= 50) { break } } acc > 0".to_string())
        .await;
    assert_eq!(
        out.error, None,
        "cell 2 was aborted by a timer that belonged to cell 1: {:?}",
        out.error
    );
    assert_eq!(out.value, Some(json!(true)));
}
