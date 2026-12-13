# codexec-js

An embedded QuickJS code-cell backend: one resident JavaScript interpreter behind
a single `agent-base::Tool`.

## What it is for

A fallback code road for machines without a Python 3 interpreter. It is **not** a
replacement for a full interpreter: the sandbox has no filesystem, no network, no
module system, and no Node/browser APIs. What it does have is the ECMAScript
standard library (`JSON`, `Math`, `RegExp`, `Map`, `Set`, …) plus three host calls.

## Capability surface

| Global | Returns |
|--------|---------|
| `sh.run(cmd)` | `{stdout, stderr, code}` |
| `obs.emit(value, kind?)` | `{inlined: true}` or `{capture_id, bytes, summary}` |
| `obs.fetch(capture_id)` | the stored text |

Everything else comes from `HostCalls`, implemented by the host application.

## Cell semantics

- One resident `Context` per worker; top-level `var` / `function` / `let` survive
  across cells (top-level `let`/`const` is rewritten to `var` first, because
  redeclaring a `let` throws).
- A cell is a **global** script. Its completion value — the value of the last
  expression statement — is the observation. Do not write `return`.
- Host calls are **synchronous**. Do not write `await`.

## Threading requirement

**The host Tokio runtime must be multi-threaded.** The worker thread blocks inside
a host call while the real work runs on the caller's runtime; with a
`current_thread` runtime nothing would drive that work and the call would deadlock.

## License

MIT OR Apache-2.0.