import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";

import { resolveConfig } from "../dist/config.js";
import { discoverProject } from "../dist/identity.js";
import { protectedReason } from "../dist/ledger.js";
import { runtimeDir } from "../dist/runtime-dir.js";
import { Journal, redact, runStamp, toJson } from "../dist/state.js";
import { temporaryFolder } from "./helpers.ts";

const ACT = { SAMANTHA: "act", SAMANTHA_AUTONOMY: "goal" };

test("the defaults: advise mode, no budgets, a cap on act rounds, no autonomy", (t) => {
  const folder = temporaryFolder(t);
  const config = resolveConfig(folder, {}, folder);
  assert.equal(config.mode, "advise");
  assert.equal(config.apiKey, null);
  assert.equal(config.autonomy, "off");
  assert.deepEqual(
    [config.maxWakesPerHour, config.tokenBudgetPerDay, config.flagBudget, config.llmTimeout],
    [0, 0, 0, 0],
  );
  assert.equal(config.actMaxRounds, 12);
  assert.deepEqual(config.warnings, []);
});

test("a .env file gives the key and the settings, and nothing else", (t) => {
  const folder = temporaryFolder(t);
  const file = path.join(folder, ".env");
  fs.writeFileSync(
    file,
    "# a comment\nexport OPENAI_API_KEY=sk-from-file # the key\nSAMANTHA_GOAL='win # it'\n" +
      'SAMANTHA_MODEL="other"\nDATABASE_URL=postgres://private\nnot a setting\n',
  );
  const config = resolveConfig(folder, {}, folder);
  assert.equal(config.apiKey, "sk-from-file");
  assert.equal(config.keySource, file);
  assert.equal(config.goal, "win # it");
  assert.equal(config.model, "other");
  assert.equal(process.env.DATABASE_URL, undefined);
});

test("the environment wins over the project's .env, which wins over the working folder's", (t) => {
  const [root, cwd] = [temporaryFolder(t), temporaryFolder(t)];
  fs.writeFileSync(path.join(root, ".env"), "SAMANTHA_GOAL=root\nSAMANTHA_MODEL=root\n");
  fs.writeFileSync(
    path.join(cwd, ".env"), "SAMANTHA_GOAL=cwd\nSAMANTHA_MODEL=cwd\nOPENAI_API_KEY=cwd\n",
  );
  const config = resolveConfig(root, { SAMANTHA_GOAL: "environment" }, cwd);
  assert.deepEqual([config.goal, config.model, config.apiKey], ["environment", "root", "cwd"]);
});

test(".env files in parent folders are not read", (t) => {
  const parent = temporaryFolder(t);
  fs.writeFileSync(path.join(parent, ".env"), "OPENAI_API_KEY=parent\n");
  const child = path.join(parent, "child");
  fs.mkdirSync(child);
  assert.equal(resolveConfig(child, {}, child).apiKey, null);
});

test("an Anthropic key is not used as an OpenAI key", (t) => {
  const folder = temporaryFolder(t);
  assert.equal(resolveConfig(folder, { ANTHROPIC_API_KEY: "x" }, folder).apiKey, null);
});

test("malformed settings fall back with a warning", (t) => {
  const folder = temporaryFolder(t);
  const config = resolveConfig(
    folder,
    {
      ...ACT,
      SAMANTHA_ACT_MAX_ROUNDS: "many",
      SAMANTHA_FLAG_BUDGET: "1.5",
      SAMANTHA_AUTONOMY_DWELL: "1",
      SAMANTHA_AUTONOMY_TRIGGER: "(",
    },
    folder,
  );
  assert.equal(config.actMaxRounds, 12);
  assert.equal(config.flagBudget, 0);
  assert.equal(config.autonomyDwell, 30);
  assert.equal(config.autonomyTrigger, null);
  assert.equal(config.warnings.length, 4);
  assert.match(config.warnings.join("\n"), /ignoring SAMANTHA_ACT_MAX_ROUNDS='many'/);
  assert.match(config.warnings.join("\n"), /SAMANTHA_AUTONOMY_TRIGGER='\(' is not a valid/);
});

