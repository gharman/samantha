/** The story of the training example, with a scripted model. */

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import path from "node:path";
import test from "node:test";

import { Host, operation, plan, ScriptedModel, temporaryFolder, type Row } from "./helpers.ts";

test("she finds the starved region, raises its weight, and it reaches the target", async (t) => {
  const model = await new ScriptedModel({
    plan: ({ context }) => {
      const knobs = context.declared_knobs as Row[];
      const rare = knobs.find((knob) => knob.name === "samplingWeights.rare")!;
      return plan("Raising rare.", operation("set", String(rare.path), { value: (rare.bounds as number[])[1] }));
    },
  }).start(t);
  const folder = path.join(import.meta.dirname, "..", "examples", "training");
  const host = new Host(t, ["train.ts", "--rounds", "90", "--seconds", "0"], {
    SAMANTHA: "act", SAMANTHA_AUTONOMY: "goal", OPENAI_API_KEY: "test-key", SAMANTHA_BASE_URL: model.url,
  }, folder);
  const [, round] = await host.until(/round (\d+) {2}samplingWeights.rare changed live: 1 to 5 \(no restart\)/, 40);
  assert.ok(Number(round) >= 20 && Number(round) < 50, `changed at round ${round}`);
  const { context } = model.requests.find((request) => request.kind === "plan")!;
  assert.match(String(context.operator_request), /fidelity.rare is 0.5\d*, below its target 0.95/);
  assert.match(String((context.operator_intent as Row).current_goal), /every region reaches fidelity 0.95/);
  await host.until(/fidelity\/rare: (0\.9[5-9]|1)/, 40);
});

test("the demo says where to put the key when there is none", (t) => {
  const file = path.join(import.meta.dirname, "..", "examples", "demo.ts");
  const demo = spawnSync(process.execPath, [file], {
    encoding: "utf8", cwd: temporaryFolder(t), env: { PATH: process.env.PATH },
  });
  assert.equal(demo.status, 2);
  assert.match(demo.stdout, /^No OpenAI API key\. Put it in \.env/);
});
