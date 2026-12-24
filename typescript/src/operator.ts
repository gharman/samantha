/** Audited runtime operations in groups, with lifetimes and undo. */

import { randomUUID } from "node:crypto";

import { message } from "./config.js";
import type { Description } from "./graph.js";
import type { Log } from "./log.js";
import type { Knob, Operation, OperationResult, PendingBinding } from "./protocol.js";
import type { Journal } from "./state.js";
import type { RewriteRule } from "./taps.js";

/** Requests to the agent on the host's main thread (bridge.ts). */
export interface Host {
  call<T>(method: string, ...args: unknown[]): Promise<T>;
}

/** What the inspector adds (probe.ts); null when it is not available. */
export interface Eyes {
  survey(): Promise<void>;
  refreshModules(): Promise<void>;
  assign(pending: PendingBinding["pending"]): Promise<string | null>;
}

const DEFAULT_TEMPORARY_S = 120;

export interface Group {
  id: string;
  intent: string;
  lifetime: string;
  results: OperationResult[];
  /** Output rewrite rules to remove on revert. */
  rewrites: string[];
  /** True when an operation changed something that revert can undo. */
  changed: boolean;
  status: "active" | "failed" | "reverted" | "revert_failed";
  /** What the last revert could not put back. */
  failures: string[];
  expiresAt: number | null;
}

export class RuntimeOperator {
  private readonly host: Host;
  private readonly eyes: Eyes | null;
  private readonly journal: Journal;
  private readonly log: Log;
  private readonly groups = new Map<string, Group>();
  private blind = false;

  constructor(host: Host, eyes: Eyes | null, journal: Journal, log: Log) {
    this.host = host;
    this.eyes = eyes;
    this.journal = journal;
    this.log = log;
  }

  /** Look at the live program again, and list it, most relevant to the query first. */
  async inventory(query: string, limit: number): Promise<Description[]> {
    await this.look(() => this.eyes?.survey());
    await this.host.call("refresh");
    return this.host.call("snapshot", query, limit, false);
  }

  knobs(): Promise<Knob[]> {
    return this.host.call("knobs");
  }

  /** The end of a turn: keep no locals of finished calls alive. */
  async release(): Promise<void> {
    await this.host.call("release").catch(() => {});
  }

  async execute(
    intent: string,
    operations: Operation[],
    lifetime = "contextual",
  ): Promise<Group> {
    await this.look(() => this.eyes?.refreshModules());
    await this.host.call("refresh");
    const group: Group = {
      id: randomUUID().replaceAll("-", "").slice(0, 10),
      intent,
      lifetime,
      results: [],
      rewrites: [],
      changed: false,
      status: "active",
      failures: [],
      expiresAt: null,
    };
    this.groups.set(group.id, group);
    for (const operation of operations) {
      group.results.push(await this.run(group, operation));
    }
    if (!group.results.some((result) => result.ok)) group.status = "failed";
    else if (lifetime === "temporary" && this.isRevertible(group)) {
      this.expireLater(group, operations);
    }
    this.journal.write("intervention", {
      id: group.id,
      knob: "runtime-group",
      old: null,
      new: group.results,
      prediction: { intent, lifetime },
      status: group.status,
    });
    return group;
  }

  /** Groups whose changes are still installed, oldest first. */
  revertible(): Group[] {
    return [...this.groups.values()].filter((group) => this.isRevertible(group));
  }

  summaries(): Record<string, unknown>[] {
    return this.revertible().map((group) => ({
      id: group.id,
      intent: group.intent,
      lifetime: group.lifetime,
      status: group.status,
      changes: group.results.filter((r) => r.ok).map((r) => `${r.op} ${r.path}`),
      ...(group.expiresAt !== null && {
        expires_in_s: Math.max(0, Math.round((group.expiresAt - Date.now()) / 1000)),
      }),
    }));
  }

  /** Revert every active until_failure group; returns the reverted ids. */
  async onFailure(reason: string): Promise<string[]> {
    const reverted: string[] = [];
    for (const group of this.groups.values()) {
      if (group.lifetime !== "until_failure") continue;
      if (await this.autoRevert(group.id, `failure observed: ${reason}`)) reverted.push(group.id);
    }
    return reverted;
  }

  async autoRevert(id: string, reason: string): Promise<boolean> {
    const group = this.groups.get(id);
    if (group?.status !== "active") return false;
    const ok = await this.revert(id, reason);
    this.log.info(`reverted intervention ${id} (${group.intent}): ${reason}`);
    return ok;
  }

