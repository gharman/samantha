/** What the wake, chat, and planning prompts share. */

import path from "node:path";

import type { Config } from "./config.js";
import type { Log } from "./log.js";
import type { Metric } from "./metrics.js";
import type { Host } from "./operator.js";
import type { Inventory } from "./source.js";
import { loadJson, readText, type Journal } from "./state.js";

export interface Activity {
  source: string;
  text: string;
  metrics: Metric[];
}

/** The parts of the resident that cognition and the controller use. */
export interface Surroundings {
  config: Config;
  root: string;
  state: string;
  journal: Journal;
  log: Log;
  host: Host;
  /** The program's latest output lines. */
  activity: Activity[];
  /** Epoch seconds: samantha.silence() until then. */
  quietUntil: number;
}

const EMPTY: Inventory = {
  entry: "", files: {}, directives: [], notes: [], config: {}, truncated: [],
};

export function readInventory(state: string): Inventory {
  return { ...EMPTY, ...loadJson<Partial<Inventory>>(path.join(state, "source-inventory.json"), {}) };
}

export function directivesOf(state: string): string[] {
  return readInventory(state).directives.slice(0, 20).map((text) => text.slice(0, 300));
}

/**
 * The operator's current and standing goals, in every model context. With no goal set,
 * a '// daemon: goal ...' directive in the source is the goal.
 */
export function operatorIntent({ config, state }: Pick<Surroundings, "config" | "state">): {
  current_goal: string | null;
  standing_goals: string[];
} {
  const standing = readText(path.join(state, "goals.md")).split("\n").map((line) => line.trim());
  return {
    current_goal: config.goal ?? directiveGoal(directivesOf(state)),
    standing_goals: standing.filter(Boolean).slice(-20),
  };
}

/** The 'goal: X' or 'goal - X' directives, joined; null if there is none. */
export function directiveGoal(directives: string[]): string | null {
  const goals = directives
    .filter((text) => /^goal\b/i.test(text.trim()))
    .map((text) => text.trim().replace(/^goal\s*[:\-\u2013\u2014]?\s*/i, ""))
    .filter(Boolean);
  return goals.join("; ") || null;
}

/** The timer alone keeps no program running. */
export function delay(milliseconds: number): Promise<void> {
  return new Promise((resolve) => {
    setTimeout(resolve, milliseconds).unref();
  });
}

/** Run async work one at a time, in order. */
export class Turns {
  private last: Promise<unknown> = Promise.resolve();

  take<T>(work: () => Promise<T>): Promise<T> {
    const result = this.last.then(work);
    this.last = result.catch(() => {});
    return result;
  }
}
