/**
 * Run the training demo, with Samantha in act mode.
 *
 *     npm run demo              she acts by herself when the goal stays unmet
 *     npm run demo -- --wait    she waits: talk to her with `npx samantha`
 *
 * The OpenAI key comes from .env in this package's folder, or from the environment.
 */

import { spawn } from "node:child_process";
import path from "node:path";

import { resolveConfig } from "../dist/config.js";

const folder = path.join(import.meta.dirname, "training");
const args = process.argv.slice(2);
const wait = args.includes("--wait");

if (!resolveConfig(folder).apiKey) {
  console.log("No OpenAI API key. Put it in .env in this folder:");
  console.log("  cp ../.env.example .env      # then edit .env: OPENAI_API_KEY=sk-...");
  console.log("or set it for this shell:  export OPENAI_API_KEY=sk-...");
  process.exit(2);
}
const child = spawn(
  process.execPath,
  [path.join(folder, "train.ts"), ...args.filter((argument) => argument !== "--wait")],
  {
    stdio: "inherit",
    env: {
      // A change that falls short gets another try within the demo (default 600 s).
      SAMANTHA_AUTONOMY_DWELL: "90",
      ...process.env,
      SAMANTHA: "act",
      SAMANTHA_AUTONOMY: wait ? "off" : "goal",
    },
  },
);
process.on("SIGINT", () => {}); // Ctrl-C reaches the training run too; it ends first
child.on("exit", (code, signal) => process.exit(code ?? (signal === "SIGINT" ? 0 : 1)));
