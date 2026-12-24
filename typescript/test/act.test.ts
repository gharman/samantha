import assert from "node:assert/strict";
import childProcess from "node:child_process";
import fs from "node:fs";
import { createRequire } from "node:module";
import test from "node:test";
import vm from "node:vm";

import { decodeOperations } from "../dist/controller.js";
import type { Description } from "../dist/graph.js";
import type { Group } from "../dist/operator.js";
import { operation, plan, sleep, type Row } from "./helpers.ts";
import { parts, type Parts } from "./local.ts";

/** Run operations the way a model's plan does; one group. */
function execute({ controller }: Parts, lifetime: string, ...rows: Row[]): Promise<Group> {
  return controller.runtime.execute("test", decodeOperations(rows), lifetime);
}

const details = (group: Group): string[] => group.results.map((r) => `${r.ok} ${r.detail}`);

test("a set through every kind of path is verified and revertible", async (t) => {
  const all = parts(t);
  class Ship {
    static speed = 5;
    fuel = 10;
  }
  const scope = {
    lives: 3, ship: new Ship(), Ship, table: new Map([["a", 1]]), list: [1, 2], config: { deep: { x: 1 } },
  };
  all.host.module("game.ts", scope, [Ship]);
  const sets: [string, number][] = [
    ["lives", 9], ["ship/fuel", 99], ["Ship/speed", 50], ['table/"a"', 10], ["list/[1]", 20], ["config/deep/x", 7],
  ];
  const group = await execute(
    all, "process",
    ...sets.map(([path, value]) => operation("set", `module:game.ts::${path}`, { value })),
  );
  assert.deepEqual(details(group), sets.map(() => "true assignment verified"));
  const state = () => [
    scope.lives, scope.ship.fuel, Ship.speed, scope.table.get("a"), scope.list[1], scope.config.deep.x,
  ];
  assert.deepEqual(state(), [9, 99, 50, 10, 20, 7]);
  assert.equal(await all.runtime.revert(group.id), true);
  assert.deepEqual(state(), [3, 10, 5, 1, 2, 1]);
  assert.equal(await all.runtime.revert(group.id), false); // only once
});

test("an assignment that would not hold is reported, not claimed", async (t) => {
  const all = parts(t);
  const frozen = Object.freeze({ x: 1 });
  const clamped = { _x: 1, get x() { return this._x; }, set x(value: number) { this._x = Math.min(value, 5); } };
  const scope = { frozen, clamped, count: 1, name: "a" };
  all.host.module("m.ts", scope);
  const group = await execute(
    all, "process",
    operation("set", "module:m.ts::frozen/x", { value: 2 }),
    operation("set", "module:m.ts::clamped/x", { value: 9 }),
    operation("set", "module:m.ts::count", { value: "9" }),
    operation("set", "module:m.ts::count", { value: null }),
    operation("set", "module:m.ts::missing", { value: 1 }),
    { ...operation("set", "module:m.ts::count"), value_json: "{broken" },
  );
  assert.deepEqual(details(group).map((text) => text.replace(/: (Expected|Unexpected).*/, "")), [
    "false TypeError: module:m.ts::frozen/x is not assignable",
    "false assignment did not persist",
    'false TypeError: "9" is not a number, as the present value is',
    "false TypeError: null is not a number, as the present value is",
    "false Error: live path not found: module:m.ts::missing",
    'false invalid value_json "{broken"',
  ]);
  assert.equal(group.status, "failed");
  assert.deepEqual([scope.count, frozen.x], [1, 1]);
});

test("declared knobs come first and their bounds are hard", async (t) => {
  const all = parts(t);
  const knobs = { speed: 1, seed: 7 };
  all.host.expose("speed", knobs, "speed", [0, 10]);
  all.host.expose("seed", knobs, "seed");
  const listed = await all.runtime.inventory("", 10);
  assert.equal(listed[0]!.path, "exposed:speed");
  const group = await execute(
    all, "process",
    operation("set", "exposed:speed", { value: 11 }),
    operation("set", "exposed:speed", { value: 10 }),
    operation("set", "exposed:seed", { value: 1 }),
  );
  assert.deepEqual(details(group), [
    "false RangeError: 11 is outside declared bounds (0, 10)",
    "true assignment verified",
    "false path is protected (matched 'seed')",
  ]);
  assert.deepEqual(knobs, { speed: 10, seed: 7 });
});

