# Changelog

## 0.1.0

- Initial release: a resident QuickJS code-cell backend behind `agent-base::Tool`.
- Capability surface: `sh.run`, `obs.emit`, `obs.fetch`.
- Resident context: top-level `var` / `function` / `let` survive across cells.
- Three-layer timeout: interrupt handler (busy JS), per-call budget (blocked host
  call), caller timeout (whole worker).