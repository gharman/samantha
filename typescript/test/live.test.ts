/** Samantha in real host programs, with a scripted model behind a real HTTP server. */

import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";

import type { Description } from "../dist/graph.js";
import { act, operation, plan, run, ScriptedModel, sleep, type Row, type Script } from "./helpers.ts";

const parallel = { concurrency: true };

/** A model whose act turns make these plans, in order; the last one repeats. */
function planner(...plans: ReturnType<typeof plan>[]): Script {
  return { plan: () => (plans.length > 1 ? plans.shift()! : plans[0]!) };
}

test("an async program", parallel, async (t) => {
  await t.test("module variables, statics, and imported settings change and come back", async (t) => {
    const model = await new ScriptedModel(
      planner(
        plan(
          "Changing.",
          operation("set", "module:game.ts::odds", { value: 200 }),
          operation("set", "module:game.ts::untouched", { value: 8 }),
          operation("set", "module:game.ts::Alien/speed", { value: 1 }),
          operation("set", "module:settings.ts::settings/gravity", { value: 1.5 }),
          operation("set", "module:game.ts::LIMIT", { value: 1 }),
          operation("call", "module:settings.ts::setVolume", { args: [9] }),
        ),
        plan("Undoing.", operation("revert", "last")),
      ),
    ).start(t);
    const host = act(t, "game/game.ts", model);
    await host.until(/cold-start analysis ready/);
    const first = await host.say("make it easier");
    assert.match(String(first.reply), /✓ set module:game.ts::odds: assignment verified → 200/);
    assert.match(String(first.reply), /✗ set module:game.ts::LIMIT: .*constant binding or an import/);
    await host.until(/odds=200 untouched=8 speed=1 gravity=1.5 volume=9 depth=3 limit=100/);
    const second = await host.say("undo that");
    assert.match(String(second.reply), /✓ revert \w+: reverted \w+ \(make it easier\)/);
    // The call of setVolume has no undo.
    await host.until(/odds=60 untouched=7 speed=13 gravity=9.8 volume=9/);
  });

  await t.test("the map has frames, instances, methods, and what the source says", async (t) => {
    const model = await new ScriptedModel(planner(plan("Nothing."))).start(t);
    const host = act(t, "game/game.ts", model);
    await host.until(/cold-start analysis ready/);
    await host.say("speed?");
    const { context } = model.requests.find((request) => request.kind === "plan")!;
    const paths = new Map((context.live_paths as Description[]).map((item) => [item.path, item]));
    assert.equal(paths.get("frame:game.ts:main:0::local/depth")?.preview, "3");
    assert.equal(paths.get("module:game.ts::Alien/speed")?.scope, "class");
    assert.equal(paths.get("module:game.ts::describe")?.signature, "(prefix, { shout })");
    assert.equal(paths.get("module:game.ts::LIMIT")?.mutable, false);
    assert.ok(paths.has("object:Alien:1"));
    assert.ok(paths.has("module:settings.ts::volume"));
    assert.deepEqual(context.operator_intent, { current_goal: "the player has fun", standing_goals: [] });
    const cold = model.requests.find((request) => request.kind === "cold_start")!;
    assert.match(cold.prompt, /never touch the title/);
  });

  await t.test("a module function is intercepted for every caller", async (t) => {
    const model = await new ScriptedModel(
      planner(
        plan(
          "Shouting.",
          operation("intercept", "module:game.ts::describe", { kwargs: { prefix: "STATE", shout: true } }),
        ),
        plan("Undoing.", operation("revert", "last")),
      ),
    ).start(t);
    const host = act(t, "game/game.ts", model);
    await host.until(/cold-start analysis ready/);
    await host.say("shout");
    await host.until(/STATE ODDS=60/);
    await host.say("undo");
    await host.until(/STATE ODDS=60[^]*\nstate odds=60[^\n]*\n$/);
  });

  await t.test("a variable that nothing can assign now is reported, not claimed", async (t) => {
    const model = await new ScriptedModel(
      planner(
        plan("", operation("set", "module:settings.ts::volume", { value: 11 })),
        plan("settings.ts does not run any more."),
      ),
    ).start(t);
    const host = act(t, "game/game.ts", model);
    await host.until(/cold-start analysis ready/);
    // Nothing in settings.ts runs any more, and only its own code can assign volume.
    const { reply } = await host.say("louder");
    assert.equal(reply, "settings.ts does not run any more.");
    const { context } = model.requests.findLast((request) => request.kind === "plan")!;
    assert.match(
      JSON.stringify(context.prior_tool_results),
      /the module did not run in 5s, so nothing was assigned/,
    );
    assert.doesNotMatch(host.stdout, /volume=11/);
  });
});

