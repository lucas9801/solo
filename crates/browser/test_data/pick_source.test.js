// Run with `node --test crates/browser/test_data` (browser's Rust tests run it
// when node is on the PATH). Elements are made up the way each framework's
// development build leaves them on the DOM; the framework projects themselves
// are in test_data/pages and are opened in Solo by hand.
const test = require("node:test");
const assert = require("node:assert/strict");
const soloPickSource = require("../src/pick_source.js");

const BASE64 = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const vlq = (numbers) =>
  numbers
    .map((number) => {
      let value = number < 0 ? (-number << 1) | 1 : number << 1;
      let text = "";
      do {
        let digit = value & 31;
        value >>>= 5;
        if (value) digit |= 32;
        text += BASE64[digit];
      } while (value);
      return text;
    })
    .join("");

// A map with one segment: 1-based generated `line`:`column` to the 1-based
// original position in source 0.
const mapAt = (line, column, sourceLine, sourceColumn, source = "TodoItem.tsx") => ({
  version: 3,
  sources: [source],
  mappings: ";".repeat(line - 1) + vlq([column - 1, 0, sourceLine - 1, sourceColumn - 1]),
});

const inline = (map) =>
  "export default 1;\n//# sourceMappingURL=data:application/json;base64," +
  Buffer.from(JSON.stringify(map)).toString("base64") +
  "\n";

const environment = (modules = {}, extra = {}) => ({
  fetch: async (url) => {
    const text = modules[url.replace(/\?.*$/, "")];
    return text === undefined
      ? { ok: false, text: async () => "" }
      : { ok: true, text: async () => text, json: async () => JSON.parse(text) };
  },
  atob: (text) => Buffer.from(text, "base64").toString("binary"),
  svelte5: false,
  cache: new Map(),
  ...extra,
});

function TodoItem() {}

test("React 18 reads the fiber's _debugSource", async () => {
  const element = {
    __reactFiber$abc: {
      tag: 5,
      _debugSource: {
        fileName: "E:/demo/app/src/components/TodoItem.tsx",
        lineNumber: 24,
        columnNumber: 7,
      },
      _debugOwner: { tag: 0, type: TodoItem },
      return: null,
    },
  };
  assert.deepEqual(await soloPickSource.sourceOf(element, null, environment()), {
    file: "E:/demo/app/src/components/TodoItem.tsx",
    line: 24,
    column: 7,
    component: "TodoItem",
  });
});

test("React 18 goes up to the nearest fiber with a source in the project", async () => {
  const parent = {
    tag: 0,
    type: TodoItem,
    _debugSource: { fileName: "/src/components/TodoItem.tsx", lineNumber: 10, columnNumber: 3 },
    return: null,
  };
  const library = {
    tag: 5,
    _debugSource: { fileName: "/node_modules/.vite/deps/lib.js", lineNumber: 1, columnNumber: 1 },
    return: { tag: 5, return: parent },
  };
  const element = { __reactFiber$abc: library };
  const found = await soloPickSource.sourceOf(element, null, environment());
  assert.equal(found.file, "/src/components/TodoItem.tsx");
  assert.equal(found.line, 10);
  assert.equal(found.component, "TodoItem");
});

test("React 19 maps the debug stack through the module's source map", async () => {
  const url = "http://localhost:5173/src/components/TodoItem.tsx";
  const element = {
    __reactFiber$abc: {
      tag: 5,
      _debugOwner: { tag: 0, type: TodoItem },
      _debugStack: {
        stack: [
          "Error: react-stack-top-frame",
          "    at exports.jsxDEV (http://localhost:5173/node_modules/.vite/deps/react_jsx-dev-runtime.js?v=1:250:50)",
          `    at TodoItem (${url}?t=170:30:5)`,
          "    at Object.react_stack_bottom_frame (http://localhost:5173/node_modules/.vite/deps/react-dom_client.js?v=1:1:1)",
        ].join("\n"),
      },
      return: null,
    },
  };
  const modules = { [url]: inline(mapAt(30, 5, 24, 7)) };
  assert.deepEqual(await soloPickSource.sourceOf(element, null, environment(modules)), {
    file: "/src/components/TodoItem.tsx",
    line: 24,
    column: 7,
    component: "TodoItem",
  });
});

test("React 19 gives nothing without a source map or when the module can't be fetched", async () => {
  const url = "http://localhost:5173/src/App.tsx";
  const element = {
    __reactFiber$abc: {
      tag: 5,
      _debugStack: { stack: `Error\n    at App (${url}:3:1)` },
      return: null,
    },
  };
  assert.equal(await soloPickSource.sourceOf(element, null, environment({})), null);
  assert.equal(
    await soloPickSource.sourceOf(element, null, environment({ [url]: "export default 1;\n" })),
    null,
  );
  const broken = { [url]: "x\n//# sourceMappingURL=data:application/json;base64,@@@@\n" };
  assert.equal(await soloPickSource.sourceOf(element, null, environment(broken)), null);
});

test("Vue gives the component's file, without a line", async () => {
  const element = {
    __vueParentComponent: { type: { __file: "src/components/TodoItem.vue", __name: "TodoItem" } },
  };
  assert.deepEqual(await soloPickSource.sourceOf(element, null, environment()), {
    file: "src/components/TodoItem.vue",
    component: "TodoItem",
  });
  const unnamed = { __vueParentComponent: { type: { __file: "E:/demo/src/Row.vue" } } };
  assert.equal((await soloPickSource.sourceOf(unnamed, null, environment())).component, "Row");
  const noFile = { __vueParentComponent: { type: { name: "Row" } } };
  assert.equal(await soloPickSource.sourceOf(noFile, null, environment()), null);
});

