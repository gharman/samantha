/** Deterministic watchers over bounded telemetry. */

import type { MetricStore } from "./metrics.js";

export interface WakeEvent {
  sentinel: "log-novelty" | "nan-inf" | "stall" | "gap";
  evidence: Record<string, unknown>;
  /** Epoch seconds. */
  at: number;
}

export class Sentinels {
  private readonly seenTemplates = new Set<string>();
  // Sentinel and series -> when it last fired. Each fires once, unless rearm names
  // its sentinel: then it fires again that many seconds later.
  private readonly fired = new Map<string, number>();
  private readonly metrics: MetricStore;
  private readonly rearm: Record<string, number>;
  private readonly now: () => number;

  constructor(
    metrics: MetricStore,
    rearm: Record<string, number> = {},
    now: () => number = () => Date.now() / 1000,
  ) {
    this.metrics = metrics;
    this.rearm = rearm;
    this.now = now;
  }

  inspectLine(text: string): WakeEvent[] {
    if (!/\b(?:ERROR|WARNING)\b/i.test(text)) return [];
    const template = text.toLowerCase().replace(/(?:0x)?[0-9a-f]{4,}|\d+/g, "#");
    if (this.seenTemplates.has(template)) return [];
    this.seenTemplates.add(template);
    return this.once([this.event("log-novelty", { line: text, template })]);
  }

  inspectMetrics(names: Iterable<string> = this.metrics.series.keys()): WakeEvent[] {
    const events: WakeEvent[] = [];
    for (const name of names) {
      const values = this.metrics.series.get(name);
      if (!values?.length) continue;
      const window = values.slice(-25);
      const last = window.at(-1)!;
      if (window.some((value) => !Number.isFinite(value))) {
        events.push(this.event("nan-inf", { series: name, values: window.slice(-3) }));
      }
      const reference = this.metrics.references.get(name);
      const full = window.length >= 20;
      const gap =
        reference !== undefined &&
        full &&
        reference - last > 0.05 &&
        Math.abs(last - window[0]!) < 0.005;
      // A flat series below its target is one problem: the gap wake covers it, so
      // it does not also cost a stall wake (and a model call).
      if (!gap && full && Math.max(...window) - Math.min(...window) < 1e-6) {
        events.push(this.event("stall", { series: name, window }));
      }
      if (gap) {
        const evidence: Record<string, unknown> = { series: name, value: last, reference };
        const line = this.metrics.lastLine.get(name);
        if (line) evidence.line = line;
        events.push(this.event("gap", evidence));
      }
    }
    return this.once(events);
  }

  private event(
    sentinel: WakeEvent["sentinel"],
    evidence: Record<string, unknown>,
  ): WakeEvent {
    return { sentinel, evidence, at: this.now() };
  }

  private once(events: WakeEvent[]): WakeEvent[] {
    return events.filter((event) => {
      const { series, template } = event.evidence;
      const key = `${event.sentinel}:${String(series ?? template ?? "")}`;
      const last = this.fired.get(key);
      const after = this.rearm[event.sentinel];
      if (last !== undefined && (after === undefined || event.at - last < after)) {
        return false;
      }
      this.fired.set(key, event.at);
      return true;
    });
  }
}

/** Sentinel events that end an until_failure intervention. */
export function isFailure(event: WakeEvent): boolean {
  if (event.sentinel === "nan-inf") return true;
  return (
    event.sentinel === "log-novelty" &&
    /\b(ERROR|CRITICAL|Uncaught|Exception)\b/.test(String(event.evidence.line ?? ""))
  );
}
