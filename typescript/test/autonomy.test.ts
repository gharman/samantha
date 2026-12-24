import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test, { type TestContext } from "node:test";

import { Cognition } from "../dist/cognition.js";
import type { Config } from "../dist/config.js";
import type { ActionItem } from "../dist/llm.js";
import type { WakeEvent } from "../dist/sentinels.js";
import { operation, plan, sleep, type Row } from "./helpers.ts";
import { parts, type Parts } from "./local.ts";

const GOAL: Partial<Config> = { autonomy: "goal", autonomyDwell: 600 };
const LINES: Partial<Config> = {
  ...GOAL, autonomyTrigger: "MISS", autonomySlack: "SLACK", triggerDwell: 0,
};

interface Mind extends Parts {
  cognition: Cognition;
  knobs: Record<string, number>;
}

/** Cognition over one declared knob, weight = 1 in 0..10. */
function mind(t: TestContext, settings: Partial<Config> = {}): Mind {
  const all = parts(t, settings);
  const knobs = { weight: 1, other: 1 };
  all.host.expose("weight", knobs, "weight", [0, 10]);
  all.host.expose("other", knobs, "other", [0, 10]);
  const cognition = new Cognition(
    all.around, all.model, all.around.config.mode === "act" ? all.controller : null,
  );
  return { ...all, cognition, knobs };
}

const gap = (at = Date.now() / 1000, series = "rare"): WakeEvent => ({
  sentinel: "gap", evidence: { series, value: 0.5, reference: 0.95 }, at,
});

const raise = (value: number, knob = "weight"): ReturnType<typeof plan> =>
  plan(`Raising ${knob}.`, operation("set", `exposed:${knob}`, { value }));

const chat = ({ around }: Parts): string[] =>
  around.journal.recent(50, "chat").map((row) => `${String(row.direction)}: ${String(row.text)}`);

async function settled(all: Mind): Promise<void> {
  for (let quiet = 0, last = ""; quiet < 3; await sleep(10)) {
    const now = JSON.stringify([all.model.prompts.length, chat(all).length]);
    quiet = now === last ? quiet + 1 : 0;
    last = now;
  }
}

function theory(all: Mind): void {
  fs.writeFileSync(
    path.join(all.around.state, "source-inventory.json"),
    JSON.stringify({ entry: "m.ts", files: { "m.ts": { text: "x", help_strings: [] } }, directives: [] }),
  );
}

/** Start, and wait until the first move is planned too. */
async function ready(all: Mind): Promise<void> {
  theory(all);
  await all.cognition.start();
  await settled(all);
}

// --- startup, wakes, findings ------------------------------------------------------

