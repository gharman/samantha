/** Samantha's own thread: she observes, thinks, talks, and asks the host to change. */

import fs from "node:fs";
import path from "node:path";
import { workerData } from "node:worker_threads";

import { Bridge } from "./bridge.js";
import { ChatServer } from "./chat.js";
import { Cognition } from "./cognition.js";
import { message } from "./config.js";
import { directiveGoal, type Surroundings } from "./context.js";
import { ActController } from "./controller.js";
import { Ledger } from "./ledger.js";
import { OpenAIModel } from "./llm.js";
import { Log } from "./log.js";
import { MetricStore } from "./metrics.js";
import { RuntimeOperator } from "./operator.js";
import { Probe } from "./probe.js";
import { BACKLOG, FINISHED, type FromHost, type ResidentData } from "./protocol.js";
import { runtimeDir } from "./runtime-dir.js";
import { isFailure, Sentinels } from "./sentinels.js";
import { readSource } from "./source.js";
import { Journal, push, saveJson } from "./state.js";

const data = workerData as ResidentData;
const { config, root, key, state, entry, port, events } = data;
const slots = new Int32Array(data.shared);

const log = new Log(config.logLevel, (note) => events.postMessage(note));
process.on("unhandledRejection", (error) => log.warning(`internal error: ${message(error)}`));

for (const warning of config.warnings) log.warning(warning);
const journal = new Journal(state);
const ledger = new Ledger(path.join(state, "ledger.json"));
const autonomous = config.mode === "act" && config.autonomy === "goal";
const thinks = config.apiKey !== null && (config.mode === "advise" || config.mode === "act");

const probe = new Probe(root, !data.debuggerAttached);
let eyes: Probe | null = null;
try {
  probe.connect();
  eyes = probe;
} catch (error) {
  if (config.mode === "act") {
    log.warning(`live map limited to declared knobs: ${message(error)}`);
  }
}
const bridge = new Bridge(port, probe.ring);

const around: Surroundings = {
  config, root, state, journal, log, host: bridge, activity: [], quietUntil: 0,
};
const metrics = new MetricStore();
// An unmet target keeps waking cognition, so a nudge that fell short (or a turn that
// failed) gets another act turn after the dwell.
const sentinels = new Sentinels(metrics, autonomous ? { gap: config.autonomyDwell } : {});
const trigger = config.autonomyTrigger ? new RegExp(config.autonomyTrigger) : null;
const slack = config.autonomySlack ? new RegExp(config.autonomySlack) : null;

let cognition: Cognition | null = null;
let actuator: ActController | null = null;
if (thinks) {
  const model = new OpenAIModel(config.apiKey!, config.model, config.baseUrl, config.llmTimeout);
  if (config.mode === "act") {
    actuator = new ActController(around, model, new RuntimeOperator(bridge, eyes, journal, log));
  }
  cognition = new Cognition(around, model, actuator);
}

function observe(source: string, text: string): void {
  const found = metrics.ingest(text);
  push(around.activity, { source, text: text.slice(0, 2_000), metrics: found }, 200);
  if (found.length) journal.write("observation", { source, payload: { text, metrics: found } });
  // Miss and slack lines go past the wake queue, so a wake's model call in progress
  // does not hold them up.
  if (trigger?.test(text)) cognition?.onTrigger();
  if (slack?.test(text)) {
    cognition?.onSlack().catch((error: unknown) => log.warning(`slack line: ${message(error)}`));
  }
  const wakes = [
    ...sentinels.inspectLine(text),
    ...sentinels.inspectMetrics(new Set(found.map((item) => item.series))),
  ];
  for (const event of wakes) {
    journal.write("observation", {
      source: "sentinel",
      payload: { sentinel: event.sentinel, evidence: event.evidence },
    });
    if (isFailure(event)) {
      actuator?.runtime
        .onFailure(`${event.sentinel}: ${String(event.evidence.line ?? event.evidence.series)}`)
        .catch((error: unknown) => log.warning(`revert failed: ${message(error)}`));
    }
    cognition?.submit(event);
  }
}

