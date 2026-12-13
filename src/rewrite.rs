//! Top-level `let`/`const` → `var` rewriting.
//!
//! A resident QuickJS context keeps top-level `let` in its global lexical
//! environment, so a second cell that declares the same name throws
//! `SyntaxError: redeclaration of 'x'`. Models write `let` instinctively on
//! every cell. Rewriting **depth-0** declarations to `var` makes redeclaration
//! legal and keeps the binding on `globalThis`, which is what persistence
//! needs. Nested declarations keep their original semantics.

pub fn rewrite_top_level_declarations(code: &str) -> String {
    let bytes = code.as_bytes();
    let mut out = String::with_capacity(code.len());
    let mut depth: i32 = 0;
    let mut i = 0usize;
    // The last non-whitespace, non-comment byte we emitted, used to tell a
    // regex literal from a division operator.
    let mut prev_sig: Option<u8> = None;

    while i < bytes.len() {
        let b = bytes[i];

        // ---- strings and template literals: copy verbatim ----
        if b == b'"' || b == b'\'' || b == b'`' {
            let quote = b;
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                // A template literal may nest `${ … }`; delimiter counting is
                // enough here because the substitution is balanced by JS.
                i += 1;
            }
            out.push_str(&code[start..i.min(bytes.len())]);
            prev_sig = Some(quote);
            continue;
        }

        // ---- comments: copy verbatim ----
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            let start = i;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            out.push_str(&code[start..i]);
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            let start = i;
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            out.push_str(&code[start..i]);
            continue;
        }

        // ---- regex literal vs division ----
        if b == b'/' {
            let is_regex = match prev_sig {
                // After these, `/` starts a regex.
                None => true,
                Some(p) => !(p.is_ascii_alphanumeric() || p == b'_' || p == b')' || p == b']'),
            };
            if is_regex {
                let start = i;
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == b'/' {
                        i += 1;
                        break;
                    }
                    // A newline ends a malformed regex; bail out rather than run on.
                    if bytes[i] == b'\n' {
                        break;
                    }
                    i += 1;
                }
                // Trailing flags
                while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                    i += 1;
                }
                out.push_str(&code[start..i.min(bytes.len())]);
                prev_sig = Some(b'/');
                continue;
            }
        }

        // ---- brace depth ----
        if b == b'{' {
            depth += 1;
            out.push('{');
            prev_sig = Some(b'{');
            i += 1;
            continue;
        }
        if b == b'}' {
            depth -= 1;
            out.push('}');
            prev_sig = Some(b'}');
            i += 1;
            continue;
        }

        // ---- top-level `let` / `const` ----
        if depth == 0
            && (b == b'l' || b == b'c')
            && starts_keyword(bytes, i, b"let")
                .or_else(|| starts_keyword(bytes, i, b"const"))
                .is_some()
        {
            let kw: (&[u8], &str) = if starts_keyword(bytes, i, b"let").is_some() {
                (b"let", "var")
            } else {
                (b"const", "var")
            };
            // Only when the keyword is a standalone token (not `obj.let` and
            // not `letx`).
            let before_ok = match i.checked_sub(1).and_then(|j| bytes.get(j)) {
                None => true,
                Some(&c) => !(c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c == b'.'),
            };
            // A `let` in a `for` / `for-in` / `for-of` head is NOT a candidate.
            // Rewriting it to `var` silently breaks per-iteration binding:
            //
            //     var fns = []; for (let i = 0; i < 3; i++) fns.push(() => i);
            //     // let -> [0, 1, 2]      var -> [3, 3, 3]
            //
            // Every closure would share one variable. The loop head's
            // redeclaration risk is nil anyway, so leaving it alone costs
            // nothing.
            let in_loop_head = before_ok && is_loop_head(bytes, i);
            if before_ok && !in_loop_head {
                out.push_str(kw.1);
                i += kw.0.len();
                prev_sig = Some(b'r');
                continue;
            }
        }

        if !b.is_ascii_whitespace() {
            prev_sig = Some(b);
        }
        out.push(b as char);
        i += 1;
    }

    out
}

/// `Some(kw)` when `bytes[i..]` starts with `kw` and the keyword ends on a
/// token boundary.
fn starts_keyword(bytes: &[u8], i: usize, kw: &[u8]) -> Option<()> {
    if bytes.len() < i + kw.len() {
        return None;
    }
    if &bytes[i..i + kw.len()] != kw {
        return None;
    }
    match bytes.get(i + kw.len()) {
        None => Some(()),
        Some(&c) => {
            if c.is_ascii_alphanumeric() || c == b'_' || c == b'$' {
                None
            } else {
                Some(())
            }
        }
    }
}

