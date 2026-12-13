//! The rewriter's real contract is a JS-level one: after rewriting, behavior
//! must be unchanged. A string comparison cannot show that, so these tests run
//! the rewritten source through QuickJS and compare the result.

use codexec_js::rewrite::rewrite_top_level_declarations;

fn eval(src: &str) -> String {
    let rt = rquickjs::Runtime::new().unwrap();
    let ctx = rquickjs::Context::full(&rt).unwrap();
    ctx.with(|ctx| {
        match ctx.eval::<String, _>(rewrite_top_level_declarations(src)) {
            Ok(v) => v,
            Err(_) => {
                // Fall back to stringifying whatever came out.
                let rt2 = rquickjs::Runtime::new().unwrap();
                let c2 = rquickjs::Context::full(&rt2).unwrap();
                c2.with(|c| {
                    let code = format!(
                        "String((() => {{ {} }})())",
                        rewrite_top_level_declarations(src)
                    );
                    c.eval::<String, _>(code)
                        .unwrap_or_else(|e| format!("ERROR: {e}"))
                })
            }
        }
    })
}

/// The bug the byte scanner nearly shipped: rewriting a `for` head's `let` to
/// `var` makes every closure share one binding.
#[test]
fn for_head_closures_keep_per_iteration_binding() {
    let src = r#"
        var fns = [];
        for (let i = 0; i < 3; i++) { fns.push(() => i); }
        fns.map(f => f()).join(",")
    "#;
    assert_eq!(eval(src), "0,1,2", "var would have given 3,3,3");
}

#[test]
fn for_of_head_closures_keep_per_iteration_binding() {
    let src = r#"
        var fns = [];
        for (const row of ["a", "b"]) { fns.push(() => row); }
        fns.map(f => f()).join(",")
    "#;
    assert_eq!(eval(src), "a,b");
}

/// A top-level `let` still has to be rewritten. Proof: run two cells against
/// one resident context; the second redeclaration is a SyntaxError unless the
/// rewriter turned it into `var`.
#[test]
fn rewritten_top_level_let_redeclares_cleanly_in_a_resident_context() {
    let rt = rquickjs::Runtime::new().unwrap();
    let ctx = rquickjs::Context::full(&rt).unwrap();

    let first = rewrite_top_level_declarations("let x = 1; x");
    let second = rewrite_top_level_declarations("let x = 2; x");

    ctx.with(|ctx| {
        let a: i32 = ctx.eval(first.as_str()).expect("first cell");
        assert_eq!(a, 1);
        let b: i32 = ctx
            .eval::<i32, _>(second.as_str())
            .expect("second cell must redeclare cleanly");
        assert_eq!(b, 2);
    });
}

/// And the un-rewritten form really does throw, so the test above proves
/// something rather than passing vacuously.
#[test]
fn unrewritten_top_level_let_redeclaration_really_throws() {
    let rt = rquickjs::Runtime::new().unwrap();
    let ctx = rquickjs::Context::full(&rt).unwrap();
    ctx.with(|ctx| {
        ctx.eval::<(), _>("let x = 1").unwrap();
        let err = ctx.eval::<(), _>("let x = 2").unwrap_err();
        assert!(
            format!("{err}").contains("Exception")
                || format!("{err}").to_lowercase().contains("error"),
            "expected a redeclaration failure, got: {err}"
        );
    });
}