test("a program that never returns to its event loop", parallel, async (t) => {
  await t.test("is read and changed in the middle of its loop", async (t) => {
    const model = await new ScriptedModel(
      planner(
        plan(
          "Raising.",
          operation("set", "exposed:weight", { value: 4 }),
          operation("set", "module:loop.ts::rate", { value: 2 }),
          operation("set", "exposed:weight", { value: 40 }),
        ),
      ),
    ).start(t);
    const host = act(t, "loop/loop.ts", model);
    await host.until(/cold-start analysis ready/);
    const { reply } = await host.say("raise both");
    assert.match(String(reply), /✓ set exposed:weight.* → 4\n✓ set module:loop.ts::rate.* → 2\n✗ .*outside/);
    // Optimized code that had treated the variable as a constant uses the new value.
    await host.until(/weight=4 rate=2 hot=2/);
  });

  await t.test("top-level variables that no function uses change too", async (t) => {
    const model = await new ScriptedModel(
      planner(
        plan(
          "Raising.",
          operation("set", "module:flat.ts::config/weight", { value: 4 }),
          operation("set", "module:flat.ts::rate", { value: 2 }),
        ),
        plan("Undoing.", operation("revert", "last")),
      ),
    ).start(t);
    const host = act(t, "loop/flat.ts", model);
    await host.until(/cold-start analysis ready/);
    await host.say("raise both");
    await host.until(/weight=4 rate=2/);
    assert.match(String((await host.say("undo")).reply), /✓ revert/);
    await host.until(/weight=4 rate=2 [^]*weight=1 rate=1 true\n$/);
  });

  await t.test("ends normally, and its last lines are in the journal", async (t) => {
    const host = run(t, "loop/loop.ts", { LOOP_SECONDS: 1 });
    assert.equal(await host.exit(), 0);
    assert.match(host.stdout, /finished true\n$/);
    assert.ok(!fs.existsSync(host.socket()));
  });
});

