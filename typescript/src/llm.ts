/** OpenAI Responses API provider. */

import http from "node:http";
import https from "node:https";

import { message as describe } from "./config.js";

export interface ActionItem {
  type?: string;
  flag_id?: string;
  summary?: string;
  [key: string]: unknown;
}

export interface Completion {
  assessment?: string;
  actions?: ActionItem[];
  [key: string]: unknown;
}

export interface Plan {
  intent?: string;
  reply?: string;
  done?: boolean;
  lifetime?: string;
  operations?: Record<string, unknown>[];
}

/** What Samantha needs from a model. */
export interface LanguageModel {
  /** Check the credentials and the model without spending tokens. */
  check(): Promise<void>;
  complete(prompt: string, signature: string): Promise<Completion>;
  chat(prompt: string): Promise<string>;
  plan(prompt: string): Promise<Plan>;
}

export class OpenAIModel implements LanguageModel {
  private readonly apiKey: string;
  private readonly model: string;
  private readonly baseUrl: string;
  private readonly timeout: number;

  constructor(apiKey: string, model: string, baseUrl: string, timeoutSeconds = 0) {
    this.apiKey = apiKey;
    this.model = model;
    this.baseUrl = baseUrl;
    this.timeout = timeoutSeconds;
  }

  async check(): Promise<void> {
    const limit = this.timeout > 0 ? Math.min(this.timeout, 30) : 30;
    await this.request("GET", `/v1/models/${encodeURIComponent(this.model)}`, undefined, limit);
  }

  async complete(prompt: string, signature: string): Promise<Completion> {
    const format =
      signature === "cold_start"
        ? coldStartFormat()
        : signature.startsWith("wake:")
          ? wakeFormat()
          : undefined;
    const text = await this.respond(
      prompt,
      "Return a single valid JSON object and no markdown.",
      format,
    );
    for (const candidate of [text, /\{[\s\S]*\}/.exec(text)?.[0]]) {
      try {
        if (candidate) return JSON.parse(candidate) as Completion;
      } catch {
        // Prose around the object, or no object at all.
      }
    }
    return { assessment: text, answer: text, actions: [] };
  }

  chat(prompt: string): Promise<string> {
    return this.respond(
      prompt,
      "You are Samantha, the resident intelligence in this program. " +
        "Respond naturally and directly to the operator. You can have an " +
        "ordinary conversation as well as discuss the supplied project context.",
    );
  }

  async plan(prompt: string): Promise<Plan> {
    const text = await this.respond(
      prompt,
      "Plan a direct response or audited operations over the supplied live " +
        "runtime paths. Never invent a path or claim an operation succeeded.",
      actionPlanFormat(),
    );
    return JSON.parse(text) as Plan;
  }

  private async respond(prompt: string, instructions: string, format?: object): Promise<string> {
    const payload = await this.request(
      "POST",
      "/v1/responses",
      {
        model: this.model,
        input: [{ role: "user", content: prompt }],
        instructions,
        ...(format && { text: { format } }),
      },
      this.timeout,
    );
    return outputText(payload as ResponsePayload);
  }

  /** node:https and not fetch: fetch gives up after 300 s without response headers. */
  private request(method: string, route: string, body: unknown, limit: number): Promise<unknown> {
    const url = new URL(this.baseUrl + route);
    const secure = url.protocol === "https:";
    // proxyEnv makes the agent honour HTTPS_PROXY and NO_PROXY; older Node ignores it.
    const options = { proxyEnv: process.env } as https.AgentOptions;
    const agent = secure ? new https.Agent(options) : new http.Agent(options);
    const data = body === undefined ? undefined : Buffer.from(JSON.stringify(body));
    return new Promise((resolve, reject) => {
      const request = (secure ? https : http).request(
        url,
        {
          method,
          agent,
          headers: {
            Authorization: `Bearer ${this.apiKey}`,
            ...(data && { "Content-Type": "application/json", "Content-Length": data.length }),
          },
          ...(limit > 0 && { signal: AbortSignal.timeout(limit * 1000) }),
        },
        (response) => {
          const chunks: Buffer[] = [];
          response.on("data", (chunk: Buffer) => chunks.push(chunk));
          response.on("error", reject);
          response.on("end", () => {
            const text = Buffer.concat(chunks).toString("utf8");
            const status = response.statusCode ?? 0;
            if (status < 200 || status >= 300) {
              reject(new Error(`OpenAI API returned HTTP ${status}: ${errorDetail(text)}`));
              return;
            }
            try {
              resolve(JSON.parse(text));
            } catch (error) {
              reject(new Error(`OpenAI API returned invalid JSON: ${describe(error)}`));
            }
          });
        },
      );
      request.on("error", (error) => {
        reject(error.name === "AbortError" ? new Error(`no reply in ${limit} s`) : error);
      });
      request.end(data);
    });
  }
}

