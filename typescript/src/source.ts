/**
 * Budgeted project source inventory and daemon directives.
 *
 * The outline is read with patterns, not with the TypeScript compiler: Samantha has
 * no dependencies, and the model also gets the source text itself.
 */

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

import { isFile, realpath } from "./identity.js";
import { loadJson, readText } from "./state.js";

const DIRECTIVE = /^\s*(?:\/\/|\/?\*+)\s*daemon:\s*(.+?)\s*(?:\*\/)?\s*$/gm;
const NOTE = /^\s*(?:\/\/|\/?\*).*\b(?:TODO|FIXME)\b.*$/gim;
const SOURCE_FILE = /(?<!\.d)\.[cm]?[jt]sx?$/;
const IGNORED_FOLDERS = new Set([
  "node_modules",
  "bower_components",
  "build",
  "dist",
  "coverage",
  "vendor",
]);
const FILE_LIMIT = 5_000;

export interface OutlineItem {
  kind: "function" | "class" | "value";
  name: string;
  line: number;
  parameters?: string[];
  docstring?: string;
}

export interface SourceFile {
  text: string;
  docstring: string | null;
  imports: string[];
  outline: OutlineItem[];
  help_strings: string[];
}

export interface Inventory {
  entry: string;
  files: Record<string, SourceFile>;
  directives: string[];
  notes: string[];
  config: unknown;
  truncated: string[];
}

/** Read the entry and what it imports first, then the rest of the project. */
export function readSource(entry: string, root: string, budget = 180_000): Inventory {
  const start = originalSource(realpath(entry), root);
  const inventory: Inventory = {
    entry: relative(root, start),
    files: {},
    directives: [],
    notes: [],
    config: {},
    truncated: [],
  };
  let remaining = budget;
  for (const file of orderedCandidates(start, root)) {
    const name = relative(root, file);
    if (remaining <= 0) {
      inventory.truncated.push(name);
      continue;
    }
    let text: string;
    try {
      text = fs.readFileSync(file, "utf8");
    } catch {
      continue;
    }
    const included = text.slice(0, remaining);
    remaining -= included.length;
    const code = SOURCE_FILE.test(file);
    inventory.files[name] = {
      text: included,
      docstring: code ? docstring(included) : null,
      imports: code ? imports(included) : [],
      outline: code ? outline(included) : [],
      help_strings: code ? helpStrings(included) : [],
    };
    if (code) {
      inventory.directives.push(...directives(included));
      inventory.notes.push(...(included.match(NOTE) ?? []).map((note) => note.trim()));
    }
    if (included.length < text.length) inventory.truncated.push(name);
    if (path.basename(file) === "package.json") {
      inventory.config = loadJson<Record<string, unknown>>(file, {}).samantha ?? {};
    }
  }
  return inventory;
}

export function directives(text: string): string[] {
  return [...text.matchAll(DIRECTIVE)].map((match) => match[1]!);
}

function relative(root: string, file: string): string {
  return path.relative(root, file).split(path.sep).join("/");
}

/** The source file a build output came from, when a source map names it. */
export function originalSource(file: string, root: string): string {
  if (/\.[cm]?tsx?$/.test(file)) return file;
  const map = loadJson<{ sources?: unknown[]; sourceRoot?: string }>(`${file}.map`, {});
  const first = map.sources?.[0];
  if (typeof first !== "string") return file;
  const source = first.startsWith("file:")
    ? fileURLToPath(first)
    : path.resolve(path.dirname(file), map.sourceRoot ?? "", first);
  return source.startsWith(root + path.sep) && isFile(source) ? source : file;
}

function orderedCandidates(entry: string, root: string): string[] {
  const files = projectFiles(root);
  const closure = importClosure(entry, root);
  const seen = new Set(closure);
  const size = (file: string): number => {
    try {
      return fs.statSync(file).size;
    } catch {
      return 0;
    }
  };
  const remainder = files
    .filter((file) => !seen.has(file))
    .map((file) => [size(file), file] as const)
    .sort((a, b) => b[0] - a[0] || a[1].localeCompare(b[1]))
    .map(([, file]) => file);
  const docs = ["README.md", "package.json"].map((name) => path.join(root, name));
  return [...closure, ...remainder, ...docs.filter(isFile)];
}

/** Walk the project, pruning ignored and hidden folders below the root. */
function projectFiles(root: string): string[] {
  const found: string[] = [];
  const pending = [root];
  while (pending.length && found.length < FILE_LIMIT) {
    const folder = pending.shift()!;
    let entries: fs.Dirent[];
    try {
      entries = fs.readdirSync(folder, { withFileTypes: true });
    } catch {
      continue;
    }
    for (const entry of entries.sort((a, b) => a.name.localeCompare(b.name))) {
      const full = path.join(folder, entry.name);
      if (entry.isDirectory()) {
        if (!IGNORED_FOLDERS.has(entry.name) && !entry.name.startsWith(".")) {
          pending.push(full);
        }
      } else if (SOURCE_FILE.test(entry.name) && !entry.name.includes(".min.")) {
        found.push(full);
      }
    }
  }
  return found;
}

function importClosure(entry: string, root: string): string[] {
  const ordered: string[] = [];
  const pending = [entry];
  const seen = new Set<string>();
  while (pending.length) {
    const current = pending.shift()!;
    if (seen.has(current) || !isFile(current)) continue;
    if (!current.startsWith(root + path.sep)) continue;
    seen.add(current);
    ordered.push(current);
    for (const specifier of imports(readText(current))) {
      const target = resolveImport(specifier, current);
      if (target) pending.push(target);
    }
  }
  return ordered;
}