const chat = new ChatServer(around, key, cognition, runtimeDir());
let finished = false;

function finish(): void {
  if (finished) return;
  finished = true;
  try {
    chat.stop();
    journal.close();
    probe.close();
  } finally {
    Atomics.store(slots, FINISHED, 1);
    Atomics.notify(slots, FINISHED);
  }
}

port.on("message", (note: FromHost) => {
  if (note.type === "line") {
    Atomics.sub(slots, BACKLOG, 1);
    if (!finished) observe(note.source, note.text);
  } else if (bridge.accept(note)) {
    return;
  } else if (note.type === "expose") {
    ledger.register(note.name, note.bounds);
  } else if (note.type === "goal") {
    config.goal = note.text;
    journal.write("chat", { direction: "api", text: note.text });
  } else if (note.type === "event") {
    journal.write("observation", { source: "api", payload: note.text });
  } else if (note.type === "silence") {
    around.quietUntil = note.until;
  } else if (note.type === "receipt") {
    log.info(`operator receipt: ${note.text}`);
  } else if (note.type === "failed") {
    void actuator?.runtime.autoRevert(note.group, note.detail);
  } else if (note.type === "exit") {
    finish();
  }
});

function inventorySource(): void {
  if (!entry) return;
  try {
    const inventory = readSource(entry, root);
    saveJson(path.join(state, "source-inventory.json"), inventory);
    const files = Object.values(inventory.files);
    const { directives } = inventory;
    const purpose =
      config.goal ??
      files.find((file) => file.docstring)?.docstring ??
      `Entry point ${inventory.entry}`;
    fs.writeFileSync(
      path.join(state, "model.md"),
      "# Program inventory\n\n" +
        `- Project root: ${root}\n` +
        `- Entry point: ${inventory.entry}\n` +
        `- Current purpose: ${purpose}\n` +
        `- Operator goal: ${config.goal ?? "not specified"}\n` +
        `- Daemon directives: ${directives.join("; ") || "none"}\n\n` +
        "## Entry source\n\n```typescript\n" +
        `${(inventory.files[inventory.entry]?.text ?? "").slice(0, 20_000)}\n\`\`\`\n`,
    );
    const stated = directiveGoal(directives);
    const goal = config.goal ?? (stated ? `${stated} (// daemon:)` : "not specified");
    log.info(
      `source: ${inventory.entry} · files inventoried: ${files.length} · ` +
        `goal: ${goal} · directives: ${directives.length}`,
    );
  } catch (error) {
    log.warning(`source inventory disabled: ${message(error)}`);
  }
}

if (!config.apiKey && (config.mode === "advise" || config.mode === "act")) {
  log.info("no API key; cognition dormant");
}
log.info(`resident armed · mode=${config.mode} · pid=${process.pid} · project=${key}`);
log.info(`memory: ${state}`);
journal.write("observation", { source: "boot", payload: { mode: config.mode, project: key } });
inventorySource();
for (const name of ["model.md", "goals.md"]) {
  fs.closeSync(fs.openSync(path.join(state, name), "a", 0o600));
}
log.info(
  "watching: stdout/stderr, numeric metrics, exceptions, stalls, aspiration gaps, regressions",
);
if (config.apiKey) {
  log.info(`cognition: checking OpenAI ${config.model} · credentials: ${config.keySource}`);
}
if (trigger) {
  log.info(
    `miss lines: /${trigger.source}/ · first move planned at startup · then one act turn ` +
      `per ${config.triggerDwell} s while misses continue`,
  );
}
if (slack) {
  log.info(
    `slack lines: /${slack.source}/ · each can move one declared knob back toward its ` +
      `starting value (never past it) · same ${config.triggerDwell} s dwell as miss lines`,
  );
}

try {
  await chat.start();
  log.info(`attach: samantha --pid ${process.pid}`);
} catch (error) {
  log.warning(`chat unavailable: ${message(error)}`);
}
await cognition?.start();
