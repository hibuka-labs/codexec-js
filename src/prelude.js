// JS-side shims. Installed once per context, on top of `__host_call`.
(() => {
  const parse = (raw) => {
    const env = JSON.parse(raw);
    if (!env.ok) throw new Error(env.error);
    return env.value;
  };

  const fmt = (v) => {
    if (typeof v === "string") return v;
    if (v instanceof Error) return `${v.name}: ${v.message}`;
    try {
      const s = JSON.stringify(v);
      return s === undefined ? String(v) : s;
    } catch (_) {
      return String(v);
    }
  };

  globalThis.console = {
    log: (...a) => __log(a.map(fmt).join(" ")),
    info: (...a) => __log(a.map(fmt).join(" ")),
    warn: (...a) => __log("[warn] " + a.map(fmt).join(" ")),
    error: (...a) => __log("[error] " + a.map(fmt).join(" ")),
    debug: (...a) => __log("[debug] " + a.map(fmt).join(" ")),
  };

  globalThis.sh = {
    run: (cmd) => parse(__host_call("sh.run", JSON.stringify(String(cmd)))),
  };

  globalThis.obs = {
    emit: (value, kind) =>
      parse(__host_call("obs.emit", JSON.stringify([value, kind === undefined ? "text" : String(kind)]))),
    fetch: (id) => parse(__host_call("obs.fetch", JSON.stringify(String(id)))),
  };
})();