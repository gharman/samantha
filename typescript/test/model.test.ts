import assert from "node:assert/strict";
import http from "node:http";
import type { AddressInfo } from "node:net";
import test, { type TestContext } from "node:test";

import {
  actionPlanFormat, coldStartFormat, OpenAIModel, outputText, OPERATIONS, wakeFormat,
} from "../dist/llm.js";
import type { Row } from "./helpers.ts";

/** A server with one fixed answer; returns the requests that it got. */
async function serve(t: TestContext, status: number, body: string): Promise<[string, Row[]]> {
  const requests: Row[] = [];
  const server = http.createServer((request, response) => {
    let data = "";
    request.on("data", (chunk: Buffer) => (data += chunk.toString()));
    request.on("end", () => {
      const { url, headers } = request;
      requests.push({ url, key: headers.authorization, body: data ? JSON.parse(data) : null });
      if (status) response.writeHead(status).end(body);
    });
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  t.after(() => {
    server.closeAllConnections();
    server.close();
  });
  return [`http://127.0.0.1:${(server.address() as AddressInfo).port}`, requests];
}

const message = (text: string): string =>
  JSON.stringify({ output: [{ type: "reasoning", content: null }, { content: [{ text }] }] });

test("the check asks for the model and spends no tokens", async (t) => {
  const [url, requests] = await serve(t, 200, "{}");
  await new OpenAIModel("key", "a/model", url).check();
  assert.deepEqual(requests, [{ url: "/v1/models/a%2Fmodel", key: "Bearer key", body: null }]);
});

test("a wake uses its strict schema, and prose around the JSON is tolerated", async (t) => {
  const [url, requests] = await serve(t, 200, message('Here: {"assessment": "fine", "actions": []}'));
  const answer = await new OpenAIModel("key", "m", url).complete("prompt", "wake:stall");
  assert.deepEqual(answer, { assessment: "fine", actions: [] });
  const { text, model } = requests[0]!.body as { model: string; text: { format: Row } };
  assert.equal(model, "m");
  assert.deepEqual(text.format, wakeFormat());
});

test("an answer that is no JSON is the assessment", async (t) => {
  const [url] = await serve(t, 200, message("I cannot."));
  const answer = await new OpenAIModel("key", "m", url).complete("prompt", "cold_start");
  assert.deepEqual(answer, { assessment: "I cannot.", answer: "I cannot.", actions: [] });
});

test("the server's error message reaches the operator", async (t) => {
  const [url] = await serve(t, 401, '{"error": {"message": "Incorrect API key"}}');
  await assert.rejects(new OpenAIModel("key", "m", url).chat("hi"), /HTTP 401: Incorrect API key/);
});

test("SAMANTHA_LLM_TIMEOUT ends a request that gets no answer", async (t) => {
  const [url] = await serve(t, 0, "");
  await assert.rejects(new OpenAIModel("key", "m", url, 0.2).chat("hi"), /no reply in 0.2 s/);
});

test("the text is found behind reasoning items; a refusal and an empty answer are errors", () => {
  assert.equal(outputText({ output_text: "direct" }), "direct");
  assert.equal(outputText({ output: [{}, { content: [{ text: "found" }] }] }), "found");
  assert.throws(() => outputText({ output: [{ content: [{ refusal: "no" }] }] }), /refused.*no/);
  assert.throws(
    () => outputText({ status: "incomplete", incomplete_details: { reason: "max" } }),
    /no text \(status=incomplete\): \{"reason":"max"\}/,
  );
});

test("the schemas are strict: every property is required and no other is allowed", () => {
  const check = (schema: Row): void => {
    if (schema.type === "object") {
      assert.deepEqual(schema.required, Object.keys(schema.properties as Row));
      assert.equal(schema.additionalProperties, false);
      Object.values(schema.properties as Record<string, Row>).forEach(check);
    }
    if (schema.items) check(schema.items as Row);
  };
  for (const format of [coldStartFormat(), wakeFormat(), actionPlanFormat()] as Row[]) {
    assert.equal(format.strict, true);
    check(format.schema as Row);
  }
  assert.ok(!OPERATIONS.some((name) => /eval|exec|import|shell/.test(name)));
});
