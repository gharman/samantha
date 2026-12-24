import assert from "node:assert/strict";
import test from "node:test";

import { MetricStore } from "../dist/metrics.js";
import { isFailure, Sentinels } from "../dist/sentinels.js";
import { LineBuffer, StreamTaps } from "../dist/taps.js";

const values = (line: string): Record<string, number> =>
  Object.fromEntries(new MetricStore().ingest(line).map((item) => [item.series, item.value]));

test("metrics are read from ordinary log lines", () => {
  assert.deepEqual(values("step=3 loss: 0.25 acc 91%"), { step: 3, loss: 0.25 });
  assert.deepEqual(values("fidelity/rare 0.53"), { "fidelity.rare": 0.53 });
  assert.deepEqual(values("hit rate: 40%"), { "hit.rate": 0.4 });
  assert.deepEqual(values("loss=nan grad=-inf lr=1e-3"), { loss: NaN, grad: -Infinity, lr: 1e-3 });
  assert.deepEqual(values("plain words, no numbers"), {});
});

test("words that start with inf or nan are not numbers", () => {
  assert.deepEqual(values("level: info"), {});
  assert.deepEqual(values("user: nancy"), {});
});

test("a target on the line is a reference and not a series", () => {
  const metrics = new MetricStore();
  assert.deepEqual(metrics.ingest("fidelity/rare 0.53 (target 0.95)"), [
    { series: "fidelity.rare", value: 0.53, reference: 0.95 },
  ]);
  assert.equal(metrics.references.get("fidelity.rare"), 0.95);
});

test("a long token takes linear time", () => {
  const started = performance.now();
  for (const token of ["a", "a.", "ab-", "1a"]) values(token.repeat(100_000));
  assert.ok(performance.now() - started < 1_000);
});

test("a series is bounded", () => {
  const metrics = new MetricStore(10);
  for (let index = 0; index < 30; index += 1) metrics.ingest(`x=${index}`);
  assert.deepEqual([metrics.series.get("x")!.length, metrics.series.get("x")![0]], [10, 20]);
});

test("each new error template fires once", () => {
  const sentinels = new Sentinels(new MetricStore());
  assert.equal(sentinels.inspectLine("ERROR request 17 failed").length, 1);
  assert.equal(sentinels.inspectLine("ERROR request 18 failed").length, 0);
  assert.equal(sentinels.inspectLine("warning: disk is slow").length, 1);
  assert.equal(sentinels.inspectLine("all is well").length, 0);
});

test("NaN, a stall, and a gap each fire; a gap covers the stall of its series", () => {
  const metrics = new MetricStore();
  const sentinels = new Sentinels(metrics);
  metrics.ingest("loss=nan");
  assert.deepEqual(sentinels.inspectMetrics().map((event) => event.sentinel), ["nan-inf"]);
  for (let index = 0; index < 25; index += 1) {
    metrics.ingest("flat=1");
    metrics.ingest("score 0.5 (target 0.95)");
  }
  const events = sentinels.inspectMetrics(["flat", "score"]);
  assert.deepEqual(events.map((e) => [e.sentinel, e.evidence.series]), [["stall", "flat"], ["gap", "score"]]);
  assert.equal(events[1]!.evidence.line, "score 0.5 (target 0.95)");
  assert.deepEqual(sentinels.inspectMetrics(), []);
});

test("only a sentinel with a rearm time fires again", () => {
  const metrics = new MetricStore();
  for (let index = 0; index < 25; index += 1) metrics.ingest("score 0.5 (target 0.95)");
  let now = 0;
  const once = new Sentinels(metrics, {}, () => now);
  const again = new Sentinels(metrics, { gap: 60 }, () => now);
  const fired = (at: number): number[] => {
    now = at;
    return [once.inspectMetrics().length, again.inspectMetrics().length];
  };
  assert.deepEqual([fired(0), fired(59), fired(60), fired(61)], [[1, 1], [0, 0], [0, 1], [0, 0]]);
});

test("failures are NaN metrics and error lines, not warnings", () => {
  const event = (sentinel: "nan-inf" | "log-novelty" | "stall", line = "") => ({
    sentinel, evidence: { line }, at: 0,
  });
  assert.ok(isFailure(event("nan-inf")));
  assert.ok(isFailure(event("log-novelty", "ERROR Uncaught TypeError: x")));
  assert.ok(!isFailure(event("log-novelty", "WARNING slow disk")));
  assert.ok(!isFailure(event("stall")));
});

test("the line buffer joins pieces, bounds them, and samples progress bars", () => {
  const lines: string[] = [];
  const buffer = new LineBuffer((line) => lines.push(line));
  buffer.push("one\r\ntw");
  buffer.push("o\nthree");
  assert.deepEqual(lines, ["one", "two"]);
  buffer.push("\r10%");
  buffer.push("\r20%");
  assert.deepEqual(lines, ["one", "two", "10%"]);
  buffer.push("x".repeat(100_000));
  buffer.push("\n");
  assert.equal(lines.at(-1)!.length, 20_000);
});

test("the tap keeps the stream's own behaviour and gives the stream back", (t) => {
  const before = Object.getOwnPropertyDescriptor(process.stdout, "write");
  const written: unknown[] = [];
  const fake = (chunk: unknown): boolean => written.push(chunk) > 0;
  const { write } = process.stdout;
  process.stdout.write = fake as typeof write;
  const lines: string[] = [];
  const taps = new StreamTaps((source, line) => lines.push(`${source}: ${line}`));
  t.after(() => taps.stop());
  taps.start();
  try {
    const rule = taps.addRewrite("wave 1", "wave ONE", "stdout", "one_shot");
    const gone = taps.addRewrite("hello", "bye");
    assert.ok(taps.removeRewrite(gone.id));
    assert.ok(!taps.removeRewrite(gone.id));
    process.stdout.write("hello wave 1\n");
    process.stdout.write(Buffer.from("wave 1 again, caf\xe9\n", "utf8"));
    process.stdout.write("wave 1\n");
    assert.equal(rule.applications, 0); // a copy: the live rule stays on the main thread
    assert.throws(() => taps.addRewrite("a", "b", "file"), /stdout, stderr, or null/);
  } finally {
    taps.stop();
    assert.equal(process.stdout.write, fake);
    if (before) Object.defineProperty(process.stdout, "write", before);
    else delete (process.stdout as { write?: unknown }).write;
  }
  assert.deepEqual(lines, [
    "stdout: hello wave ONE", "stdout: wave 1 again, caf\xe9", "stdout: wave 1",
  ]);
  assert.equal(written[0], "hello wave ONE\n");
});