test("miss and slack patterns need act mode with goal autonomy", (t) => {
  const folder = temporaryFolder(t);
  const patterns = { SAMANTHA_AUTONOMY_TRIGGER: "LATE", SAMANTHA_AUTONOMY_SLACK: "EARLY" };
  const act = resolveConfig(folder, { ...ACT, ...patterns }, folder);
  assert.deepEqual([act.autonomyTrigger, act.autonomySlack, act.triggerDwell], ["LATE", "EARLY", 15]);
  const advise = resolveConfig(folder, { ...patterns, SAMANTHA_AUTONOMY: "maybe" }, folder);
  assert.deepEqual([advise.autonomyTrigger, advise.autonomySlack], [null, null]);
  assert.equal(advise.autonomy, "off");
  assert.equal(advise.warnings.length, 3);
});

test("the project is the nearest folder with .git or package.json", (t) => {
  const folder = temporaryFolder(t);
  const source = path.join(folder, "src", "deep");
  fs.mkdirSync(source, { recursive: true });
  const entry = path.join(source, "main.ts");
  fs.writeFileSync(entry, "");
  assert.equal(discoverProject(entry).root, source);
  fs.writeFileSync(path.join(folder, "package.json"), "{}");
  const project = discoverProject(entry);
  assert.equal(project.root, folder);
  assert.match(project.key, /^[0-9a-f]{16}$/);
});

test("protected names are whole path segments", () => {
  assert.match(protectedReason("module:eval.ts::x")!, /matched 'eval'/);
  assert.ok(protectedReason("exposed:random/seed"));
  assert.ok(protectedReason('module:data.ts::splits/"eval-split"'));
  assert.equal(protectedReason("module:retrieval.ts::contest"), null);
});

test("secrets are redacted before the journal is written", (t) => {
  assert.deepEqual(redact({ a: ["api_key=abc", "Bearer abc.def"], b: "sk-abcdefghijk" }), {
    a: ["api_key=[REDACTED]", "[REDACTED]"],
    b: "[REDACTED]",
  });
  const journal = new Journal(temporaryFolder(t), "run");
  journal.write("chat", { text: "password: hunter2" });
  for (let index = 0; index < 300; index += 1) journal.write("observation", { index });
  journal.close();
  const rows = fs.readFileSync(journal.path, "utf8").trim().split("\n");
  assert.equal(rows.length, 301);
  assert.doesNotMatch(rows[0]!, /hunter2/);
  assert.equal(fs.statSync(journal.path).mode & 0o777, 0o600);
  // A burst of metric rows does not evict the conversation.
  assert.equal(journal.recent(10, "chat").length, 1);
  assert.equal(journal.recent(50).at(-1)!.index, 299);
});

test("JSON keeps NaN and infinity visible, and run ids sort by time", () => {
  assert.equal(toJson([NaN, -Infinity, 1n]), '["NaN","-Infinity","1"]');
  assert.equal(runStamp(new Date("2026-01-02T03:04:05.678Z")), "20260102T030405Z");
});

test("the socket folder falls back when the path is too long for a socket", (t) => {
  const { XDG_RUNTIME_DIR } = process.env;
  t.after(() => {
    if (XDG_RUNTIME_DIR === undefined) delete process.env.XDG_RUNTIME_DIR;
    else process.env.XDG_RUNTIME_DIR = XDG_RUNTIME_DIR;
  });
  process.env.XDG_RUNTIME_DIR = "/run/user/1";
  assert.equal(runtimeDir(), "/run/user/1/samantha");
  process.env.XDG_RUNTIME_DIR = `/tmp/${"x".repeat(90)}`;
  assert.equal(runtimeDir(), `/tmp/samantha-${process.getuid!()}/samantha`);
});