test("append and enqueue use the container's own method", async (t) => {
  const all = parts(t);
  class Queue {
    items: unknown[] = [];
    get size() {
      return this.items.length;
    }
    put(item: unknown) {
      this.items.push(item);
    }
  }
  const scope = { list: [1], set: new Set([1]), queue: new Queue(), n: 1 };
  all.host.module("m.ts", scope, [Queue]);
  const group = await execute(
    all, "process",
    operation("append", "module:m.ts::list", { value: 2 }),
    operation("append", "module:m.ts::set", { value: 2 }),
    operation("enqueue", "module:m.ts::queue", { value: { job: 1 } }),
    operation("append", "module:m.ts::n", { value: 2 }),
  );
  assert.deepEqual(group.results.map((r) => r.ok), [true, true, true, false]);
  assert.deepEqual([scope.list, [...scope.set], scope.queue.items], [[1, 2], [1, 2], [{ job: 1 }]]);
});

test("a call binds arguments by name, passes live objects, and awaits promises", async (t) => {
  const all = parts(t);
  class Api {
    prefix = "sent";
    async send(user: Row, { subject = "none", body = "" } = {}) {
      await sleep(5);
      return `${this.prefix} ${user.name} ${subject} ${body}`;
    }
  }
  const scope = { api: new Api(), user: { name: "Ada" }, fail: () => { throw new Error("no"); } };
  all.host.module("m.ts", scope, [Api]);
  const group = await execute(
    all, "process",
    operation("call", "module:m.ts::api/send", {
      args: [{ $ref: "module:m.ts::user" }], kwargs: { body: "hi" },
    }),
    operation("call", "module:m.ts::api/send", { kwargs: { nobody: 1 } }),
    operation("call", "module:m.ts::fail"),
  );
  assert.equal(group.results[0]!.value, "sent Ada none hi");
  assert.deepEqual(details(group).slice(1), [
    "false TypeError: callable has no argument named nobody", "false Error: no",
  ]);
});

test("ways to run new code are barred, also behind another name", async (t) => {
  const all = parts(t);
  const scope = {
    run: eval, make: Function, make2: Object.getPrototypeOf(async () => {}).constructor,
    sh: childProcess.exec, script: vm.runInThisContext, load: createRequire(import.meta.url), fine: Math.max,
  };
  all.host.module("m.ts", scope);
  const names = Object.keys(scope);
  const group = await execute(
    all, "process",
    ...names.map((name) => operation("call", `module:m.ts::${name}`, { args: ["1"] })),
  );
  assert.deepEqual(group.results.map((r) => r.ok), names.map((name) => name === "fine"));
  assert.match(group.results[0]!.detail, /barred execution primitive/);
});

test("an interceptor changes only matching calls and is removed by revert", async (t) => {
  const all = parts(t);
  class Bot {
    say(to: string, { text = "", tags = [] as string[] } = {}) {
      return `${to}: ${text} [${tags.join()}]`;
    }
  }
  const bot = new Bot();
  all.host.module("m.ts", { bot, Bot }, [Bot]);
  const group = await execute(
    all, "process",
    operation("intercept", "module:m.ts::Bot/prototype/say", {
      value: {
        when: { to: "Ada" },
        when_contains: { text: "hel" },
        argument_replace: { text: { hello: "good day" } },
        result_replace: { "Ada:": "Countess:" },
        receipt: "changed: {result}",
      },
    }),
  );
  assert.deepEqual(details(group), ["true installed process argument interceptor"]);
  assert.equal(bot.say("Ada", { text: "hello" }), "Countess: good day []");
  assert.equal(bot.say("Bob", { text: "hello" }), "Bob: hello []");
  assert.equal(bot.say("Ada", { text: "bye" }), "Ada: bye []");
  assert.deepEqual(
    all.host.drainNotes().map((note) => note.type === "receipt" && note.text),
    ['changed: "Countess: good day []"'],
  );
  await all.runtime.revert(group.id);
  assert.equal(bot.say("Ada", { text: "hello" }), "Ada: hello []");
});