/// Whether a declaration at `i` sits inside a `for` / `for-in` / `for-of`
/// head rather than in ordinary statement position.
///
/// The test is "is the nearest unbalanced `(` preceded by `for`": a loop head
/// is the only place a depth-0 `(` is opened by a keyword rather than by an
/// expression. `while` and `if` also open a paren, but a `let` inside those
/// binds to the loop body's block, which is a real block and stays as-is.
fn is_loop_head(bytes: &[u8], i: usize) -> bool {
    let mut open = 0usize;
    let mut j = i;
    while j > 0 {
        j -= 1;
        match bytes[j] {
            b')' => open += 1,
            b'(' => {
                if open == 0 {
                    // The nearest unmatched `(`. Look at what precedes it.
                    let mut k = j;
                    while k > 0 && bytes[k - 1].is_ascii_whitespace() {
                        k -= 1;
                    }
                    // Skip back over the keyword.
                    let end = k;
                    let mut start = end;
                    while start > 0 && (bytes[start - 1].is_ascii_alphabetic()) {
                        start -= 1;
                    }
                    let word = &bytes[start..end];
                    return word == b"for";
                }
                open -= 1;
            }
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_top_level_let_and_const() {
        assert_eq!(rewrite_top_level_declarations("let a = 1"), "var a = 1");
        assert_eq!(rewrite_top_level_declarations("const b = 2"), "var b = 2");
    }

    #[test]
    fn leaves_nested_declarations_alone() {
        let src = "function f() { let inner = 1; return inner; }";
        assert_eq!(rewrite_top_level_declarations(src), src);
    }

    #[test]
    fn leaves_block_scoped_declarations_alone() {
        let src = "if (true) { let scoped = 1; }";
        assert_eq!(rewrite_top_level_declarations(src), src);
    }

    #[test]
    fn does_not_touch_strings() {
        let src = r#"var s = "let a = 1""#;
        assert_eq!(rewrite_top_level_declarations(src), src);
    }

    #[test]
    fn does_not_touch_template_literals() {
        let src = "var s = `let a = 1`";
        assert_eq!(rewrite_top_level_declarations(src), src);
    }

    #[test]
    fn does_not_touch_template_substitutions() {
        let src = "var s = `x ${ (function(){ let y = 1; return y; })() } z`";
        assert_eq!(rewrite_top_level_declarations(src), src);
    }

    #[test]
    fn does_not_touch_line_comments() {
        let src = "// let a = 1\nvar b = 2";
        assert_eq!(rewrite_top_level_declarations(src), src);
    }

    #[test]
    fn does_not_touch_block_comments() {
        let src = "/* let a = 1 */\nvar b = 2";
        assert_eq!(rewrite_top_level_declarations(src), src);
    }

    #[test]
    fn does_not_touch_regex_literals() {
        // `/let a = 1/` is a regex, not a declaration.
        let src = r#"var re = /let a = 1/;"#;
        assert_eq!(rewrite_top_level_declarations(src), src);
    }

    #[test]
    fn distinguishes_regex_from_division() {
        // After an identifier, `/` is division; the second line is a real
        // top-level declaration and must be rewritten.
        let src = "var q = 10 / 2;\nlet r = q";
        assert_eq!(
            rewrite_top_level_declarations(src),
            "var q = 10 / 2;\nvar r = q"
        );
    }

    #[test]
    fn rewrites_after_a_closing_brace() {
        let src = "function f() {}\nlet a = 1";
        assert_eq!(
            rewrite_top_level_declarations(src),
            "function f() {}\nvar a = 1"
        );
    }

    #[test]
    fn keeps_declarator_list_intact() {
        assert_eq!(
            rewrite_top_level_declarations("let a = 1, b = 2"),
            "var a = 1, b = 2"
        );
    }

    #[test]
    fn does_not_rewrite_a_member_named_let() {
        let src = "obj.let = 1";
        assert_eq!(rewrite_top_level_declarations(src), src);
    }

    /// Rewriting a `for` head's `let` to `var` breaks per-iteration binding:
    /// every closure ends up sharing one variable. The loop head's
    /// redeclaration risk is nil, so leaving it alone costs nothing.
    #[test]
    fn leaves_for_head_let_alone() {
        let src = "for (let i = 0; i < 3; i++) { fns.push(() => i); }";
        assert_eq!(
            rewrite_top_level_declarations(src),
            src,
            "a for-head `let` must keep its per-iteration binding"
        );
    }

    #[test]
    fn leaves_for_of_head_const_alone() {
        let src = "for (const row of rows) { out.push(() => row); }";
        assert_eq!(rewrite_top_level_declarations(src), src);
    }

    /// The head exemption must not leak past the loop: a `let` after the loop
    /// body still gets rewritten, or the resident context would throw
    /// `SyntaxError: redeclaration` on the model's second cell.
    #[test]
    fn still_rewrites_after_a_for_loop() {
        let src = "for (let i = 0; i < 3; i++) {}\nlet total = 3";
        assert_eq!(
            rewrite_top_level_declarations(src),
            "for (let i = 0; i < 3; i++) {}\nvar total = 3"
        );
    }

    /// A `let` that merely follows a `(` opened by an expression is not a loop
    /// head and must still be rewritten.
    #[test]
    fn does_not_mistake_a_call_paren_for_a_loop_head() {
        let src = "foo(let_a = 1);\nlet b = 2";
        assert_eq!(
            rewrite_top_level_declarations(src),
            "foo(let_a = 1);\nvar b = 2"
        );
    }
}
