// SOLO: where a picked element comes from in the page's source, read from what
// the frameworks leave on DOM nodes in development mode. Spliced into pick.js
// (and loaded on its own by the tests); it only reads, and gives up quietly
// when a page has none of it (production builds are never guessed at).
const soloPickSource = (() => {
  const TIMEOUT_MS = 800;
  const MAX_FIBERS = 40;

  const isLibrary = (file) =>
    !file ||
    /(^|[\\/])node_modules[\\/]/.test(file) ||
    /[\\/]@(vite|react-refresh)[\\/]/.test(file) ||
    /\/@vite\/|\/@react-refresh|react[-_]jsx[-_]dev[-_]runtime|\/\.vite\/deps\//.test(file);

  const clean = (source) => {
    if (!source || typeof source.file !== "string" || !source.file || source.file.length > 600) {
      return null;
    }
    if (isLibrary(source.file)) return null;
    const result = { file: source.file };
    if (Number.isInteger(source.line) && source.line > 0) result.line = source.line;
    if (Number.isInteger(source.column) && source.column > 0) result.column = source.column;
    if (typeof source.component === "string" && source.component) {
      result.component = source.component.slice(0, 120);
    }
    return result;
  };

  const baseName = (file) => file.replace(/[?#].*$/, "").split(/[\\/]/).pop() || "";

  const nameOfType = (type) => {
    if (!type) return "";
    if (typeof type === "function") return type.displayName || type.name || "";
    if (typeof type === "object") {
      return (
        type.displayName ||
        (type.render && nameOfType(type.render)) ||
        (type.type && nameOfType(type.type)) ||
        ""
      );
    }
    return "";
  };

  const FUNCTION_LIKE_TAGS = [0, 1, 11, 14, 15];

  const fiberName = (fiber) => {
    const owner = fiber._debugOwner;
    if (owner) {
      const name = owner.type ? nameOfType(owner.type) : owner.name;
      if (typeof name === "string" && name) return name;
    }
    for (let up = fiber, steps = 0; up && steps < MAX_FIBERS; up = up.return, steps++) {
      if (FUNCTION_LIKE_TAGS.includes(up.tag)) {
        const name = nameOfType(up.type);
        if (name) return name;
      }
    }
    return "";
  };

  const fiberOf = (element) => {
    for (const key of Object.keys(element)) {
      if (key.startsWith("__reactFiber$") || key.startsWith("__reactInternalInstance$")) {
        return element[key];
      }
    }
    return null;
  };

  // "Error\n    at f (http://host/src/A.tsx?t=1:24:7)" -> the first frame of the
  // page's own code.
  const frameOfStack = (stack) => {
    if (typeof stack !== "string") return null;
    for (const text of stack.split("\n")) {
      const match = /(https?:\/\/[^\s()]+?|file:\/\/[^\s()]+?):(\d+):(\d+)\)?\s*$/.exec(text);
      if (!match) continue;
      if (isLibrary(match[1])) continue;
      return { url: match[1], line: Number(match[2]), column: Number(match[3]) };
    }
    return null;
  };

  const VLQ = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

  // The original position of 1-based `line`:`column` of a generated file, from
  // a version 3 source map.
  const originalPosition = (map, line, column) => {
    if (!map || !Array.isArray(map.sources) || typeof map.mappings !== "string") return null;
    const lines = map.mappings.split(";");
    if (line < 1 || line > lines.length) return null;
    let source = 0;
    let sourceLine = 0;
    let sourceColumn = 0;
    let found = null;
    for (let index = 0; index < line; index++) {
      let generatedColumn = 0;
      if (!lines[index]) continue;
      for (const segment of lines[index].split(",")) {
        const values = [];
        let value = 0;
        let shift = 0;
        for (const character of segment) {
          const digit = VLQ.indexOf(character);
          if (digit < 0) return null;
          value += (digit & 31) << shift;
          if (digit & 32) {
            shift += 5;
          } else {
            values.push(value & 1 ? -(value >> 1) : value >> 1);
            value = 0;
            shift = 0;
          }
        }
        if (!values.length) continue;
        generatedColumn += values[0];
        if (values.length < 4) continue;
        source += values[1];
        sourceLine += values[2];
        sourceColumn += values[3];
        if (index === line - 1 && generatedColumn <= column - 1) {
          found = { source, line: sourceLine + 1, column: sourceColumn + 1 };
        }
      }
    }
    if (!found || !map.sources[found.source]) return null;
    return { file: map.sources[found.source], line: found.line, column: found.column };
  };

  const withTimeout = (promise, label) =>
    Promise.race([
      promise,
      new Promise((_, reject) => setTimeout(() => reject(new Error(label)), TIMEOUT_MS)),
    ]);

  const decodeInline = (uri, env) => {
    const comma = uri.indexOf(",");
    if (comma < 0) return null;
    const head = uri.slice(0, comma);
    const body = uri.slice(comma + 1);
    const text = /;base64$/.test(head)
      ? new TextDecoder().decode(Uint8Array.from(env.atob(body), (c) => c.charCodeAt(0)))
      : decodeURIComponent(body);
    return JSON.parse(text);
  };

  const sourceMapOf = async (url, env) => {
    const cache = env.cache;
    if (cache.has(url)) return cache.get(url);
    const task = (async () => {
      const response = await withTimeout(env.fetch(url), "fetch");
      if (!response.ok) return null;
      const text = await response.text();
      const matches = text.match(/\/\/[#@]\s*sourceMappingURL=([^\s]+)\s*$/m);
      if (!matches) return null;
      const reference = matches[1];
      if (reference.startsWith("data:")) return decodeInline(reference, env);
      const mapUrl = new URL(reference, url).href;
      const mapResponse = await withTimeout(env.fetch(mapUrl), "fetch map");
      return mapResponse.ok ? await mapResponse.json() : null;
    })().catch(() => null);
    if (cache.size >= 50) cache.clear();
    cache.set(url, task);
    return task;
  };

  // A location in a served module -> the file and line it was compiled from.
  // A dev server serves a module at its project path, so that is the file name
  // when the map points into the same file.
  const mapped = async (frame, env) => {
    const map = await sourceMapOf(frame.url, env);
    const original = originalPosition(map, frame.line, frame.column);
    if (!original) return null;
    const served = frame.url.replace(/[?#].*$/, "");
    let pathname = served;
    try {
      pathname = decodeURIComponent(new URL(served).pathname);
    } catch (_) {}
    const sameFile = baseName(original.file) === baseName(pathname);
    return { file: sameFile ? pathname : original.file, line: original.line, column: original.column };
  };

  const fromReact = async (element, env) => {
    const start = fiberOf(element);
    if (!start) return null;
    let fiber = start;
    for (let steps = 0; fiber && steps < MAX_FIBERS; steps++, fiber = fiber.return) {
      const debug = fiber._debugSource;
      if (debug && typeof debug.fileName === "string") {
        const source = clean({
          file: debug.fileName,
          line: debug.lineNumber,
          column: debug.columnNumber,
          component: fiberName(fiber),
        });
        if (source) return source;
        continue;
      }
      const frame = frameOfStack(fiber._debugStack && fiber._debugStack.stack);
      if (frame) {
        const position = await mapped(frame, env);
        const source = position && clean({ ...position, component: fiberName(fiber) });
        if (source) return source;
      }
    }
    return null;
  };

  const fromVue = (element) => {
    const instance = element.__vueParentComponent;
    const type = instance && instance.type;
    const file = type && type.__file;
    if (typeof file !== "string") return null;
    const component =
      (typeof type.name === "string" && type.name) ||
      (typeof type.__name === "string" && type.__name) ||
      baseName(file).replace(/\.[^.]+$/, "");
    return clean({ file, component });
  };

  const fromSvelte = (element, env) => {
    const loc = element.__svelte_meta && element.__svelte_meta.loc;
    if (!loc || typeof loc.file !== "string") return null;
    // Svelte 5 numbers lines from 1 and registers `window.__svelte`; Svelte 4
    // numbers them from 0.
    const line = Number.isInteger(loc.line) ? (env.svelte5 ? loc.line : loc.line + 1) : undefined;
    const column = Number.isInteger(loc.column) ? loc.column + 1 : undefined;
    return clean({
      file: loc.file,
      line,
      column,
      component: baseName(loc.file).replace(/\.[^.]+$/, ""),
    });
  };

  // Svelte 4 and 5 both put their major version in `window.__svelte.v` (a
  // set of strings); only 5 numbers the lines in `__svelte_meta` from 1.
  const isSvelte5 = (win) => {
    const versions = win && win.__svelte && win.__svelte.v;
    if (!versions || typeof versions[Symbol.iterator] !== "function") return false;
    return Array.from(versions).some((version) => String(version).startsWith("5"));
  };

  // Kept for the page's life: a module is fetched once, not at every click.
  const moduleMaps = new Map();

  const environment = (win) => ({
    fetch: (url) => win.fetch(url, { credentials: "same-origin" }),
    atob: (text) => win.atob(text),
    svelte5: isSvelte5(win),
    cache: moduleMaps,
  });

  // The source of `element`, or null. React, then Vue, then Svelte.
  const sourceOf = async (element, win, env = environment(win)) => {
    try {
      return (
        (await fromReact(element, env)) ||
        fromVue(element) ||
        fromSvelte(element, env) ||
        null
      );
    } catch (_) {
      return null;
    }
  };

  const resolve = (element, win) =>
    Promise.race([sourceOf(element, win), new Promise((done) => setTimeout(() => done(null), 1500))]);

  return { resolve, sourceOf, originalPosition, frameOfStack, environment, clean, isSvelte5 };
})();

if (typeof module === "object" && module && module.exports && typeof window === "undefined") {
  module.exports = soloPickSource;
}