test("Svelte reads __svelte_meta, numbering lines like the compiler version", async () => {
  const element = {
    __svelte_meta: { loc: { file: "src/lib/TodoItem.svelte", line: 23, column: 2 } },
  };
  const four = await soloPickSource.sourceOf(element, null, environment());
  assert.deepEqual(four, {
    file: "src/lib/TodoItem.svelte",
    line: 24,
    column: 3,
    component: "TodoItem",
  });
  const five = await soloPickSource.sourceOf(element, null, environment({}, { svelte5: true }));
  assert.equal(five.line, 23);
});

test("React comes before Vue, and Vue before Svelte", async () => {
  const react = {
    tag: 5,
    _debugSource: { fileName: "/src/A.tsx", lineNumber: 2, columnNumber: 1 },
    return: null,
  };
  const all = {
    __reactFiber$abc: react,
    __vueParentComponent: { type: { __file: "src/B.vue" } },
    __svelte_meta: { loc: { file: "src/C.svelte", line: 1, column: 0 } },
  };
  assert.equal((await soloPickSource.sourceOf(all, null, environment())).file, "/src/A.tsx");
  delete all.__reactFiber$abc;
  assert.equal((await soloPickSource.sourceOf(all, null, environment())).file, "src/B.vue");
  delete all.__vueParentComponent;
  assert.equal((await soloPickSource.sourceOf(all, null, environment())).file, "src/C.svelte");
});

test("a production build shows nothing", async () => {
  const plain = { tagName: "LI" };
  assert.equal(await soloPickSource.sourceOf(plain, null, environment()), null);
  // React's production fibers carry no _debugSource or _debugStack.
  const production = { __reactFiber$abc: { tag: 5, type: "li", return: { tag: 0, type: TodoItem } } };
  assert.equal(await soloPickSource.sourceOf(production, null, environment()), null);
  // Nor does anything minified come from node_modules.
  const bundled = {
    __reactFiber$abc: {
      tag: 5,
      _debugSource: { fileName: "E:/demo/node_modules/ui/button.js", lineNumber: 5 },
      return: null,
    },
  };
  assert.equal(await soloPickSource.sourceOf(bundled, null, environment()), null);
});

test("a throwing getter on the element doesn't break picking", async () => {
  const element = {};
  Object.defineProperty(element, "__vueParentComponent", {
    enumerable: true,
    get() {
      throw new Error("no");
    },
  });
  assert.equal(await soloPickSource.sourceOf(element, null, environment()), null);
});

test("originalPosition picks the segment at or before the column", () => {
  const mappings = vlq([0, 0, 0, 0]) + "," + vlq([10, 0, 2, 4]) + ";" + vlq([2, 0, 1, 1]);
  const map = { version: 3, sources: ["a.ts"], mappings };
  assert.deepEqual(soloPickSource.originalPosition(map, 1, 5), { file: "a.ts", line: 1, column: 1 });
  assert.deepEqual(soloPickSource.originalPosition(map, 1, 12), { file: "a.ts", line: 3, column: 5 });
  assert.equal(soloPickSource.originalPosition(map, 9, 1), null);
  assert.equal(soloPickSource.originalPosition({ sources: [], mappings: "!!" }, 1, 1), null);
});

test("frameOfStack skips React and library frames", () => {
  const stack = [
    "Error: react-stack-top-frame",
    "    at jsxDEV (http://h/node_modules/.vite/deps/react_jsx-dev-runtime.js:1:2)",
    "    at http://h/src/Row.tsx?t=3:7:9",
  ].join("\n");
  assert.deepEqual(soloPickSource.frameOfStack(stack), { url: "http://h/src/Row.tsx?t=3", line: 7, column: 9 });
  assert.equal(soloPickSource.frameOfStack("Error\n    at f (http://h/@vite/client:1:1)"), null);
  assert.equal(soloPickSource.frameOfStack(undefined), null);
});

test("Svelte 4 and 5 are told apart by the version in window.__svelte, not by its presence", async () => {
  // Both put a set of major versions there.
  const four = { __svelte: { v: new Set(["4"]) } };
  const five = { __svelte: { v: new Set(["5"]) } };
  assert.equal(soloPickSource.isSvelte5(four), false);
  assert.equal(soloPickSource.isSvelte5(five), true);
  assert.equal(soloPickSource.isSvelte5({}), false);
  assert.equal(soloPickSource.isSvelte5({ __svelte: {} }), false);
  const element = {
    __svelte_meta: { loc: { file: "src/lib/TodoItem.svelte", line: 23, column: 2 } },
  };
  const lineIn = async (win) =>
    (await soloPickSource.sourceOf(element, win, soloPickSource.environment(win))).line;
  assert.equal(await lineIn(four), 24, "Svelte 4 counts lines from 0");
  assert.equal(await lineIn(five), 23, "Svelte 5 counts lines from 1");
  assert.equal(await lineIn({}), 24);
});

test("source maps are kept between clicks", () => {
  assert.equal(soloPickSource.environment({}).cache, soloPickSource.environment({}).cache);
});

test("every test page is a script node can parse", () => {
  const fs = require("node:fs");
  const path = require("node:path");
  const vm = require("node:vm");
  const pages = path.join(__dirname, "pages");
  const names = fs.readdirSync(pages).filter((name) => name.endsWith(".html"));
  assert.ok(names.length >= 5, "the sample pages are there");
  for (const name of names) {
    const html = fs.readFileSync(path.join(pages, name), "utf8");
    const scripts = [...html.matchAll(/<script>([\s\S]*?)<\/script>/g)].map((match) => match[1]);
    for (const code of scripts) {
      assert.doesNotThrow(() => new vm.Script(code, { filename: name }), name);
    }
  }
});
