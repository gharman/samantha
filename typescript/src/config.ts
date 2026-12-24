/** Settings from the environment and .env files. */

import fs from "node:fs";
import path from "node:path";

import { isFile, realpath } from "./identity.js";

export type Mode = "off" | "observe" | "advise" | "act";

// Each act-planning round is a full model call over the live inventory.
export const DEFAULT_ACT_MAX_ROUNDS = 12;
// One autonomous act turn per series per this many seconds (SAMANTHA_AUTONOMY_DWELL).
export const DEFAULT_AUTONOMY_DWELL = 600;
export const MIN_AUTONOMY_DWELL = 30;
// One act turn on miss or slack lines per this many seconds
// (SAMANTHA_AUTONOMY_TRIGGER_DWELL).
export const DEFAULT_TRIGGER_DWELL = 15;
export const MIN_TRIGGER_DWELL = 10;
export const DEFAULT_MODEL = "gpt-5.6-terra";
export const DEFAULT_BASE_URL = "https://api.openai.com";

export interface Config {
  mode: Mode;
  goal: string | null;
  model: string;
  baseUrl: string;
  apiKey: string | null;
  /** Where OPENAI_API_KEY came from, for the startup line. */
  keySource: string;
  stateDir: string | null;
  maxWakesPerHour: number;
  tokenBudgetPerDay: number;
  flagBudget: number;
  /** Seconds; 0 waits as long as the model needs. */
  llmTimeout: number;
  actMaxRounds: number;
  /** "goal": in act mode, an unmet target also gets one act turn. */
  autonomy: "off" | "goal";
  autonomyDwell: number;
  /** A program output line that matches this is a miss against the goal. */
  autonomyTrigger: string | null;
  triggerDwell: number;
  /** A program output line that matches this says the goal is met with room to spare. */
  autonomySlack: string | null;
  logLevel: string;
  warnings: string[];
}

type Environment = Record<string, string | undefined>;

export function resolveConfig(
  root: string,
  environment: Environment = process.env,
  cwd: string = process.cwd(),
): Config {
  const files = dotenvFiles(root, cwd);
  const parsed = files.map((file) => [file, readDotenv(file)] as const);
  const warnings: string[] = [];
  const env = (name: string): string | undefined => {
    if (environment[name] !== undefined) return environment[name];
    return parsed.find(([, values]) => values[name] !== undefined)?.[1][name];
  };
  const number = (name: string, fallback: number, integer: boolean): number => {
    const raw = (env(name) ?? "").trim();
    if (!raw) return fallback;
    const value = Number(raw);
    if (Number.isNaN(value) || (integer && !Number.isInteger(value))) {
      warnings.push(
        `ignoring ${name}='${raw}': expected a number; using ${fallback}`,
      );
      return fallback;
    }
    return value;
  };
  const atLeast = (name: string, fallback: number, floor: number): number => {
    const value = number(name, fallback, false);
    if (value >= floor) return value;
    warnings.push(`${name}=${value} is below ${floor} seconds; using ${floor}`);
    return floor;
  };

  const requested = env("SAMANTHA") ?? "advise";
  const mode = (["off", "observe", "advise", "act"].includes(requested)
    ? requested
    : "advise") as Mode;
  let autonomy = (env("SAMANTHA_AUTONOMY") || "off").trim().toLowerCase();
  if (autonomy !== "off" && autonomy !== "goal") {
    warnings.push(`SAMANTHA_AUTONOMY='${autonomy}' is not 'off' or 'goal'; using 'off'`);
    autonomy = "off";
  }
  const pattern = (name: string): string | null => {
    const value = (env(name) ?? "").trim();
    if (!value) return null;
    try {
      new RegExp(value);
    } catch (error) {
      warnings.push(
        `${name}='${value}' is not a valid regular expression ` +
          `(${message(error)}); ignoring it`,
      );
      return null;
    }
    if (mode !== "act" || autonomy !== "goal") {
      warnings.push(`${name} needs SAMANTHA=act and SAMANTHA_AUTONOMY=goal; ignoring it`);
      return null;
    }
    return value;
  };

  const keyFile = parsed.find(([, values]) => values.OPENAI_API_KEY !== undefined)?.[0];
  return {
    mode,
    goal: env("SAMANTHA_GOAL") || null,
    model: env("SAMANTHA_MODEL") || DEFAULT_MODEL,
    baseUrl: (env("SAMANTHA_BASE_URL") || DEFAULT_BASE_URL).replace(/\/+$/, ""),
    apiKey: env("OPENAI_API_KEY") || null,
    keySource:
      environment.OPENAI_API_KEY === undefined && keyFile
        ? keyFile
        : "process environment",
    stateDir: env("SAMANTHA_STATE_DIR") || null,
    maxWakesPerHour: number("SAMANTHA_MAX_WAKES_PER_HOUR", 0, true),
    tokenBudgetPerDay: number("SAMANTHA_TOKEN_BUDGET_PER_DAY", 0, true),
    flagBudget: number("SAMANTHA_FLAG_BUDGET", 0, true),
    llmTimeout: number("SAMANTHA_LLM_TIMEOUT", 0, false),
    actMaxRounds: number("SAMANTHA_ACT_MAX_ROUNDS", DEFAULT_ACT_MAX_ROUNDS, true),
    autonomy: autonomy as "off" | "goal",
    autonomyDwell: atLeast(
      "SAMANTHA_AUTONOMY_DWELL",
      DEFAULT_AUTONOMY_DWELL,
      MIN_AUTONOMY_DWELL,
    ),
    autonomyTrigger: pattern("SAMANTHA_AUTONOMY_TRIGGER"),
    triggerDwell: atLeast(
      "SAMANTHA_AUTONOMY_TRIGGER_DWELL",
      DEFAULT_TRIGGER_DWELL,
      MIN_TRIGGER_DWELL,
    ),
    autonomySlack: pattern("SAMANTHA_AUTONOMY_SLACK"),
    logLevel: truthy(env("SAMANTHA_QUIET"))
      ? "OFF"
      : (env("SAMANTHA_LOG_LEVEL") || "INFO").toUpperCase(),
    warnings,
  };
}

/**
 * The .env files that apply, most important first: the project root, then the
 * working directory. Parent directories are never searched.
 */
function dotenvFiles(root: string, cwd: string): string[] {
  const files = [root, cwd].map((folder) => path.join(realpath(folder), ".env"));
  return [...new Set(files)].filter(isFile);
}

/** Only Samantha's own settings and the OpenAI key may come from .env. */
function readDotenv(file: string): Record<string, string> {
  const values: Record<string, string> = {};
  let text: string;
  try {
    text = fs.readFileSync(file, "utf8");
  } catch {
    return values;
  }
  for (const raw of text.split(/\r?\n/)) {
    const line = raw.trim();
    const equals = line.indexOf("=");
    if (!line || line.startsWith("#") || equals < 0) continue;
    const key = line.slice(0, equals).replace(/^export /, "").trim();
    if (key !== "OPENAI_API_KEY" && !key.startsWith("SAMANTHA")) continue;
    values[key] = dotenvValue(line.slice(equals + 1));
  }
  return values;
}

function dotenvValue(raw: string): string {
  const value = raw.trim();
  const quote = value[0];
  if (quote === "'" || quote === '"') {
    const end = value.indexOf(quote, 1);
    return end === -1 ? value.slice(1) : value.slice(1, end);
  }
  return value.split(/\s+#/, 1)[0]!.trim();
}

export function truthy(value: string | undefined): boolean {
  return ["1", "true", "yes", "on"].includes((value ?? "").trim().toLowerCase());
}

export function message(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}
