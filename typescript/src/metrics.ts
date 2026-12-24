/** Line-oriented numeric series extraction. */

import { push } from "./state.js";

// The word boundary keeps "level: info" and "user: nancy" from reading as inf and nan.
const NUMBER = String.raw`[-+]?(?:\d+(?:\.\d*)?|\.\d+)(?:e[-+]?\d+)?|[-+]?inf(?:inity)?\b|nan\b`;
// A name starts only at a token boundary, and the lookahead with a back reference
// takes the whole token without backtracking. Without both, a long word (a hash,
// base64, minified JSON) is scanned again from every offset.
const NAME_START = String.raw`(?<![\w./-])[a-z]`;
const PAIR = new RegExp(
  String.raw`(?<name>${NAME_START}(?=([\w./-]*))\2(?:\s+[a-z](?=([\w.-]*))\3)?)` +
    String.raw`\s*[:=]\s*(?<value>${NUMBER})\s*(?<pct>%?)`,
  "gi",
);
const SPACE = new RegExp(
  String.raw`(?<name>${NAME_START}(?=([\w./-]+))\2)\s+(?<value>${NUMBER})(?<pct>%?)`,
  "gi",
);
const REFERENCE = new RegExp(
  String.raw`(?:ceiling|target|expected|budget|limit)\s*[:=]?\s*(?<value>${NUMBER})`,
  "i",
);
const REFERENCE_NAMES = new Set(["ceiling", "target", "expected", "budget", "limit"]);

export interface Metric {
  series: string;
  value: number;
  reference?: number;
}

export class MetricStore {
  readonly series = new Map<string, number[]>();
  readonly references = new Map<string, number>();
  /** The last line that gave each series a value: wakes show it as evidence. */
  readonly lastLine = new Map<string, string>();
  private readonly size: number;

  constructor(size = 4096) {
    this.size = size;
  }

  ingest(line: string): Metric[] {
    let matches = [...line.matchAll(PAIR)];
    if (!matches.length) matches = [...line.matchAll(SPACE)];
    if (!matches.length) return [];
    const reference = REFERENCE.exec(line)?.groups?.value;
    const found: Metric[] = [];
    for (const match of matches) {
      const groups = match.groups!;
      const name = groups.name!.trim().replace(/[\s/]+/g, ".").toLowerCase();
      if (REFERENCE_NAMES.has(name)) continue;
      const value = parse(groups.value!) / (groups.pct ? 100 : 1);
      let values = this.series.get(name);
      if (!values) this.series.set(name, (values = []));
      push(values, value, this.size);
      this.lastLine.set(name, line.slice(0, 300));
      const item: Metric = { series: name, value };
      if (reference !== undefined) {
        item.reference = parse(reference);
        this.references.set(name, item.reference);
      }
      found.push(item);
    }
    return found;
  }
}

function parse(raw: string): number {
  const text = raw.toLowerCase();
  if (text === "nan") return NaN;
  if (text.includes("inf")) return text.startsWith("-") ? -Infinity : Infinity;
  return Number(text);
}