  /** Undo a group. True when everything is back; what failed can be tried again. */
  async revert(id: string, reason = "operator request"): Promise<boolean> {
    const group = this.groups.get(id);
    if (!group || group.status === "reverted") return false;
    // Set first: a second failure signal must not start the same revert again.
    group.status = "reverted";
    const { failures, bindings } = await this.host.call<{
      failures: string[];
      bindings: PendingBinding[];
    }>("revert", id);
    for (const binding of bindings) {
      const { ok, path, detail } = await this.settle(binding);
      if (!ok) failures.push(`${path}: ${detail}`);
    }
    for (const rule of group.rewrites.splice(0)) await this.host.call("dropRewrite", rule);
    if (failures.length) group.status = "revert_failed";
    group.failures = failures;
    this.journal.write("revert", {
      intervention_id: id, reason, verified: !failures.length, failures,
    });
    return !failures.length;
  }

  private isRevertible(group: Group): boolean {
    if (group.status !== "active" && group.status !== "revert_failed") return false;
    return group.changed || group.rewrites.length > 0;
  }

  private expireLater(group: Group, operations: Operation[]): void {
    const durations = operations.flatMap(({ duration_s: s }) =>
      typeof s === "number" && s > 0 ? [s] : [],
    );
    const seconds = durations.length ? Math.max(...durations) : DEFAULT_TEMPORARY_S;
    group.expiresAt = Date.now() + seconds * 1000;
    setTimeout(() => {
      this.autoRevert(group.id, `temporary (${seconds}s) elapsed`).catch((error: unknown) =>
        this.log.warning(`revert of ${group.id} failed: ${message(error)}`),
      );
    }, seconds * 1000);
  }

  private async run(group: Group, operation: Operation): Promise<OperationResult> {
    const { op, path } = operation;
    const result = (
      ok: boolean, detail: string, verified = ok, value: unknown = null, where = path,
    ): OperationResult => ({ op, path: where, ok, detail, verified, value });
    try {
      if (operation.decode_error) return result(false, operation.decode_error);
      if (op === "search") {
        const found = await this.host.call<Description[]>(
          "snapshot", operation.query ?? "", 100, true,
        );
        return result(true, `found ${found.length} paths`, true, found);
      }
      if (op === "inspect") {
        const value = await this.host.call("describe", path);
        return result(true, "inspected live path", true, value);
      }
      if (op === "revert") return await this.revertOperation(group, path);
      if (op === "emit") {
        const text = String(operation.value ?? "");
        this.log.info(`operator receipt: ${text}`);
        return result(true, "receipt emitted", true, text, "samantha.logger");
      }
      if (op === "rewrite_output") return await this.rewriteOutput(group, operation);
      const outcome = await this.host.call<OperationResult | PendingBinding>(
        "operate", group.id, { ...operation, lifetime: operation.lifetime ?? group.lifetime },
      );
      const settled = "pending" in outcome ? await this.settle(outcome) : outcome;
      if (settled.ok && ["set", "intercept"].includes(op)) group.changed = true;
      return settled;
    } catch (error) {
      return result(false, message(error));
    }
  }

  /** Assign a module variable from inside its module. */
  private async settle({ pending }: PendingBinding): Promise<OperationResult> {
    const error = this.eyes
      ? await this.eyes.assign(pending).catch(message)
      : "module variables need the V8 inspector, which is not available";
    return this.host.call("settle", pending.token, error === null, error);
  }

  private async revertOperation(group: Group, target: string): Promise<OperationResult> {
    const candidates = this.revertible().filter((item) => item !== group);
    const chosen =
      target === "" || target === "last"
        ? candidates.at(-1)
        : candidates.find((item) => item.id === target);
    if (!chosen) {
      return {
        op: "revert", path: target, ok: false, verified: false, value: null,
        detail: "no active intervention matches",
      };
    }
    const ok = await this.revert(chosen.id);
    const detail = ok
      ? `reverted ${chosen.id} (${chosen.intent})`
      : `revert failed: ${chosen.failures.join("; ")}`;
    return { op: "revert", path: chosen.id, ok, detail, verified: ok, value: null };
  }

  private async rewriteOutput(group: Group, operation: Operation): Promise<OperationResult> {
    const value = (operation.value ?? {}) as Record<string, unknown>;
    if (!value.match) throw new Error("output rewrite requires match and replace");
    const lifetime = operation.lifetime ?? group.lifetime;
    const rule = await this.host.call<RewriteRule>(
      "rewrite", String(value.match), String(value.replace ?? ""), value.source ?? null, lifetime,
    );
    group.rewrites.push(rule.id);
    return {
      op: "rewrite_output",
      path: "stdio",
      ok: true,
      detail: `registered ${lifetime} output rewrite; host stream path not yet verified`,
      verified: false,
      value: rule,
    };
  }

  /** A failed look leaves the declared knobs; it must not fail the turn. */
  private async look(work: () => Promise<void> | undefined): Promise<void> {
    try {
      await work();
    } catch (error) {
      if (!this.blind) this.log.warning(`live map limited to declared knobs: ${message(error)}`);
      this.blind = true;
    }
  }
}