test("the cold start writes a theory of the program", async (t) => {
  const all = mind(t);
  theory(all);
  all.model.completions = [{ summary: "A small game.", watching: ["score"], goals: "fun" }];
  await all.cognition.start();
  const text = fs.readFileSync(path.join(all.around.state, "model.md"), "utf8");
  assert.match(text, /## Summary\n\nA small game\.\n\n## Architecture\n\n- None identified\n\n## Goals\n\n- fun/);
  assert.deepEqual(all.messages.map((note) => note.text).slice(-3), [
    "theory: A small game.", "project watch plan: score", "cold-start analysis ready",
  ]);
});

test("a refused key is reported once, and the chat says why", async (t) => {
  const all = mind(t);
  all.model.refusal = new Error("HTTP 401: Incorrect API key");
  await all.cognition.start();
  assert.equal(await all.cognition.chat("hi"), "Cognition is unavailable: HTTP 401: Incorrect API key");
  assert.equal(await all.cognition.wake(gap()), null);
  assert.equal(all.model.prompts.length, 0);
});

test("a failed analysis leaves the chat, with a briefing from the source", async (t) => {
  const all = mind(t, { mode: "advise" });
  theory(all);
  all.model.completions = [new Error("timeout")];
  await all.cognition.start();
  assert.equal(await all.cognition.chat("what is this?"), "fake reply");
  assert.match(all.model.prompts.at(-1)!.prompt, /incomplete: timeout/);
  all.model.replies = [new Error("offline")];
  assert.match(await all.cognition.chat("and now?"), /^Model request failed: offline\n\n.*incomplete \(timeout\)/);
});

test("a wake shows the evidence, the knobs, and the goal", async (t) => {
  const all = mind(t, { mode: "advise", goal: "raise rare" });
  await all.cognition.wake(gap());
  const { prompt } = all.model.prompts[0]!;
  const context = JSON.parse(prompt.slice(prompt.indexOf('{"'))) as Row;
  assert.deepEqual(context.evidence, { series: "rare", value: 0.5, reference: 0.95 });
  assert.deepEqual(context.operator_intent, { current_goal: "raise rare", standing_goals: [] });
  assert.deepEqual((context.declared_knobs as Row[])[0], { name: "weight", value: 1, bounds: [0, 10], start: 1 });
});

test("findings reach the operator; flags have a budget and can be resolved", async (t) => {
  const all = mind(t, { mode: "advise", flagBudget: 1 });
  const wake = (...actions: ActionItem[]) => {
    all.model.completions = [{ actions }];
    return all.cognition.wake(gap());
  };
  await wake({ type: "flag", flag_id: "", summary: "rare is starved" }, { type: "flag", summary: "second" });
  await wake({ type: "question", summary: "is that wanted?" }, { type: "proposal", summary: "raise it" });
  assert.deepEqual(all.cognition.drainNotices(), [
    "flag: rare is starved", "question: is that wanted?", "proposal: raise it",
  ]);
  const [id] = all.cognition.openFlags.keys();
  await wake({ type: "resolve", flag_id: id!, summary: "it recovered" }, { type: "flag", summary: "third" });
  assert.deepEqual([...all.cognition.openFlags.values()].map((flag) => flag.summary), ["third"]);
  assert.deepEqual(all.around.journal.recent(9, "flag_resolved").map((row) => row.reason), ["it recovered"]);
});

test("a claimed intervention in advise mode is only a proposal", async (t) => {
  const all = mind(t, { mode: "advise" });
  all.model.completions = [{ actions: [{ type: "intervene", knob: "weight" }] }];
  await all.cognition.wake(gap());
  assert.match(JSON.stringify(all.around.journal.recent(9, "proposal")), /rejected outside act mode/);
  assert.equal(all.knobs.weight, 1);
});

test("silence and the hourly budget hold wakes back", async (t) => {
  const all = mind(t, { mode: "advise", maxWakesPerHour: 1 });
  all.around.quietUntil = Date.now() / 1000 + 60;
  assert.equal(await all.cognition.wake(gap()), null);
  all.around.quietUntil = 0;
  assert.notEqual(await all.cognition.wake(gap()), null);
  assert.equal(await all.cognition.wake(gap()), null);
  assert.equal(all.model.prompts.length, 1);
});

// --- SAMANTHA_AUTONOMY=goal --------------------------------------------------------

test("an unmet target gets one act turn, which can be reverted", async (t) => {
  const all = mind(t, GOAL);
  all.model.plans = [raise(5)];
  await all.cognition.wake(gap());
  await settled(all);
  assert.equal(all.knobs.weight, 5);
  assert.match(chat(all)[0]!, /^auto: Standing approval .* rare is 0.5, below its target 0.95/);
  assert.match(all.cognition.drainNotices()[0]!, /^acted: Applied runtime intervention/);
  await all.runtime.revert(all.runtime.revertible()[0]!.id);
  assert.equal(all.knobs.weight, 1);
});

test("no turn without the setting, in advise mode, or for another sentinel", async (t) => {
  for (const settings of [{}, { ...GOAL, mode: "advise" }] as Partial<Config>[]) {
    const all = mind(t, settings);
    await all.cognition.wake(gap());
    await settled(all);
    assert.equal(all.model.count("plan"), 0);
  }
  const all = mind(t, GOAL);
  await all.cognition.wake({ ...gap(), sentinel: "stall" });
  await settled(all);
  assert.equal(all.model.count("plan"), 0);
});

test("one turn per series per dwell", async (t) => {
  const all = mind(t, GOAL);
  for (const event of [gap(1_000), gap(1_599), gap(1_001, "common"), gap(1_600)]) {
    await all.cognition.wake(event);
  }
  await settled(all);
  assert.equal(all.model.count("plan"), 3);
});

test("a failed turn is journaled and reported", async (t) => {
  const all = mind(t, GOAL);
  all.model.plans = [new Error("overloaded")];
  all.model.replies = [new Error("offline")];
  await all.cognition.wake(gap());
  await settled(all);
  assert.equal(chat(all).at(-1), "out: Autonomous act turn failed: offline");
  assert.deepEqual(all.cognition.drainNotices(), ["act failed: offline"]);
});

test("a wake does not wait for the turn, and turns run one at a time", async (t) => {
  const all = mind(t, GOAL);
  let release = (): void => {};
  let running = 0;
  let most = 0;
  all.model.plans = [
    async () => {
      most = Math.max(most, (running += 1));
      await new Promise<void>((resolve) => (release = resolve));
      running -= 1;
      return { reply: "done", operations: [] };
    },
  ];
  await all.cognition.wake(gap());
  await all.cognition.wake({ ...gap(), sentinel: "stall" }); // returns while the turn runs
  const reply = all.cognition.chat("hello");
  await sleep(30);
  assert.equal(all.model.count("plan"), 1);
  release();
  await sleep(30);
  release();
  assert.equal(await reply, "done");
  assert.equal(most, 1);
});

// --- miss lines --------------------------------------------------------------------

test("the first miss applies the move planned at startup, with no model call", async (t) => {
  const all = mind(t, LINES);
  all.model.plans = [raise(4)];
  await ready(all);
  assert.equal(all.knobs.weight, 1);
  assert.match(chat(all).at(-1)!, /First move ready \(applied at the first miss\): weight 1 → 4\./);
  const calls = all.model.prompts.length;
  assert.equal(all.cognition.onTrigger(), true);
  await settled(all);
  assert.equal(all.knobs.weight, 4);
  assert.equal(all.model.prompts.length, calls);
  assert.match(chat(all).at(-1)!, /Planned at startup: Raising weight\./);
});

test("later misses are planned live, once per dwell, with no synthesis call", async (t) => {
  const all = mind(t, { ...LINES, triggerDwell: 0.1 });
  all.model.plans = [raise(4), raise(5)];
  await ready(all);
  const started = [all.cognition.onTrigger(), all.cognition.onTrigger()];
  await settled(all);
  await sleep(100);
  started.push(all.cognition.onTrigger());
  await settled(all);
  assert.deepEqual(started, [true, false, true]);
  assert.equal(all.knobs.weight, 5);
  assert.equal(all.model.count("chat"), 0);
  assert.match(chat(all).at(-2)!, /printed 2 line\(s\)/);
  assert.match(chat(all).at(-1)!, /Planned before the change/);
});

test("the planned move is dropped when its knob moved in the meantime", async (t) => {
  const all = mind(t, LINES);
  all.model.plans = [raise(4), raise(7)];
  await ready(all);
  all.knobs.weight = 2;
  all.cognition.onTrigger();
  await settled(all);
  assert.equal(all.knobs.weight, 7);
  assert.match(chat(all).join("\n"), /The first move was not applied/);
});

test("the planned move keeps only in-bounds sets on declared knobs", async (t) => {
  const all = mind(t, LINES);
  all.host.module("m.ts", { hidden: 1 });
  all.model.plans = [
    plan(
      "Many.",
      operation("set", "exposed:weight", { value: 4 }),
      operation("set", "exposed:other", { value: 99 }),
      operation("set", "module:m.ts::hidden", { value: 2 }),
      operation("call", "exposed:other"),
    ),
  ];
  await ready(all);
  const text = chat(all).at(-1)!;
  assert.match(text, /weight 1 → 4\. Refused: exposed:other: 99 is outside \(0, 10\);/);
  assert.match(text, /set module:m.ts::hidden: not a set on a declared knob; call exposed:other/);
});

test("a miss while the first move is being planned waits for it", async (t) => {
  const all = mind(t, LINES);
  theory(all);
  all.model.plans = [async () => (await sleep(60), raise(4))];
  void all.cognition.start();
  await sleep(20);
  assert.equal(all.cognition.onTrigger(), true);
  await sleep(100);
  await settled(all);
  assert.equal(all.knobs.weight, 4);
  assert.equal(all.model.count("plan"), 1);
});

test("misses before the model check, or while silenced, do nothing", (t) => {
  const all = mind(t, LINES);
  assert.equal(all.cognition.onTrigger(), false);
  all.cognition.providerReady = true;
  all.around.quietUntil = Date.now() / 1000 + 60;
  assert.equal(all.cognition.onTrigger(), false);
});

// --- slack lines ---------------------------------------------------------------------

test("a slack line does nothing while every knob is at its start", async (t) => {
  const all = mind(t, LINES);
  all.cognition.providerReady = true;
  assert.equal(await all.cognition.onSlack(), false);
  assert.equal(all.model.prompts.length, 0);
});

test("a slack line gives back one knob toward its start, never past it", async (t) => {
  const all = mind(t, LINES);
  all.cognition.providerReady = true;
  Object.assign(all.knobs, { weight: 8, other: 5 });
  all.model.plans = [
    plan(
      "Easing.",
      operation("set", "exposed:weight", { value: 0 }),
      operation("set", "exposed:weight", { value: 9 }),
      operation("set", "exposed:weight", { value: 6, lifetime: "temporary", duration_s: 1 }),
      operation("set", "exposed:other", { value: 3 }),
    ),
  ];
  assert.equal(await all.cognition.onSlack(), true);
  await settled(all);
  assert.deepEqual(all.knobs, { weight: 6, other: 5 });
  assert.equal(all.runtime.summaries()[0]!.lifetime, "process");
  assert.match(chat(all)[0]!, /not at their starting value: weight, other/);
  assert.match(chat(all).at(-1)!, /Refused: .*0 does not move it from 8 toward its starting value 1.*one knob per slack turn/);
});

test("miss and slack lines share one clock", async (t) => {
  const all = mind(t, { ...LINES, triggerDwell: 600 });
  all.cognition.providerReady = true;
  all.knobs.weight = 8;
  assert.equal(all.cognition.onTrigger(), true);
  assert.equal(await all.cognition.onSlack(), false);
  await settled(all);
});