function errorDetail(text: string): string {
  try {
    const payload = JSON.parse(text) as { error?: { message?: string } };
    return (payload.error?.message ?? "request rejected").slice(0, 500);
  } catch {
    return text.slice(0, 500) || "request rejected";
  }
}

export interface ResponsePayload {
  output_text?: string;
  output?: { content?: { text?: string; refusal?: string }[] | null }[];
  status?: string;
  incomplete_details?: unknown;
}

/** Find text across output items, skipping reasoning and tool records. */
export function outputText(payload: ResponsePayload): string {
  if (payload.output_text) return payload.output_text;
  const content = (payload.output ?? []).flatMap((item) => item.content ?? []);
  const text = content.find((item) => item.text)?.text;
  if (text) return text;
  const refusals = content.flatMap((item) => item.refusal ?? []);
  if (refusals.length) throw new Error(`OpenAI refused the response: ${refusals.join("; ")}`);
  const details = payload.incomplete_details
    ? `: ${JSON.stringify(payload.incomplete_details)}`
    : "";
  throw new Error(
    `OpenAI response contained no text (status=${payload.status ?? "unknown"})${details}`,
  );
}

const LIFETIMES = ["one_shot", "temporary", "process", "until_failure", "contextual"];
export const OPERATIONS = [
  "search",
  "inspect",
  "set",
  "append",
  "enqueue",
  "call",
  "intercept",
  "rewrite_output",
  "emit",
  "revert",
];

const STRING = { type: "string" };
const OPTIONAL_STRING = { type: ["string", "null"] };

/** Every property is required and no other is allowed, as strict mode wants. */
function strictObject(properties: Record<string, object>): object {
  return {
    type: "object",
    properties,
    required: Object.keys(properties),
    additionalProperties: false,
  };
}

function format(name: string, properties: Record<string, object>): object {
  return { type: "json_schema", name, strict: true, schema: strictObject(properties) };
}

export function coldStartFormat(): object {
  const strings = { type: "array", items: STRING };
  return format("samantha_cold_start_analysis", {
    summary: STRING,
    architecture: strings,
    goals: strings,
    watching: strings,
    knob_candidates: strings,
    protected: strings,
    ambiguities: strings,
  });
}

export function wakeFormat(): object {
  const action = strictObject({
    type: { type: "string", enum: ["flag", "question", "proposal", "resolve"] },
    flag_id: STRING,
    summary: STRING,
    evidence: STRING,
    prediction: STRING,
  });
  return format("samantha_wake", {
    assessment: STRING,
    actions: { type: "array", items: action, maxItems: 3 },
  });
}

export function actionPlanFormat(): object {
  const lifetime = { type: "string", enum: LIFETIMES };
  const operation = strictObject({
    op: { type: "string", enum: OPERATIONS },
    effect: { type: "string", enum: ["read", "write"] },
    path: OPTIONAL_STRING,
    query: OPTIONAL_STRING,
    value_json: OPTIONAL_STRING,
    args_json: OPTIONAL_STRING,
    kwargs_json: OPTIONAL_STRING,
    lifetime,
    duration_s: { type: ["number", "null"] },
    reason: STRING,
  });
  return format("samantha_runtime_plan", {
    intent: { type: "string", enum: ["converse", "inspect", "act"] },
    reply: STRING,
    done: { type: "boolean" },
    lifetime,
    operations: { type: "array", items: operation, maxItems: 12 },
  });
}