function resolveImport(specifier: string, from: string): string | null {
  if (!specifier.startsWith(".")) return null;
  const base = path.resolve(path.dirname(from), specifier);
  const stem = base.replace(/\.([cm]?)jsx?$/, "");
  const guesses = [
    base,
    ...["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"].flatMap((extension) => [
      `${stem}.${extension}`,
      `${base}.${extension}`,
      path.join(base, `index.${extension}`),
    ]),
  ];
  return guesses.find((file) => SOURCE_FILE.test(file) && isFile(file)) ?? null;
}

export function imports(text: string): string[] {
  const found = text.matchAll(
    /^\s*(?:import|export)\b[^'"`;]*?\bfrom\s*['"]([^'"]+)['"]|^\s*import\s*['"]([^'"]+)['"]|\b(?:require|import)\(\s*['"]([^'"]+)['"]\s*\)/gm,
  );
  return [...new Set([...found].map((match) => match[1] ?? match[2] ?? match[3]!))];
}

/** The comment block that opens the file, without a shebang and daemon lines. */
export function docstring(text: string): string | null {
  const body = text.replace(/^#!.*\n/, "").trimStart();
  const block = /^\/\*([\s\S]*?)\*\//.exec(body)?.[1];
  const lines = block ?? /^(?:\/\/.*(?:\n|$))+/.exec(body)?.[0];
  return lines ? comment(lines) || null : null;
}

function comment(text: string): string {
  return text
    .split("\n")
    .map((line) => line.trim().replace(/^(?:\/\/+|\/?\*+\/?)\s?/, "").trimEnd())
    .filter((line) => !/^daemon:/.test(line.trim()))
    .join("\n")
    .trim();
}

const DECLARATION =
  /^(?:export\s+)?(?:default\s+)?(?:declare\s+)?(?:abstract\s+)?(?:(?<async>async\s+)?function\s*\*?\s*(?<fn>[\w$]+)|class\s+(?<cls>[\w$]+)|(?:const|let|var)\s+(?<value>[\w$]+)(?<rest>[^\n]*))/;

/** Top-level declarations with their parameters and doc comments. */
export function outline(text: string): OutlineItem[] {
  const result: OutlineItem[] = [];
  const lines = text.split("\n");
  for (const [index, line] of lines.entries()) {
    const groups = DECLARATION.exec(line)?.groups;
    if (!groups) continue;
    const name = (groups.fn ?? groups.cls ?? groups.value)!;
    const arrow =
      groups.value !== undefined &&
      /=\s*(?:async\s*)?(?:function\b|\(|[\w$]+\s*=>)/.test(groups.rest ?? "");
    const item: OutlineItem = {
      kind: groups.cls ? "class" : groups.fn || arrow ? "function" : "value",
      name,
      line: index + 1,
    };
    if (item.kind === "function") {
      const declaration = lines.slice(index, index + 12).join("\n");
      const open = declaration.indexOf("(");
      if (open >= 0) {
        item.parameters = splitParameters(balanced(declaration, open)).map(
          (parameter) => /^(?:\.\.\.)?([\w$]+)/.exec(parameter)?.[1] ?? parameter,
        );
      }
    }
    const doc = docAbove(lines, index);
    if (doc) item.docstring = doc.slice(0, 500);
    if (result.length < 200) result.push(item);
  }
  return result;
}

function docAbove(lines: string[], index: number): string | null {
  let end = index - 1;
  if (!lines[end]?.trim().endsWith("*/")) return null;
  const start = end;
  while (end > 0 && start - end < 40 && !lines[end]!.includes("/*")) end -= 1;
  return comment(lines.slice(end, start + 1).join("\n").replace(/\/\*+|\*\//g, "")) || null;
}

/** The text inside the bracket that opens at `open`. */
export function balanced(text: string, open: number): string {
  let depth = 0;
  let quote = "";
  for (let index = open; index < text.length; index += 1) {
    const character = text[index]!;
    if (quote) {
      if (character === "\\") index += 1;
      else if (character === quote) quote = "";
    } else if (`'"\``.includes(character)) quote = character;
    else if ("([{".includes(character)) depth += 1;
    else if (")]}".includes(character) && --depth === 0) {
      return text.slice(open + 1, index);
    }
  }
  return text.slice(open + 1);
}

/** Split a parameter list at its top-level commas. */
export function splitParameters(text: string): string[] {
  const parts: string[] = [];
  let depth = 0;
  let quote = "";
  let current = "";
  const clean = text.replace(/\/\*[\s\S]*?\*\/|\/\/[^\n]*/g, "");
  for (let index = 0; index < clean.length; index += 1) {
    const character = clean[index]!;
    if (quote) {
      if (character === "\\") current += clean[index++]!;
      else if (character === quote) quote = "";
    } else if (`'"\``.includes(character)) quote = character;
    else if ("([{".includes(character)) depth += 1;
    else if (")]}".includes(character)) depth -= 1;
    if (character === "," && depth === 0 && !quote) {
      parts.push(current);
      current = "";
    } else {
      current += clean[index] ?? "";
    }
  }
  parts.push(current);
  return parts.map((part) => part.trim()).filter(Boolean);
}

function helpStrings(text: string): string[] {
  const found = text.matchAll(
    /(?:\.description\(|\b(?:describe|description|help|usage)\s*:)\s*(['"`])((?:(?!\1)[^\\]|\\.)*)\1/g,
  );
  return [...found].map((match) => match[2]!.slice(0, 500)).slice(0, 50);
}
