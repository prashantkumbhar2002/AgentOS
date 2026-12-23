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

  // ---- Tools ----

  const hostCall = globalThis.__host_call;
  delete globalThis.__host_call;

  class ToolError extends Error {
    constructor(tool, kind, message) {
      super(message);
      this.name = "ToolError";
      this.tool = tool;
      this.kind = kind;
    }
  }

  // JSON parsers on the way to the tool refuse text nested deeper than 128.
  const MAX_DEPTH = 100;

  // Arguments are plain JSON data. JSON.stringify would drop or change what
  // is not (a function, undefined, NaN, a Date), so each such value is refused.
  const checkJson = (value, where, parents) => {
    if (value === null) return;
    switch (typeof value) {
      case "string":
      case "boolean":
        return;
      case "number":
        if (Number.isFinite(value)) return;
        throw new TypeError(`${where} is not a finite number`);
      case "object":
        break;
      default:
        throw new TypeError(`${where} is a ${typeof value}, which is not JSON data`);
    }
    if (parents.length >= MAX_DEPTH) {
      throw new TypeError("the arguments are nested too deep");
    }
    if (parents.includes(value)) {
      throw new TypeError(`${where} contains itself`);
    }
    const inside = [...parents, value];
    if (Array.isArray(value)) {
      value.forEach((item, index) => checkJson(item, `${where}[${index}]`, inside));
      return;
    }
    const prototype = Object.getPrototypeOf(value);
    if (prototype !== Object.prototype && prototype !== null) {
      throw new TypeError(`${where} is not a plain object`);
    }
    for (const key of Object.keys(value)) {
      checkJson(value[key], `${where}.${key}`, inside);
    }
  };

  const callTool = async (name, args = {}) => {
    if (args === null || typeof args !== "object" || Array.isArray(args)) {
      throw new TypeError(`the arguments of tool "${name}" must be an object`);
    }
    checkJson(args, "arguments", []);
    const [status, payload] = hostCall(name, JSON.stringify(args));
    if (status === "ok") return JSON.parse(payload);
    throw new ToolError(name, status, payload);
  };

  // Every string key is a tool. The host decides which names exist.
  // `then` is left out, so that `await tools` does not treat it as a promise.
  globalThis.tools = new Proxy(Object.freeze({}), {
    get: (_, key) =>
      typeof key !== "string" || key === "then" ? undefined : (args) => callTool(key, args),
    set: () => false,
    defineProperty: () => false,
    deleteProperty: () => false,
  });
  globalThis.ToolError = ToolError;
})();
