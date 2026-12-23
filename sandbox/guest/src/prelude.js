// Runs once, before the script. It builds the few globals a script gets and
// removes the host functions it used to build them.
(() => {
  const sendConsole = globalThis.__host_console;
  delete globalThis.__host_console;

  // QuickJS adds this one object beyond the language. A script gets the
  // JavaScript language and its built-in objects only.
  delete globalThis.performance;

  const format = (value) => {
    if (typeof value === "string") return value;
    try {
      const text = JSON.stringify(value);
      if (text !== undefined) return text;
    } catch (_) {
      // Not JSON: a cycle or a BigInt. Fall through.
    }
    try {
      return String(value);
    } catch (_) {
      return "[unprintable]";
    }
  };

  const level = (name) => (...values) => {
    sendConsole(name, values.map(format).join(" "));
  };

  globalThis.console = {
    log: level("log"),
    info: level("info"),
    warn: level("warn"),
    error: level("error"),
    debug: level("debug"),
  };
})();