test("the host stays itself", parallel, async (t) => {
  await t.test("a CommonJS server is watched and changed, and needs no key", async (t) => {
    const model = await new ScriptedModel(
      planner(plan("", operation("set", "module:host.cjs::limit", { value: 100 }))),
    ).start(t);
    const host = act(t, "common/host.cjs", model);
    const [, port] = await host.until(/listening on (\d+)/);
    await host.until(/cold-start analysis ready/);
    const get = async () => (await fetch(`http://127.0.0.1:${port}/`)).text();
    for (const expected of ["ok 1", "ok 2", "ok 3", "too many"]) assert.equal(await get(), expected);
    // An idle server runs none of its code; the next request lets the assignment in.
    const reply = host.say("raise the limit");
    let raised = "";
    void reply.then((row) => (raised = String(row.reply)));
    while (!raised) {
      await get();
      await sleep(50);
    }
    assert.match(raised, /✓ set module:host.cjs::limit/);
    assert.match(await get(), /^ok/);
  });

  for (const [how, code] of [["exit", 3], ["plain", 0]] as const) {
    await t.test(`a short program ends at once with its own code (${how})`, async (t) => {
      const started = performance.now();
      const host = run(t, "odd/exit.ts", {}, [how]);
      assert.equal(await host.exit(), code);
      assert.ok(performance.now() - started < 3_000);
      const rows = host.journal();
      assert.ok(rows.some((row) => row.payload === "a note from the host"));
      assert.ok(rows.some((row) => JSON.stringify(row.payload).includes('"score=1"')));
      assert.ok(!fs.existsSync(host.socket()));
    });
  }

  await t.test("an uncaught error ends the program as before, and is in the journal", async (t) => {
    const host = run(t, "odd/exit.ts", {}, ["throw"]);
    assert.equal(await host.exit(), 1);
    assert.match(host.stderr, /Error: host bug\n\s+at /);
    assert.match(JSON.stringify(host.journal()), /ERROR Uncaught Error: host bug/);
  });

  await t.test("worker threads get no resident; a child process is its own program", async (t) => {
    const host = run(t, "odd/exit.ts", {}, ["spawn"]);
    assert.equal(await host.exit(), 0);
    assert.match(host.stdout, /child: score=1/);
    assert.match(host.stdout, /worker done/);
    assert.equal(host.stderr.match(/resident armed/g)?.length, 1);
    assert.equal(host.stdout.match(/resident armed/g)?.length, 1);
  });

  await t.test("cluster workers get a resident only when you ask for it", async (t) => {
    for (const [setting, expected] of [[undefined, 1], ["1", 2]] as const) {
      const host = run(t, "odd/exit.ts", setting ? { SAMANTHA_ARM_CHILDREN: setting } : {}, ["cluster"]);
      assert.equal(await host.exit(), 0);
      assert.match(host.stdout, /cluster worker ran/);
      assert.equal(host.stderr.match(/resident armed/g)?.length, expected);
    }
  });

  await t.test("SAMANTHA=off leaves no trace, and expose still works", async (t) => {
    const host = run(t, "odd/exit.ts", { SAMANTHA: "off" });
    assert.equal(await host.exit(), 0);
    assert.deepEqual([host.stdout, host.stderr], ["score=1\n", ""]);
    assert.ok(!fs.existsSync(host.state));
  });

  await t.test("a resident that cannot start says so once", async (t) => {
    const file = path.join(import.meta.dirname, "helpers.ts"); // a file, so no state folder
    const host = run(t, "odd/exit.ts", { SAMANTHA_STATE_DIR: file });
    assert.equal(await host.exit(), 0);
    assert.match(host.stderr, /^\[samantha\] disabled: Error: .*\n$/);
    const quiet = run(t, "odd/exit.ts", { SAMANTHA_STATE_DIR: file, SAMANTHA_QUIET: "1" });
    assert.equal(await quiet.exit(), 0);
    assert.equal(quiet.stderr, "");
  });

  await t.test("SAMANTHA_QUIET prints nothing and still watches", async (t) => {
    const host = run(t, "odd/exit.ts", { SAMANTHA_QUIET: "1" });
    assert.equal(await host.exit(), 0);
    assert.equal(host.stderr, "");
    assert.ok(host.journal().length >= 2);
  });

  await t.test("a refused key is one line, and the program runs on", async (t) => {
    const model = await new ScriptedModel({ refuse: [401, "Incorrect API key provided"] }).start(t);
    const host = act(t, "game/game.ts", model, { GAME_SECONDS: 2 });
    await host.until(/cognition unavailable at startup: OpenAI API returned HTTP 401: Incorrect API key/);
    assert.match(String((await host.say("hi")).reply), /^Cognition is unavailable/);
    assert.equal(await host.exit(), 0);
  });

  await t.test("a program under a debugger is never paused", async (t) => {
    const model = await new ScriptedModel(
      planner(
        plan(
          "",
          operation("set", "module:game.ts::odds", { value: 200 }),
          operation("set", "module:game.ts::Alien/speed", { value: 1 }),
        ),
      ),
    ).start(t);
    const host = act(t, "game/game.ts", model, { NODE_OPTIONS: "--inspect=127.0.0.1:0" });
    await host.until(/cold-start analysis ready/);
    const { reply } = await host.say("faster");
    assert.match(String(reply), /✗ set .*odds: a debugger is attached to this process/);
    assert.match(String(reply), /✓ set .*Alien\/speed/);
  });
});

test("autonomy and the host's own UI", parallel, async (t) => {
  await t.test("a miss line applies the first move; an unmet target reaches the model", async (t) => {
    const model = await new ScriptedModel({
      plan: ({ context }) =>
        /first move/.test(String(context.operator_request))
          ? plan("Slower.", operation("set", "exposed:speed", { value: 2 }))
          : plan("Slower still.", operation("set", "exposed:speed", { value: 1 })),
    }).start(t);
    const host = act(t, "odd/ui.ts", model, {
      SAMANTHA_AUTONOMY: "goal", SAMANTHA_AUTONOMY_TRIGGER: "speed=3",
    });
    await host.until(/tick speed=2/);
    await host.until(/UI acted: Applied runtime intervention/);
    const { context } = model.requests.find((request) => request.kind === "plan")!;
    assert.deepEqual((context.operator_intent as Row).current_goal, "the player has fun");
    const [knob] = context.declared_knobs as Row[];
    assert.deepEqual([knob!.name, knob!.bounds, knob!.start], ["speed", [1, 9], 3]);
  });

  await t.test("goal() and expose() called right after the import are not lost", async (t) => {
    const host = run(t, "odd/ui.ts", {});
    await host.until(/UI info: attach: samantha --pid/);
    const { reply } = await host.say("/goal");
    assert.equal(reply, "Current goal: the player has fun");
    const ledger = JSON.parse(fs.readFileSync(path.join(host.stateFolder(), "ledger.json"), "utf8")) as Row;
    assert.deepEqual(ledger, { speed: { state: "declared", bounds: [1, 9] } });
  });
});
