import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test, { type TestContext } from "node:test";

import { analysisInventory } from "../dist/cognition.js";
import { directiveGoal } from "../dist/context.js";
import { directiveNames } from "../dist/controller.js";
import { parameters } from "../dist/graph.js";
import { assignableNames } from "../dist/probe.js";
import { directives, docstring, imports, originalSource, outline, readSource } from "../dist/source.js";
import { temporaryFolder } from "./helpers.ts";

function project(t: TestContext, files: Record<string, string>): string {
  const root = temporaryFolder(t);
  for (const [name, text] of Object.entries(files)) {
    fs.mkdirSync(path.dirname(path.join(root, name)), { recursive: true });
    fs.writeFileSync(path.join(root, name), text);
  }
  return root;
}

test("the inventory follows local imports first and skips what is not source", (t) => {
  const root = project(t, {
    "main.ts": '/** Trains a model. */\nimport { x } from "./lib/used.js";\n// daemon: goal: win\n',
    "lib/used.ts": 'import "./more";\n// TODO: tidy this\nexport const x = 1;\n',
    "lib/more/index.ts": "export {};\n",
    "aaa-larger.ts": `// unused\n${"x;\n".repeat(200)}`,
    "types.d.ts": "declare const y: number;\n",
    "node_modules/dep/index.js": "module.exports = 1;\n",
    "dist/main.js": "built;\n",
    ".hidden/secret.ts": "hidden;\n",
    "README.md": "# Docs\n",
    "package.json": '{ "samantha": { "note": "hello" } }',
  });
  const inventory = readSource(path.join(root, "main.ts"), root);
  assert.equal(inventory.entry, "main.ts");
  assert.deepEqual(Object.keys(inventory.files), [
    "main.ts", "lib/used.ts", "lib/more/index.ts", "aaa-larger.ts", "README.md", "package.json",
  ]);
  assert.deepEqual(inventory.directives, ["goal: win"]);
  assert.deepEqual(inventory.notes, ["// TODO: tidy this"]);
  assert.deepEqual(inventory.config, { note: "hello" });
  assert.equal(inventory.files["main.ts"]!.docstring, "Trains a model.");
  assert.deepEqual(inventory.truncated, []);
});

test("a budget cuts files and names them", (t) => {
  const root = project(t, { "main.js": "a".repeat(80), "big.js": "b".repeat(80), "z.js": "c" });
  const inventory = readSource(path.join(root, "main.js"), root, 100);
  assert.deepEqual(inventory.truncated, ["big.js", "z.js"]);
  assert.equal(inventory.files["big.js"]!.text.length, 20);
});

test("the analysis payload keeps most of the entry and lists cut files", (t) => {
  const root = project(t, { "main.js": "a;\n".repeat(2_000), "other.js": "b;\n".repeat(2_000) });
  const { files, truncated } = analysisInventory(readSource(path.join(root, "main.js"), root)) as {
    files: Record<string, { source_excerpt: string }>;
    truncated: string[];
  };
  assert.equal(files["main.js"]!.source_excerpt.length, 6_000);
  assert.equal(files["other.js"]!.source_excerpt.length, 2_500);
  assert.deepEqual(truncated, ["other.js"]);
});

test("a compiled entry leads to its TypeScript source", (t) => {
  const root = project(t, {
    "src/main.ts": "export {};\n",
    "out/main.js": "",
    "out/main.js.map": '{ "sources": ["../src/main.ts"] }',
    "out/alone.js": "",
  });
  assert.equal(originalSource(path.join(root, "out/main.js"), root), path.join(root, "src/main.ts"));
  assert.equal(originalSource(path.join(root, "out/alone.js"), root), path.join(root, "out/alone.js"));
});

test("directives are read from line and block comments", () => {
  const text = "// daemon: goal: win\n * daemon: keep it fair\n/* daemon: no cheating */\nx; // no daemon: here";
  assert.deepEqual(directives(text), ["goal: win", "keep it fair", "no cheating"]);
  assert.equal(directiveGoal(["Goal: win", "goal - have fun", "keep it fair"]), "win; have fun");
  assert.equal(directiveGoal(["keep it fair", "goalkeeper stays"]), null);
  assert.equal(directiveNames(["raise MAX_SPEED or Alien.speed, not it"]), "MAX_SPEED Alien.speed");
});

test("the outline has declarations, parameters, and doc comments", () => {
  const items = outline(
    "/** Adds. */\nexport async function add(a: number, { b = 1, c } = {}, ...rest: number[]) {}\n" +
      "export default class Game {}\nconst twice = (x: number) => x * 2;\nlet limit = 3;\n",
  );
  assert.deepEqual(items.map(({ kind, name, line }) => [kind, name, line]), [
    ["function", "add", 2], ["class", "Game", 3], ["function", "twice", 4], ["value", "limit", 5],
  ]);
  assert.equal(items[0]!.docstring, "Adds.");
  assert.deepEqual(items[2]!.parameters, ["x"]);
});

test("imports in every form are found, and the opening comment is the docstring", () => {
  const text =
    'import a from "./a.js";\nimport {\n  b,\n} from "./b.js";\nimport "./c.js";\n' +
    'export * from "./d.js";\nconst e = require("./e");\nawait import("./f.js");\n';
  assert.deepEqual(imports(text), ["./a.js", "./b.js", "./c.js", "./d.js", "./e", "./f.js"]);
  assert.equal(docstring("#!/usr/bin/env node\n// One.\n// daemon: goal: x\n// Two.\ncode"), "One.\nTwo.");
  assert.equal(docstring("code; // later"), null);
});

test("parameters are read from the function's own source", () => {
  const names = (target: Function) => parameters(target).map((p) => p.name ?? p.fields);
  assert.deepEqual(names((a: number, b = ")", ...rest: number[]) => [a, b, rest]), ["a", "b", "rest"]);
  assert.deepEqual(names(function ({ x, y: { z } = { z: 1 } }: { x?: number; y?: { z: number } }, last: number) { return [x, z, last]; }), [
    ["x", "y"], "last",
  ]);
  class Point {
    x: number;
    constructor(x: number) {
      this.x = x;
    }
    // Quotes and brackets in a default must not end the list.
    move(by = "(", to = [1, 2]) {
      return [by, to];
    }
  }
  assert.deepEqual(names(Point), ["x"]);
  assert.deepEqual(names(Point.prototype.move), ["by", "to"]);
  assert.deepEqual(names(Math.max), []);
});

test("only let, var, functions, and classes are offered for assignment", () => {
  const names = assignableNames(
    "const fixed = 1;\nlet a = 1, b: number = 2;\nexport let c;\nvar d = f(1);\n" +
      "async function* e() {}\nclass F {}\n",
  );
  for (const name of ["a", "b", "c", "d", "e", "F"]) assert.ok(names.includes(name), name);
  assert.ok(!names.includes("fixed"));
});