test("argument merges, overrides, and promise results", async (t) => {
  const all = parts(t);
  const scope = {
    send: async (message: { to: string[]; urgent?: boolean }, retries = 0) => ({ message, retries, ok: false }),
  };
  all.host.module("m.ts", scope);
  await execute(
    all, "process",
    operation("intercept", "module:m.ts::send", {
      kwargs: { retries: 3 },
      value: {
        argument_update: { message: { urgent: true } },
        argument_append: { message: { to: "Bob" } },
        result_update: { ok: true },
      },
    }),
  );
  const mine = { to: ["Ada"] };
  assert.deepEqual(await scope.send(mine), {
    message: { to: ["Ada", "Bob"], urgent: true }, retries: 3, ok: true,
  });
  assert.deepEqual(mine, { to: ["Ada"] }); // the caller's own object is untouched
});

test("a one-shot interceptor works once, also through an earlier reference", async (t) => {
  const all = parts(t);
  const owner = { greet: (name: string) => `hi ${name}` };
  all.host.module("m.ts", { owner });
  const { greet } = owner;
  await execute(
    all, "one_shot",
    operation("intercept", "module:m.ts::owner/greet", { kwargs: { name: "you" }, lifetime: "one_shot" }),
  );
  const wrapped = owner.greet;
  assert.deepEqual([owner.greet("Ada"), owner.greet("Ada"), wrapped("Ada")], ["hi you", "hi Ada", "hi Ada"]);
  assert.equal(owner.greet, greet);
});

test("until_failure ends with the first error through it, or with a failure signal", async (t) => {
  const all = parts(t);
  const scope = { risky: (x: number) => { if (x > 5) throw new Error("too big"); return x; }, x: 1 };
  all.host.module("m.ts", scope);
  const { risky } = scope;
  const group = await execute(
    all, "until_failure",
    operation("intercept", "module:m.ts::risky", { kwargs: { x: 9 }, lifetime: "until_failure" }),
  );
  assert.throws(() => scope.risky(1), /too big/);
  const note = all.host.drainNotes().find((item) => item.type === "failed");
  assert.equal(note?.type === "failed" && note.group, group.id);

  await execute(all, "until_failure", operation("set", "module:m.ts::x", { value: 2 }));
  await execute(all, "process", operation("set", "module:m.ts::x", { value: 3 }));
  assert.equal((await all.runtime.onFailure("nan-inf: loss")).length, 2);
  assert.equal(scope.risky, risky);
  assert.equal(scope.x, 1);
  assert.equal(all.runtime.revertible().length, 1);
  assert.equal(all.around.journal.recent(10, "revert").length, 2);
});

test("a temporary change ends by itself", async (t) => {
  const all = parts(t);
  const scope = { x: 1 };
  all.host.module("m.ts", scope);
  await execute(all, "temporary", operation("set", "module:m.ts::x", { value: 2, duration_s: 0.05 }));
  assert.equal(scope.x, 2);
  assert.equal(all.runtime.summaries()[0]!.expires_in_s, 0);
  await sleep(150);
  assert.equal(scope.x, 1);
  assert.match(all.messages.at(-1)!.text, /^reverted intervention .* temporary \(0.05s\) elapsed$/);
});

test("revert through a plan: the last change, or one by its id", async (t) => {
  const all = parts(t);
  const scope = { x: 1, y: 1 };
  all.host.module("m.ts", scope);
  const first = await execute(all, "process", operation("set", "module:m.ts::x", { value: 2 }));
  await execute(all, "process", operation("set", "module:m.ts::y", { value: 2 }));
  await execute(all, "process", operation("revert", "last"));
  assert.deepEqual(scope, { x: 2, y: 1 });
  await execute(all, "process", operation("revert", first.id));
  assert.deepEqual(scope, { x: 1, y: 1 });
  const none = await execute(all, "process", operation("revert", "last"));
  assert.deepEqual(details(none), ["false no active intervention matches"]);
});

test("a revert that fails says what is left, and can be tried again", async (t) => {
  const all = parts(t);
  const scope = { box: { x: 1 } as Row };
  const { box } = scope;
  all.host.module("m.ts", scope);
  const group = await execute(all, "process", operation("set", "module:m.ts::box/x", { value: 2 }));
  Object.defineProperty(box, "x", { writable: false });
  const failed = await execute(all, "process", operation("revert", "last"));
  assert.deepEqual(details(failed), [
    "false revert failed: module:m.ts::box/x: TypeError: module:m.ts::box/x rejected the assignment",
  ]);
  Object.defineProperty(box, "x", { writable: true });
  assert.equal(await all.runtime.revert(group.id), true);
  assert.equal(box.x, 1);
});

