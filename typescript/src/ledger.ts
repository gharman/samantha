/** Protected paths and the operator's declared knobs. */

import { loadJson, saveJson } from "./state.js";

// Keywords must be whole path segments: "retrieval" is not "eval", but keys like
// "eval-split" or "seed offset" still are.
const PROTECTED = /(?:^|[-_./:"\s])(eval|seed|tests?|ckpt|checkpoint)(?:$|[-_./:"\s])/i;

export type Bounds = readonly [number, number];

export function protectedReason(path: string): string | null {
  const match = PROTECTED.exec(path);
  return match ? `path is protected (matched '${match[1]}')` : null;
}

export class Ledger {
  private readonly file: string;
  private readonly rows: Record<string, { state: string; bounds: Bounds | null }>;

  constructor(file: string) {
    this.file = file;
    this.rows = loadJson(file, {});
  }

  /** Record a knob declared with samantha.expose and its protection. */
  register(knob: string, bounds: Bounds | null): void {
    this.rows[knob] = {
      state: protectedReason(knob) ? "protected" : "declared",
      bounds,
    };
    saveJson(this.file, this.rows);
  }
}