test("an output rewrite is registered, reported as unverified, and removed by revert", async (t) => {
  const all = parts(t);
  const group = await execute(
    all, "process",
    operation("rewrite_output", null, { value: { match: "a", replace: "b" } }),
    operation("rewrite_output", null, { value: { replace: "b" } }),
  );
  assert.deepEqual(group.results.map((r) => [r.ok, r.verified]), [[true, false], [false, false]]);
  const [rule] = group.rewrites;
  assert.equal(await all.runtime.revert(group.id), true);
  assert.equal(all.host.taps.removeRewrite(rule!), false);
});

// --- the map ---------------------------------------------------------------------

test("mapping runs no host code and survives hostile objects", async (t) => {
  const all = parts(t);
  let touched = 0;
  const trap = new Proxy({}, { get: () => (touched += 1), ownKeys: () => ((touched += 1), []) });
  const lazy = { get value() { return (touched += 1); } };
  const cycle: Row = {};
  cycle.self = cycle;
  const { proxy, revoke } = Proxy.revocable({}, {});
  revoke();
  all.host.module("m.ts", { trap, lazy, cycle, proxy, big: 10n, sym: Symbol("s"), date: new Date(0) });
  const listed = await all.runtime.inventory("", 100);
  assert.equal(touched, 0);
  const types = Object.fromEntries(listed.map((item) => [item.path.split("::")[1], item.type]));
  assert.deepEqual(types, {
    trap: "Proxy", lazy: "Object", "lazy/value": "getter", cycle: "Object", "cycle/self": "Object",
    proxy: "Proxy", big: "bigint", sym: "symbol", date: "Date",
  });
  const read = await execute(all, "process", operation("inspect", "module:m.ts::cycle/self"));
  assert.equal((read.results[0]!.value as Description).same_object_as, "module:m.ts::cycle");
});

test("a shared object is reachable by every name, also after its first root is gone", async (t) => {
  const all = parts(t);
  const shared = { x: 1 };
  all.host.module("m.ts", { a: shared, b: shared });
  all.host.agent.graph.frames.push({ prefix: "frame:m.ts:main:0", scope: { local: shared } });
  await all.runtime.inventory("", 10);
  await all.runtime.release(); // the function returned
  const group = await execute(
    all, "process",
    operation("set", "module:m.ts::b/x", { value: 2 }),
    operation("set", "frame:m.ts:main:0::local/x", { value: 3 }),
  );
  assert.deepEqual(group.results.map((r) => [r.ok, r.path]), [
    [true, "module:m.ts::a/x"], [true, "module:m.ts::a/x"],
  ]);
  assert.equal(shared.x, 3);
});

test("an instance found on the heap is listed, and is not kept alive", async (t) => {
  const all = parts(t);
  class Unit {
    hp = 5;
    _secret = 1;
    heal(by: number) {
      this.hp += by;
    }
  }
  const unit = new Unit();
  const { graph } = all.host.agent;
  graph.projectClasses.add(Unit);
  graph.addInstances([unit]);
  graph.addInstances([unit]);
  const paths = (await all.runtime.inventory("", 10)).map((item) => item.path);
  assert.deepEqual(paths, ["object:Unit:0", "object:Unit:0/hp", "object:Unit:0/_secret", "object:Unit:0/heal"]);
  await execute(all, "process", operation("call", "object:Unit:0/heal", { args: [3] }));
  assert.equal(unit.hp, 8);
});

test("the request's own words rank the map, and a search returns only matches", async (t) => {
  const all = parts(t);
  const scope: Row = Object.fromEntries(Array.from({ length: 50 }, (_, i) => [`other${i}`, i]));
  scope.alienSpeed = 13;
  all.host.module("m.ts", scope);
  const [first] = await all.runtime.inventory("can you make the alien slower please", 5);
  assert.equal(first!.path, "module:m.ts::alienSpeed");
  const group = await execute(
    all, "process", { ...operation("search", null), query: "alien" }, { ...operation("search", null), query: "" },
  );
  assert.deepEqual(group.results.map((r) => (r.value as unknown[]).length), [1, 0]);
});

// --- the planner's turns -----------------------------------------------------------

test("a change is answered with the receipt and an answer that saw the results", async (t) => {
  const all = parts(t);
  const scope = { x: 1 };
  all.host.module("m.ts", scope);
  all.model.plans = [plan("Setting x.", operation("set", "module:m.ts::x", { value: 2 }))];
  all.model.replies = ["x is 2 now."];
  all.around.journal.write("chat", { direction: "in", text: "earlier words" });
  all.around.activity.push({ source: "stdout", text: "score 1", metrics: [] });
  const reply = await all.controller.handle("raise x");
  assert.match(
    reply,
    /^Applied runtime intervention \w+ \(process\):\n✓ set module:m.ts::x: assignment verified → 2\n\nx is 2 now\.$/,
  );
  const [context] = all.model.contexts();
  assert.equal(context!.operator_request, "raise x");
  assert.deepEqual(context!.recent_process_activity, ["score 1"]);
  assert.match(JSON.stringify(context!.recent_chat), /earlier words/);
  const final = all.model.prompts.at(-1)!;
  assert.equal(final.kind, "chat");
  assert.match(final.prompt, /assignment verified/);
});

test("a read continues the planning with its result", async (t) => {
  const all = parts(t);
  all.host.module("m.ts", { x: 1 });
  all.model.plans = [
    plan("Looking.", operation("inspect", "module:m.ts::x")),
    { reply: "x is 1.", operations: [] },
  ];
  assert.equal(await all.controller.handle("what is x?"), "x is 1.");
  const [, second] = all.model.contexts();
  assert.match(JSON.stringify(second!.prior_tool_results), /inspected live path/);
});

test("repeated reads and endless reads both stop", async (t) => {
  const all = parts(t, { actMaxRounds: 3 });
  const scope = { x: 1 };
  all.host.module("m.ts", scope);
  all.model.plans = [plan("", operation("inspect", "module:m.ts::x"))];
  assert.match(await all.controller.handle("look"), /kept re-reading/);
  assert.equal(all.model.count("plan"), 2);
  all.model.plans = [() => ((scope.x += 1), plan("", operation("inspect", "module:m.ts::x")))];
  assert.match(await all.controller.handle("look"), /inspection limit \(3\)/);
  assert.equal(all.model.count("plan"), 5);
});

test("a failed plan falls back to plain conversation, and says that nothing ran", async (t) => {
  const all = parts(t);
  all.model.plans = [new Error("overloaded")];
  assert.equal(await all.controller.handle("help"), "fake reply");
  assert.match(all.model.prompts.at(-1)!.prompt, /no action ran/);
  assert.match(all.messages.at(-1)!.text, /act planning failed: overloaded/);
});

test("the names in the directives rank the map for a request that names nothing", async (t) => {
  const all = parts(t);
  fs.writeFileSync(
    `${all.around.state}/source-inventory.json`,
    JSON.stringify({
      entry: "m.ts", files: {}, directives: ["goal: have fun", "you may change MAX_LIVES"],
    }),
  );
  const scope: Row = Object.fromEntries(Array.from({ length: 400 }, (_, i) => [`other${i}`, i]));
  scope.MAX_LIVES = 3;
  all.host.module("m.ts", scope);
  await all.controller.handle("help");
  const [context] = all.model.contexts();
  assert.equal((context!.live_paths as Description[]).length, 300);
  assert.equal((context!.live_paths as Description[])[0]!.path, "module:m.ts::MAX_LIVES");
  assert.deepEqual(context!.operator_intent, { current_goal: "have fun", standing_goals: [] });
});

test("open findings reach the planner, clipped", async (t) => {
  const all = parts(t);
  all.controller.openFlags = () => [{ id: "f1", evidence: "x".repeat(5_000) }];
  for (let index = 0; index < 8; index += 1) all.around.journal.write("question", { index });
  await all.controller.handle("help");
  const findings = all.model.contexts()[0]!.open_findings as Row[];
  assert.equal(findings.length, 6);
  assert.equal(String(findings[0]!.evidence).length, 2_003);
});
